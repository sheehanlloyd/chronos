//! The live web-UI backend: a [`chronos_server::DebugBackend`] over a recorded
//! [`Session`].
//!
//! # Life of a session
//!
//! 1. [`RecorderBackend::new`] only reads the target's ELF file (to list its
//!    source files). Nothing is launched.
//! 2. The server moves the backend to its backend thread and calls
//!    [`DebugBackend::start`] there. That is where the target is recorded:
//!    the processes the engine traces are tied to the thread that started
//!    them, so recording cannot happen earlier. Meanwhile the server reports
//!    the session as `initializing`.
//! 3. After that the session is either usable — positioned at the final
//!    recorded point, `stopped` or, if the program ran to its exit, `exited`
//!    with the exit code — or `failed` with the engine's message (target
//!    refused, unsupported event, step budget exceeded, ...). A failed
//!    session stays failed.
//!
//! Every answer comes from the engine through [`Session`], the same code the
//! `chronos replay` REPL uses: breakpoints are the engine's list, stop
//! reasons are the engine's outcomes, and a point with no process to read is
//! reported as unavailable rather than filled with zeros.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chronos_record::{CancelToken, RecordError, RecordOptions};
use chronos_server::{
    BackendKind, Breakpoint, Capabilities, Checkpoint, Command, CommandError, DebugBackend,
    ErrorCode, Frame, Gpr, Interrupt, LocalsResponse, Location, Pstate, PstateFlags, Registers,
    SessionState, SourceEntry, SourceError, SourceFile, SourceSet, Status, StopReason, Timeline,
    TimelineHit, Variable, Verb,
};

use crate::diag;
use crate::session::{self, At, Op, Session, SourcePos, Stop, StopAt, Var};

/// The verbs the live backend implements. `finish` is not among them.
pub const LIVE_VERBS: [Verb; 11] = [
    Verb::Continue,
    Verb::Step,
    Verb::Next,
    Verb::Stepi,
    Verb::ReverseContinue,
    Verb::ReverseStep,
    Verb::ReverseNext,
    Verb::ReverseStepi,
    Verb::Break,
    Verb::Delete,
    Verb::Seek,
];

enum Phase {
    /// `start` has not run yet.
    NotStarted,
    /// Recorded and usable.
    Ready(Box<Session>),
    /// Recording failed; the engine's message.
    Failed(String),
}

/// The live backend.
pub struct RecorderBackend {
    program: String,
    stop: StopAt,
    /// The files this session may show. Built from the target's line table
    /// and the permitted roots; the only way file contents are read.
    sources: SourceSet,
    /// Interrupts the engine's current long operation (recording or replay).
    cancel: CancelToken,
    phase: Phase,
    /// Why the session is where it is.
    last_stop: Stop,
}

impl RecorderBackend {
    /// Prepare a backend that records `program` up to `stop` when the server
    /// starts it. Reads only the ELF file: the files named in its line table
    /// that lie under the target binary's directory, the current directory,
    /// or one of `source_roots` become the session's readable sources.
    pub fn new(program: &str, stop: StopAt, source_roots: &[PathBuf]) -> RecorderBackend {
        RecorderBackend {
            program: program.to_string(),
            stop,
            sources: session::session_sources(program, source_roots),
            cancel: CancelToken::new(),
            phase: Phase::NotStarted,
            // A new session is at the final recorded point.
            last_stop: Stop::EndOfRecording,
        }
    }

    /// The recorded session, once [`DebugBackend::start`] has succeeded.
    pub fn session(&self) -> Option<&Session> {
        match &self.phase {
            Phase::Ready(s) => Some(s),
            _ => None,
        }
    }

    fn handle_command(&mut self, cmd: Command) -> Result<(), CommandError> {
        let session = match &mut self.phase {
            Phase::Ready(s) => s,
            Phase::Failed(msg) => {
                return Err(CommandError::new(
                    ErrorCode::SessionFailed,
                    format!("the session failed: {msg}"),
                ))
            }
            Phase::NotStarted => {
                return Err(CommandError::new(
                    ErrorCode::SessionFailed,
                    "the session has not been started",
                ))
            }
        };
        // An interrupt is always meant for the operation that was running
        // when it was sent. One that arrived too late for it must not stop
        // this one.
        clear_stale_interrupt(session, &self.cancel);

        let op = match cmd {
            Command::Seek(step) => Op::Seek(step),
            Command::Step => Op::Step,
            Command::Next => Op::Next,
            Command::Stepi => Op::Stepi,
            Command::Continue => Op::Continue,
            Command::ReverseStep => Op::ReverseStep,
            Command::ReverseNext => Op::ReverseNext,
            Command::ReverseStepi => Op::ReverseStepi,
            Command::ReverseContinue => Op::ReverseContinue,
            Command::Break(target) => {
                session
                    .add_breakpoint(&target)
                    .map_err(|e| wire_error(&e))?;
                return Ok(());
            }
            Command::Delete(id) => {
                session.remove_breakpoint(id).map_err(|e| wire_error(&e))?;
                return Ok(());
            }
            Command::Finish => {
                return Err(CommandError::new(
                    ErrorCode::Unsupported,
                    "finish is not supported by this session",
                ));
            }
        };
        self.last_stop = session.run(op).map_err(|e| wire_error(&e))?;
        Ok(())
    }
}

/// Clear an interrupt request that no operation consumed.
///
/// The engine's token has no reset; the operation that notices the request
/// clears it. A seek to any other step notices it before it creates a replay
/// process, fails with `Cancelled`, and leaves the session where it is, which
/// is exactly a reset.
fn clear_stale_interrupt(session: &mut Session, cancel: &CancelToken) {
    if !cancel.is_cancelled() {
        return;
    }
    let rec = session.recorder_mut();
    let here = rec.current_step();
    let elsewhere = if here == 0 { 1 } else { here - 1 };
    if elsewhere > rec.total_steps() {
        return; // a one-point recording: nothing ever replays, nothing to stop
    }
    if rec.seek(elsewhere).is_ok() {
        // The request vanished in between and the seek ran. Go back.
        let _ = rec.seek(here);
    }
}

/// The wire error for an engine error on an existing session.
///
/// Every one of these leaves the session at its previous position (see
/// `docs/ENGINE_CONTRACT.md`, section 9), so none of them is
/// `session_failed`; that code is for a session that never started.
pub fn wire_error(e: &RecordError) -> CommandError {
    let code = match e {
        RecordError::OutOfRange { .. } => ErrorCode::OutOfRange,
        RecordError::NoSuchBreakpoint(_) => ErrorCode::UnknownBreakpoint,
        RecordError::NoCodeAt { .. }
        | RecordError::AmbiguousFile { .. }
        | RecordError::NoSuchSymbol(_) => ErrorCode::InvalidArgument,
        RecordError::Unsupported { .. } | RecordError::Refused(_) => ErrorCode::Unsupported,
        RecordError::NoLiveState { .. } => ErrorCode::NoLiveState,
        // The only thing that interrupts a command is a newer seek (or the
        // server shutting down, when nobody is left to read the answer).
        RecordError::Cancelled => ErrorCode::Superseded,
        // These are produced only while recording; a session cannot return
        // them, but if one ever did the session would be unusable.
        RecordError::Record(_)
        | RecordError::StepBudgetExceeded { .. }
        | RecordError::DeadlineExceeded { .. } => ErrorCode::SessionFailed,
        RecordError::Divergence { .. }
        | RecordError::Replay(_)
        | RecordError::Injected(_)
        | RecordError::Core(_)
        | RecordError::Ptrace(_)
        | RecordError::Dwarf(_) => ErrorCode::EngineError,
    };
    CommandError::new(code, e.to_string())
}

fn wire_stop(stop: Stop) -> StopReason {
    match stop {
        Stop::Seek => StopReason::Seek,
        Stop::Step => StopReason::Step,
        Stop::Breakpoint(breakpoint_id) => StopReason::Breakpoint { breakpoint_id },
        Stop::EndOfRecording => StopReason::EndOfRecording,
        Stop::StartOfHistory => StopReason::StartOfHistory,
    }
}

fn wire_location(s: &SourcePos) -> Location {
    Location {
        source_id: s.source_id.clone(),
        file: s.file.clone(),
        line: s.line as u32,
        column: s.column as u32,
    }
}

fn wire_vars(vars: Vec<Var>) -> Vec<Variable> {
    vars.into_iter()
        .map(|v| Variable {
            name: v.name,
            ty: v.ty,
            value: v.value,
            children: None,
        })
        .collect()
}

fn failed_state(message: String) -> SessionState {
    SessionState {
        status: Status::Failed,
        exit_code: None,
        error: Some(message),
        pc: String::new(),
        location: None,
        stop_reason: None,
        breakpoints: Vec::new(),
    }
}

impl DebugBackend for RecorderBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: BackendKind::Live,
            verbs: LIVE_VERBS.to_vec(),
        }
    }

    fn startup(&self) -> bool {
        true
    }

    fn start(&mut self) {
        if !matches!(self.phase, Phase::NotStarted) {
            return;
        }
        let opts = RecordOptions {
            cancel: self.cancel.clone(),
            ..RecordOptions::default()
        };
        self.phase = match Session::record(&self.program, &self.stop, self.sources.clone(), opts) {
            Ok(session) => {
                let rec = session.recorder();
                eprintln!(
                    "chronos ui: recorded {} instructions of {} ({} checkpoints)",
                    rec.total_steps(),
                    self.program,
                    rec.checkpoint_count()
                );
                Phase::Ready(Box::new(session))
            }
            Err(RecordError::Cancelled) => {
                // Only a shutdown interrupts a recording.
                eprintln!("chronos ui: recording {} was stopped", self.program);
                Phase::Failed("recording was stopped before it finished".to_owned())
            }
            Err(e) => {
                let message = diag::with_hint(&e);
                eprintln!("chronos ui: recording {} failed: {message}", self.program);
                Phase::Failed(message)
            }
        };
    }

    fn interrupt(&self) -> Option<Interrupt> {
        let cancel = self.cancel.clone();
        Some(Arc::new(move || cancel.cancel()))
    }

    fn state(&mut self) -> SessionState {
        let session = match &self.phase {
            Phase::Ready(s) => s,
            Phase::Failed(message) => return failed_state(message.clone()),
            Phase::NotStarted => {
                return SessionState {
                    status: Status::Initializing,
                    exit_code: None,
                    error: None,
                    pc: String::new(),
                    location: None,
                    stop_reason: None,
                    breakpoints: Vec::new(),
                }
            }
        };
        let place = match session.place() {
            Ok(place) => place,
            // The position is known but the process there cannot be read.
            Err(e) => return failed_state(format!("cannot read the current position: {e}")),
        };
        let breakpoints = session
            .breakpoints()
            .into_iter()
            .map(|b| Breakpoint {
                id: b.info.id.0,
                source_id: b.source_id,
                file: b.file,
                line: b.info.line as u32,
                symbol: b.info.symbol,
                addrs: b.info.addrs.iter().map(|a| a.to_string()).collect(),
                enabled: true,
                hits: b.info.hits,
            })
            .collect();
        let stop_reason = Some(wire_stop(self.last_stop));
        match place.at {
            At::Live { pc, source } => SessionState {
                status: Status::Stopped,
                exit_code: None,
                error: None,
                pc: pc.to_string(),
                location: source.as_ref().map(wire_location),
                stop_reason,
                breakpoints,
            },
            At::Exited { code } => SessionState {
                status: Status::Exited,
                exit_code: Some(code),
                error: None,
                pc: String::new(),
                location: None,
                stop_reason,
                breakpoints,
            },
        }
    }

    fn sources(&mut self) -> Vec<SourceEntry> {
        self.sources.list()
    }

    fn source(&mut self, id: &str) -> std::result::Result<SourceFile, SourceError> {
        // `id` comes from the browser. It is only ever looked up in the set
        // built in `new`; it is never used as a path.
        self.sources.read(id)
    }

    fn stack(&mut self) -> Vec<Frame> {
        let Some(session) = self.session() else {
            return Vec::new();
        };
        // No process (the exited point) or an unreadable one: no frames.
        session
            .frames()
            .unwrap_or_default()
            .into_iter()
            .map(|f| {
                let (source_id, file, line) = match f.source {
                    Some(s) => (s.source_id, s.file, s.line as u32),
                    None => (None, String::new(), 0),
                };
                Frame {
                    index: f.index,
                    pc: f.pc.to_string(),
                    function: f.function.unwrap_or_else(|| "??".into()),
                    source_id,
                    file,
                    line,
                }
            })
            .collect()
    }

    fn locals(&mut self, frame: usize) -> LocalsResponse {
        let Phase::Ready(session) = &mut self.phase else {
            return LocalsResponse::unavailable();
        };
        if session.select_frame(frame).is_err() {
            return LocalsResponse::unavailable();
        }
        match session.variables() {
            Ok((args, locals)) => LocalsResponse {
                available: true,
                args: wire_vars(args),
                locals: wire_vars(locals),
            },
            Err(_) => LocalsResponse::unavailable(),
        }
    }

    fn registers(&mut self) -> Registers {
        let Some(regs) = self.session().and_then(|s| s.registers().ok()) else {
            return Registers::unavailable();
        };
        let f = regs.flags();
        Registers {
            available: true,
            gprs: (0..31)
                .map(|i| Gpr {
                    name: format!("x{i}"),
                    value: format!("{:#018x}", regs.regs[i]),
                })
                .collect(),
            sp: format!("{:#018x}", regs.sp),
            pc: format!("{:#018x}", regs.pc),
            pstate: Pstate {
                raw: format!("{:#010x}", regs.pstate),
                flags: PstateFlags {
                    n: f.n(),
                    z: f.z(),
                    c: f.c(),
                    v: f.v(),
                },
            },
        }
    }

    fn timeline(&mut self) -> Timeline {
        let Phase::Ready(session) = &mut self.phase else {
            return Timeline::none();
        };
        let hits = session.hits().map(|hits| {
            hits.into_iter()
                .map(|(step, breakpoint_id)| TimelineHit {
                    step,
                    breakpoint_id,
                })
                .collect()
        });
        let rec = session.recorder();
        Timeline {
            recording: true,
            current_step: rec.current_step(),
            total_steps: rec.total_steps(),
            checkpoints: rec
                .checkpoint_steps()
                .into_iter()
                .enumerate()
                .map(|(id, step)| Checkpoint {
                    id: id as u32,
                    step,
                })
                .collect(),
            hits,
        }
    }

    fn command(&mut self, cmd: Command) -> std::result::Result<SessionState, CommandError> {
        self.handle_command(cmd)?;
        Ok(self.state())
    }
}

/// Launch the UI server for `program`, recording up to `stop`. Returns when
/// the server is told to stop (SIGINT, SIGTERM or SIGHUP), after the session
/// and every process it held are gone.
pub fn run(program: &str, port: Option<u16>, stop: StopAt, source_roots: &[PathBuf]) -> Result<()> {
    let backend = RecorderBackend::new(program, stop, source_roots);
    chronos_server::serve(backend, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronos_record::UnsupportedEvent;

    #[test]
    fn each_engine_error_has_its_wire_code() {
        let cases: Vec<(RecordError, ErrorCode)> = vec![
            (
                RecordError::OutOfRange {
                    requested: 9,
                    total: 3,
                },
                ErrorCode::OutOfRange,
            ),
            (
                RecordError::NoSuchBreakpoint(4),
                ErrorCode::UnknownBreakpoint,
            ),
            (
                RecordError::NoCodeAt {
                    file: "a.c".into(),
                    line: 900,
                },
                ErrorCode::InvalidArgument,
            ),
            (
                RecordError::AmbiguousFile {
                    file: "part.c".into(),
                    candidates: vec!["left/part.c".into(), "right/part.c".into()],
                },
                ErrorCode::InvalidArgument,
            ),
            (
                RecordError::NoSuchSymbol("nope".into()),
                ErrorCode::InvalidArgument,
            ),
            (
                RecordError::Unsupported {
                    step: 5,
                    event: UnsupportedEvent::Signal(11),
                    detail: "x".into(),
                },
                ErrorCode::Unsupported,
            ),
            (RecordError::Refused("x".into()), ErrorCode::Unsupported),
            (
                RecordError::NoLiveState { step: 7, code: 0 },
                ErrorCode::NoLiveState,
            ),
            (RecordError::Cancelled, ErrorCode::Superseded),
            (
                RecordError::Divergence {
                    step: 2,
                    detail: "x".into(),
                },
                ErrorCode::EngineError,
            ),
            (RecordError::Replay("x".into()), ErrorCode::EngineError),
            (
                RecordError::StepBudgetExceeded { max_steps: 1 },
                ErrorCode::SessionFailed,
            ),
        ];
        for (error, code) in cases {
            let wire = wire_error(&error);
            assert_eq!(wire.code, code, "{error}");
            // The engine's own words are passed on.
            assert_eq!(wire.message, error.to_string());
        }
    }

    #[test]
    fn finish_is_not_advertised() {
        assert!(!LIVE_VERBS.contains(&Verb::Finish));
        for verb in Verb::ALL {
            assert_eq!(LIVE_VERBS.contains(&verb), verb != Verb::Finish);
        }
    }
}

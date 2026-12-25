//! A mock [`DebugBackend`] simulating a recorded run of
//! `examples/loop_counter.c`.
//!
//! The mock precomputes a line-granular execution trace of the whole program
//! (entry, `counter = 0`, 100 loop iterations, `printf`, `return`) and keeps a
//! cursor into it. Forward commands move the cursor forward, reverse commands
//! and `seek` move it backward, breakpoints bind to source lines and are
//! honoured by `continue`/`reverse_continue`. Variables, registers and PSTATE
//! flags are derived from the trace entry under the cursor, so scrubbing the
//! timeline visibly changes `i` and `counter` in the UI.
//!
//! Nothing here talks to a real process; it exists so the UI and the HTTP
//! contract can be built and tested without a target. It reports itself as
//! [`BackendKind::Mock`], which the UI turns into a visible "MOCK DATA"
//! badge. [`MockBackend::failed`] simulates a session that could not start.

use crate::types::{
    BackendKind, BreakTarget, Breakpoint, Capabilities, Checkpoint, CommandError, ErrorCode, Frame,
    Gpr, LocalsResponse, Location, Pstate, PstateFlags, Registers, SessionState, SourceEntry,
    SourceError, SourceFile, Status, StopReason, Timeline, TimelineHit, Variable, Verb,
};
use crate::{Command, DebugBackend};

/// Mirror of `examples/loop_counter.c` (kept inline so the crate builds even
/// if the examples tree is regenerated concurrently).
const LOOP_COUNTER_C: &str = "\
#include <stdio.h>

int main(void) {
    long counter = 0;

    for (int i = 0; i < 100; i++) {
        counter += i;
    }

    printf(\"counter = %ld\\n\", counter);
    return 0;
}
";

/// File name the mock session reports for all of `main`.
const FILE: &str = "loop_counter.c";

/// Source id of [`FILE`], the only readable source of the mock session.
const SOURCE_ID: &str = "mock-loop-counter";

/// Fake load address of `main`; line N maps to `MAIN_BASE + 4 * N` so PCs look
/// like AArch64 text addresses and move as the line moves.
const MAIN_BASE: u64 = 0x0000_aaaa_aaaa_0740;

/// Fake stack pointer for `main`'s frame.
const MAIN_SP: u64 = 0x0000_ffff_ffff_f2a0;

/// One stop in the precomputed trace: the source line plus the variable
/// values observable at that stop.
#[derive(Debug, Clone, Copy)]
struct TraceEntry {
    /// 1-based source line of the stop.
    line: u32,
    /// Value of `i` if it is in scope, else `None`.
    i: Option<i32>,
    /// Value of `counter` if it has been initialised, else `None`.
    counter: Option<i64>,
}

/// Mock debug session over a synthetic recording of `loop_counter.c`.
#[derive(Debug)]
pub struct MockBackend {
    trace: Vec<TraceEntry>,
    /// Index into `trace` == the global step ordinal.
    cursor: usize,
    breakpoints: Vec<Breakpoint>,
    next_bp_id: u32,
    stop_reason: StopReason,
    checkpoints: Vec<Checkpoint>,
    /// Verbs this instance advertises and accepts.
    verbs: Vec<Verb>,
    /// When set, the session is failed and this is the engine's message.
    failure: Option<String>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    /// Spacing of synthetic checkpoints along the trace, in steps.
    const CHECKPOINT_INTERVAL: usize = 40;

    /// Build the full synthetic recording, stopped at the entry point.
    pub fn new() -> Self {
        let trace = Self::build_trace();
        let checkpoints = (0..trace.len())
            .step_by(Self::CHECKPOINT_INTERVAL)
            .enumerate()
            .map(|(id, step)| Checkpoint {
                id: id as u32,
                step: step as u64,
            })
            .collect();
        Self {
            trace,
            cursor: 0,
            breakpoints: Vec::new(),
            next_bp_id: 1,
            stop_reason: StopReason::Entry,
            checkpoints,
            verbs: Verb::ALL.to_vec(),
            failure: None,
        }
    }

    /// A session that failed to start, with `message` as the engine's
    /// explanation. Every command is refused with `session_failed`.
    pub fn failed(message: impl Into<String>) -> Self {
        let mut mock = Self::new();
        mock.failure = Some(message.into());
        mock
    }

    /// Stop advertising (and accepting) the given verbs, to exercise the
    /// UI's capability-driven controls.
    pub fn without_verbs(mut self, verbs: &[Verb]) -> Self {
        self.verbs.retain(|v| !verbs.contains(v));
        self
    }

    /// The line-granular trace of the whole program run.
    fn build_trace() -> Vec<TraceEntry> {
        let mut t = Vec::with_capacity(2 * 100 + 8);
        // Entry: stopped at the opening of main; nothing initialised yet.
        t.push(TraceEntry {
            line: 3,
            i: None,
            counter: None,
        });
        // About to execute `long counter = 0;`.
        t.push(TraceEntry {
            line: 4,
            i: None,
            counter: None,
        });
        let mut counter: i64 = 0;
        for i in 0..100_i32 {
            // Loop head: condition check with `i` current.
            t.push(TraceEntry {
                line: 6,
                i: Some(i),
                counter: Some(counter),
            });
            // Body: `counter += i;` about to execute.
            t.push(TraceEntry {
                line: 7,
                i: Some(i),
                counter: Some(counter),
            });
            counter += i64::from(i);
        }
        // Final condition check that fails (i == 100).
        t.push(TraceEntry {
            line: 6,
            i: Some(100),
            counter: Some(counter),
        });
        // printf, then return. `i` is out of scope again.
        t.push(TraceEntry {
            line: 10,
            i: None,
            counter: Some(counter),
        });
        t.push(TraceEntry {
            line: 11,
            i: None,
            counter: Some(counter),
        });
        // Closing brace: the "exited" pseudo-stop at the end of the recording.
        t.push(TraceEntry {
            line: 12,
            i: None,
            counter: Some(counter),
        });
        t
    }

    fn last_step(&self) -> usize {
        self.trace.len() - 1
    }

    fn entry(&self) -> TraceEntry {
        self.trace[self.cursor]
    }

    fn exited(&self) -> bool {
        self.cursor == self.last_step()
    }

    fn pc_value(&self) -> u64 {
        MAIN_BASE + 4 * u64::from(self.entry().line)
    }

    fn hex(v: u64) -> String {
        format!("0x{v:x}")
    }

    fn hex64(v: u64) -> String {
        format!("0x{v:016x}")
    }

    /// Every address a source line maps to. The loop head (line 6) has two
    /// (the `i = 0` initialiser and the `i < 100` test), like real code.
    fn addrs_for_line(line: u32) -> Vec<String> {
        let first = MAIN_BASE + 4 * u64::from(line);
        if line == 6 {
            vec![Self::hex(first), Self::hex(first + 0x40)]
        } else {
            vec![Self::hex(first)]
        }
    }

    fn out_of_range(message: &str) -> CommandError {
        CommandError::new(ErrorCode::OutOfRange, message)
    }

    /// Move the cursor and record why we stopped there.
    fn stop_at(&mut self, step: usize, reason: StopReason) -> SessionState {
        self.cursor = step.min(self.last_step());
        self.stop_reason = reason;
        self.session_state()
    }

    /// Find the next (or previous) trace index whose line has an enabled
    /// breakpoint, exclusive of the current cursor.
    fn scan_for_breakpoint(&self, forward: bool) -> Option<usize> {
        let lines: Vec<u32> = self
            .breakpoints
            .iter()
            .filter(|b| b.enabled)
            .map(|b| b.line)
            .collect();
        if lines.is_empty() {
            return None;
        }
        let hit = |idx: &usize| lines.contains(&self.trace[*idx].line);
        if forward {
            (self.cursor + 1..self.last_step()).find(hit)
        } else {
            (0..self.cursor).rev().find(hit)
        }
    }

    /// The steps at which execution is about to run `line`. The final step
    /// is the exited program and is never a hit.
    fn steps_on_line(&self, line: u32) -> impl Iterator<Item = u64> + '_ {
        self.trace[..self.last_step()]
            .iter()
            .enumerate()
            .filter(move |(_, e)| e.line == line)
            .map(|(step, _)| step as u64)
    }

    /// Every recorded hit of every breakpoint, in step order.
    fn all_hits(&self) -> Vec<TimelineHit> {
        let mut hits: Vec<TimelineHit> = self
            .breakpoints
            .iter()
            .flat_map(|b| {
                self.steps_on_line(b.line).map(|step| TimelineHit {
                    step,
                    breakpoint_id: b.id,
                })
            })
            .collect();
        hits.sort_by_key(|h| (h.step, h.breakpoint_id));
        hits
    }

    /// Run forward/backward until a breakpoint or the end of the recording.
    /// Running out of recording is reported as such, never as a breakpoint;
    /// at either end it is not an error, the session just stays there.
    fn do_continue(&mut self, forward: bool) -> Result<SessionState, CommandError> {
        match self.scan_for_breakpoint(forward) {
            Some(step) => {
                let line = self.trace[step].line;
                let hit = self.breakpoints.iter().find(|b| b.line == line);
                let reason = match hit {
                    Some(b) => StopReason::Breakpoint {
                        breakpoint_id: b.id,
                    },
                    None => StopReason::Step,
                };
                Ok(self.stop_at(step, reason))
            }
            None if forward => Ok(self.stop_at(self.last_step(), StopReason::EndOfRecording)),
            None => Ok(self.stop_at(0, StopReason::StartOfHistory)),
        }
    }

    /// Single step in either direction. In this mock, `step`, `next` and
    /// `stepi` all advance one trace entry: the trace is line-granular and
    /// `main` never calls into code we pretend to have line info for.
    fn do_step(&mut self, forward: bool) -> Result<SessionState, CommandError> {
        // Like the engine: a step at either end does not move and says
        // which end it is at.
        if forward {
            if self.exited() {
                return Ok(self.stop_at(self.cursor, StopReason::EndOfRecording));
            }
            Ok(self.stop_at(self.cursor + 1, StopReason::Step))
        } else {
            if self.cursor == 0 {
                return Ok(self.stop_at(0, StopReason::StartOfHistory));
            }
            Ok(self.stop_at(self.cursor - 1, StopReason::Step))
        }
    }

    /// `finish`: run to the end of the current function. `main` is the only
    /// frame with source, so this stops at `return 0;`, or at the end of the
    /// recording when already there.
    fn do_finish(&mut self) -> Result<SessionState, CommandError> {
        let ret = self.last_step() - 1; // line 11, `return 0;`
        if self.cursor < ret {
            Ok(self.stop_at(ret, StopReason::Step))
        } else {
            Ok(self.stop_at(self.last_step(), StopReason::EndOfRecording))
        }
    }

    /// `break` with `file:line` or a function name (`main`).
    fn do_break(&mut self, target: BreakTarget) -> Result<SessionState, CommandError> {
        let line = Self::resolve_break_target(&target)?;
        // Like the engine: a location that already has a breakpoint keeps
        // the one it has.
        if self.breakpoints.iter().any(|b| b.line == line) {
            return Ok(self.session_state());
        }
        let hits = self.steps_on_line(line).count() as u64;
        let id = self.next_bp_id;
        self.next_bp_id += 1;
        self.breakpoints.push(Breakpoint {
            id,
            source_id: Some(SOURCE_ID.to_owned()),
            file: FILE.to_owned(),
            line,
            symbol: None,
            addrs: Self::addrs_for_line(line),
            enabled: true,
            hits,
        });
        Ok(self.session_state())
    }

    /// Resolve a break target to a line of `loop_counter.c`.
    fn resolve_break_target(target: &BreakTarget) -> Result<u32, CommandError> {
        match target {
            BreakTarget::Function(name) if name == "main" => Ok(3),
            BreakTarget::Function(name) => Err(CommandError::new(
                ErrorCode::InvalidArgument,
                format!("unknown function {name:?}; the mock only knows `main`"),
            )),
            BreakTarget::Line { file, line } => {
                if file.rsplit('/').next() != Some(FILE) {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArgument,
                        format!("no source file named {file:?} in the mock session"),
                    ));
                }
                let max = LOOP_COUNTER_C.lines().count() as u32;
                if *line == 0 || *line > max {
                    return Err(CommandError::new(
                        ErrorCode::InvalidArgument,
                        format!("no code at {FILE}:{line}"),
                    ));
                }
                Ok(*line)
            }
        }
    }

    /// `delete`: remove exactly the breakpoint with this id.
    fn do_delete(&mut self, id: u32) -> Result<SessionState, CommandError> {
        let Some(pos) = self.breakpoints.iter().position(|b| b.id == id) else {
            return Err(CommandError::new(
                ErrorCode::UnknownBreakpoint,
                format!("no breakpoint with id {id}"),
            ));
        };
        self.breakpoints.remove(pos);
        Ok(self.session_state())
    }

    /// `seek`: jump the cursor to an absolute step (timeline scrub).
    fn do_seek(&mut self, step: u64) -> Result<SessionState, CommandError> {
        let last = self.last_step() as u64;
        if step > last {
            return Err(Self::out_of_range(&format!(
                "step {step} is past the end of the recording (0..={last})"
            )));
        }
        Ok(self.stop_at(step as usize, StopReason::Seek))
    }

    /// PSTATE NZCV as the loop's `subs`-style compare `i - 100` would leave
    /// them: N set while `i < 100` (negative difference), Z at `i == 100`,
    /// C set only when the subtraction does not borrow (`i >= 100` unsigned).
    fn flags(&self) -> PstateFlags {
        let i = self.entry().i.unwrap_or(0);
        let diff = i - 100;
        PstateFlags {
            n: diff < 0,
            z: diff == 0,
            c: i as u32 >= 100,
            v: false,
        }
    }
}

impl DebugBackend for MockBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: BackendKind::Mock,
            verbs: self.verbs.clone(),
        }
    }

    fn state(&mut self) -> SessionState {
        self.session_state()
    }

    fn sources(&mut self) -> Vec<SourceEntry> {
        if self.failure.is_some() {
            return Vec::new();
        }
        vec![SourceEntry {
            id: SOURCE_ID.to_owned(),
            file: FILE.to_owned(),
        }]
    }

    fn source(&mut self, id: &str) -> Result<SourceFile, SourceError> {
        if self.failure.is_some() || id != SOURCE_ID {
            return Err(SourceError::NotFound);
        }
        Ok(SourceFile {
            id: SOURCE_ID.to_owned(),
            file: FILE.to_owned(),
            lines: LOOP_COUNTER_C.lines().map(str::to_owned).collect(),
        })
    }

    fn stack(&mut self) -> Vec<Frame> {
        if self.failure.is_some() || self.exited() {
            return Vec::new();
        }
        let mut frames = vec![Frame {
            index: 0,
            pc: Self::hex(self.pc_value()),
            function: "main".to_owned(),
            source_id: Some(SOURCE_ID.to_owned()),
            file: FILE.to_owned(),
            line: self.entry().line,
        }];
        // A plausible libc caller frame with no source available, so the UI's
        // missing-source path is exercised.
        frames.push(Frame {
            index: 1,
            pc: Self::hex(0x0000_ffff_a7b2_84c4),
            function: "__libc_start_call_main".to_owned(),
            source_id: None,
            file: "libc-start.c".to_owned(),
            line: 74,
        });
        frames
    }

    fn locals(&mut self, frame: usize) -> LocalsResponse {
        if self.failure.is_some() || self.exited() {
            return LocalsResponse::unavailable();
        }
        match frame {
            0 => self.main_locals(),
            1 => Self::libc_frame_vars(),
            _ => LocalsResponse::unavailable(),
        }
    }

    fn registers(&mut self) -> Registers {
        if self.failure.is_some() || self.exited() {
            // No process, no registers.
            return Registers::unavailable();
        }
        let e = self.entry();
        let counter = e.counter.unwrap_or(0) as u64;
        let i = e.i.unwrap_or(0) as u64;
        let gprs = (0u64..=30)
            .map(|n| {
                // x0 tracks counter and x1 tracks i so scrubbing visibly
                // changes registers; the rest are stable, plausible values.
                let value = match n {
                    0 => counter,
                    1 => i,
                    29 => MAIN_SP,               // frame pointer
                    30 => 0x0000_ffff_a7b2_84c4, // link register -> libc
                    _ => 0x0000_aaaa_aaaa_0000 + n * 0x111,
                };
                Gpr {
                    name: format!("x{n}"),
                    value: Self::hex64(value),
                }
            })
            .collect();
        let f = self.flags();
        let raw = (u32::from(f.n) << 31)
            | (u32::from(f.z) << 30)
            | (u32::from(f.c) << 29)
            | (u32::from(f.v) << 28);
        Registers {
            available: true,
            gprs,
            sp: Self::hex64(MAIN_SP),
            pc: Self::hex64(self.pc_value()),
            pstate: Pstate {
                raw: format!("0x{raw:08x}"),
                flags: f,
            },
        }
    }

    fn timeline(&mut self) -> Timeline {
        if self.failure.is_some() {
            return Timeline::none();
        }
        Timeline {
            recording: true,
            current_step: self.cursor as u64,
            total_steps: self.last_step() as u64,
            checkpoints: self.checkpoints.clone(),
            hits: Some(self.all_hits()),
        }
    }

    fn command(&mut self, cmd: Command) -> Result<SessionState, CommandError> {
        if let Some(message) = &self.failure {
            return Err(CommandError::new(
                ErrorCode::SessionFailed,
                format!("the session failed: {message}"),
            ));
        }
        if !self.verbs.contains(&cmd.verb()) {
            return Err(CommandError::new(
                ErrorCode::Unsupported,
                format!("{} is not supported by this session", cmd.verb().as_str()),
            ));
        }
        match cmd {
            Command::Continue => self.do_continue(true),
            Command::ReverseContinue => self.do_continue(false),
            Command::Step | Command::Next | Command::Stepi => self.do_step(true),
            Command::ReverseStep | Command::ReverseNext | Command::ReverseStepi => {
                self.do_step(false)
            }
            Command::Finish => self.do_finish(),
            Command::Break(target) => self.do_break(target),
            Command::Delete(id) => self.do_delete(id),
            Command::Seek(step) => self.do_seek(step),
        }
    }
}

impl MockBackend {
    /// Session snapshot at the current cursor (the trait's `state` forwards
    /// here).
    fn session_state(&self) -> SessionState {
        if let Some(message) = &self.failure {
            return SessionState {
                status: Status::Failed,
                exit_code: None,
                error: Some(message.clone()),
                pc: String::new(),
                location: None,
                stop_reason: None,
                breakpoints: Vec::new(),
            };
        }
        let exited = self.exited();
        SessionState {
            status: if exited {
                Status::Exited
            } else {
                Status::Stopped
            },
            exit_code: exited.then_some(0),
            error: None,
            pc: if exited {
                String::new()
            } else {
                Self::hex(self.pc_value())
            },
            location: (!exited).then(|| Location {
                source_id: Some(SOURCE_ID.to_owned()),
                file: FILE.to_owned(),
                line: self.entry().line,
                column: 5,
            }),
            stop_reason: Some(self.stop_reason),
            breakpoints: self.breakpoints.clone(),
        }
    }

    fn main_locals(&self) -> LocalsResponse {
        let e = self.entry();
        let mut locals = vec![Variable {
            name: "counter".to_owned(),
            ty: "long".to_owned(),
            value: e
                .counter
                .map_or_else(|| "<uninitialized>".to_owned(), |c| c.to_string()),
            children: None,
        }];
        if let Some(i) = e.i {
            locals.push(Variable {
                name: "i".to_owned(),
                ty: "int".to_owned(),
                value: i.to_string(),
                children: None,
            });
        }
        LocalsResponse {
            available: true,
            args: vec![],
            locals,
        }
    }

    /// Arguments of the fake `__libc_start_call_main` frame; a nested struct
    /// so the UI's expandable-variable rendering is demonstrable.
    fn libc_frame_vars() -> LocalsResponse {
        let argv0 = Variable {
            name: "argv[0]".to_owned(),
            ty: "char *".to_owned(),
            value: "\"./loop_counter\"".to_owned(),
            children: None,
        };
        let args = vec![
            Variable {
                name: "main".to_owned(),
                ty: "int (*)(int, char **, char **)".to_owned(),
                value: Self::hex(MAIN_BASE + 12),
                children: None,
            },
            Variable {
                name: "argc".to_owned(),
                ty: "int".to_owned(),
                value: "1".to_owned(),
                children: None,
            },
            Variable {
                name: "argv".to_owned(),
                ty: "char **".to_owned(),
                value: "0xfffffffff408".to_owned(),
                children: Some(vec![argv0]),
            },
        ];
        LocalsResponse {
            available: true,
            args,
            locals: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brk(line: u32) -> Command {
        Command::Break(BreakTarget::Line {
            file: FILE.to_owned(),
            line,
        })
    }

    fn line_of(s: &SessionState) -> u32 {
        s.location.as_ref().expect("location").line
    }

    #[test]
    fn starts_at_entry() {
        let mut b = MockBackend::new();
        let s = b.state();
        assert_eq!(s.status, Status::Stopped);
        assert_eq!(s.stop_reason, Some(StopReason::Entry));
        assert_eq!(s.error, None);
        let loc = s.location.unwrap();
        assert_eq!(loc.line, 3);
        assert_eq!(loc.source_id.as_deref(), Some(SOURCE_ID));
    }

    #[test]
    fn reports_itself_as_mock_with_every_verb() {
        let caps = MockBackend::new().capabilities();
        assert_eq!(caps.backend, BackendKind::Mock);
        assert_eq!(caps.verbs, Verb::ALL);
    }

    #[test]
    fn step_moves_forward_and_reverse_step_returns() {
        let mut b = MockBackend::new();
        assert_eq!(line_of(&b.command(Command::Step).unwrap()), 4);
        assert_eq!(line_of(&b.command(Command::Step).unwrap()), 6);
        let s = b.command(Command::ReverseStep).unwrap();
        assert_eq!(line_of(&s), 4);
        assert_eq!(s.stop_reason, Some(StopReason::Step));
    }

    #[test]
    fn stepping_at_either_end_stays_there_and_says_which_end() {
        let mut b = MockBackend::new();
        for cmd in [Command::ReverseStep, Command::ReverseContinue] {
            let s = b.command(cmd).unwrap();
            assert_eq!(s.stop_reason, Some(StopReason::StartOfHistory));
            assert_eq!(b.timeline().current_step, 0);
        }
        b.command(Command::Continue).unwrap();
        let end = b.timeline().total_steps;
        for cmd in [Command::Step, Command::Continue, Command::Finish] {
            let s = b.command(cmd).unwrap();
            assert_eq!(s.stop_reason, Some(StopReason::EndOfRecording));
            assert_eq!(b.timeline().current_step, end);
        }
    }

    #[test]
    fn the_exited_point_has_nothing_to_read() {
        let mut b = MockBackend::new();
        let s = b.command(Command::Continue).unwrap();
        assert_eq!(s.status, Status::Exited);
        assert_eq!(s.pc, "");
        assert!(b.stack().is_empty());
        assert_eq!(b.registers(), Registers::unavailable());
        assert_eq!(b.locals(0), LocalsResponse::unavailable());
    }

    #[test]
    fn break_and_continue_hit_the_loop_body() {
        let mut b = MockBackend::new();
        let s = b.command(brk(7)).unwrap();
        assert_eq!(s.breakpoints.len(), 1);
        let id = s.breakpoints[0].id;
        let s = b.command(Command::Continue).unwrap();
        assert_eq!(
            s.stop_reason,
            Some(StopReason::Breakpoint { breakpoint_id: id })
        );
        assert_eq!(line_of(&s), 7);
        // The count is every hit in the recording, not the stops so far.
        assert_eq!(s.breakpoints[0].hits, 100);
        // i == 0 at the first hit.
        let locals = b.locals(0);
        let i = locals.locals.iter().find(|v| v.name == "i").unwrap();
        assert_eq!(i.value, "0");
        // Second hit: i == 1. The timeline lists all hundred hits, and the
        // session is on the second of them.
        b.command(Command::Continue).unwrap();
        let tl = b.timeline();
        let hits = tl.hits.expect("the mock lists hits");
        assert_eq!(hits.len(), 100);
        assert_eq!(hits[1].step, tl.current_step);
        assert_eq!(hits[1].breakpoint_id, id);
    }

    #[test]
    fn a_line_can_resolve_to_several_addresses() {
        let mut b = MockBackend::new();
        let s = b.command(brk(6)).unwrap();
        assert_eq!(s.breakpoints[0].addrs.len(), 2);
        let s = b.command(brk(7)).unwrap();
        assert_eq!(s.breakpoints[1].addrs.len(), 1);
    }

    #[test]
    fn reverse_continue_returns_to_previous_hit() {
        let mut b = MockBackend::new();
        let id = b.command(brk(7)).unwrap().breakpoints[0].id;
        b.command(Command::Continue).unwrap();
        b.command(Command::Continue).unwrap();
        let fwd = b.timeline().current_step;
        let s = b.command(Command::ReverseContinue).unwrap();
        assert_eq!(
            s.stop_reason,
            Some(StopReason::Breakpoint { breakpoint_id: id })
        );
        assert!(b.timeline().current_step < fwd);
        assert_eq!(line_of(&s), 7);
    }

    #[test]
    fn continue_with_no_hit_is_end_of_recording_not_a_breakpoint() {
        let mut b = MockBackend::new();
        let s = b.command(Command::Continue).unwrap();
        assert_eq!(s.status, Status::Exited);
        assert_eq!(s.exit_code, Some(0));
        assert_eq!(s.stop_reason, Some(StopReason::EndOfRecording));
        assert!(s.location.is_none());
        assert_eq!(b.timeline().hits, Some(Vec::new()));
        // The recording can still be rewound.
        let s = b.command(Command::ReverseStep).unwrap();
        assert_eq!(s.status, Status::Stopped);
        assert_eq!(line_of(&s), 11);
        // And a reverse continue with no breakpoint reports the other end.
        let s = b.command(Command::ReverseContinue).unwrap();
        assert_eq!(s.stop_reason, Some(StopReason::StartOfHistory));
        assert_eq!(b.timeline().current_step, 0);
    }

    #[test]
    fn a_breakpoint_behind_the_cursor_does_not_fake_a_forward_hit() {
        let mut b = MockBackend::new();
        b.command(brk(4)).unwrap();
        b.command(Command::Seek(50)).unwrap();
        let s = b.command(Command::Continue).unwrap();
        assert_eq!(s.stop_reason, Some(StopReason::EndOfRecording));
        assert_eq!(s.breakpoints[0].hits, 1);
    }

    #[test]
    fn seek_changes_variables_and_reports_seek() {
        let mut b = MockBackend::new();
        // Step 3 = first loop body stop (i=0); a later seek lands mid-loop.
        b.command(Command::Seek(3)).unwrap();
        let early = b.locals(0);
        b.command(Command::Seek(103)).unwrap();
        let late = b.locals(0);
        let counter_of = |l: &LocalsResponse| {
            l.locals
                .iter()
                .find(|v| v.name == "counter")
                .unwrap()
                .value
                .clone()
        };
        assert_ne!(counter_of(&early), counter_of(&late));
        let s = b.command(Command::Seek(3)).unwrap();
        assert_eq!(s.stop_reason, Some(StopReason::Seek));
        // Past the end is refused and leaves the cursor alone.
        let total = b.timeline().total_steps;
        let err = b.command(Command::Seek(total + 1)).unwrap_err();
        assert_eq!(err.code, ErrorCode::OutOfRange);
        assert_eq!(b.timeline().current_step, 3);
        assert!(b.command(Command::Seek(total)).is_ok());
    }

    #[test]
    fn delete_removes_exactly_one_breakpoint_and_continue_skips_it() {
        let mut b = MockBackend::new();
        let s = b.command(brk(7)).unwrap();
        let body = s.breakpoints[0].id;
        let s = b.command(brk(10)).unwrap();
        let printf = s.breakpoints[1].id;
        assert_ne!(body, printf);

        let s = b.command(Command::Delete(body)).unwrap();
        assert_eq!(s.breakpoints.len(), 1);
        assert_eq!(s.breakpoints[0].id, printf);
        // Continue no longer stops in the loop body: it runs to line 10.
        let s = b.command(Command::Continue).unwrap();
        assert_eq!(
            s.stop_reason,
            Some(StopReason::Breakpoint {
                breakpoint_id: printf
            })
        );
        assert_eq!(line_of(&s), 10);

        // Deleting something that is not there is an error, not a no-op.
        for id in [body, 42] {
            let err = b.command(Command::Delete(id)).unwrap_err();
            assert_eq!(err.code, ErrorCode::UnknownBreakpoint);
        }
        assert_eq!(b.state().breakpoints.len(), 1);
    }

    #[test]
    fn bad_break_targets_get_stable_codes() {
        let mut b = MockBackend::new();
        let cases = [
            (
                Command::Break(BreakTarget::Function("nope".into())),
                ErrorCode::InvalidArgument,
            ),
            (
                Command::Break(BreakTarget::Line {
                    file: "other.c".into(),
                    line: 3,
                }),
                ErrorCode::InvalidArgument,
            ),
            (brk(999), ErrorCode::InvalidArgument),
        ];
        for (cmd, code) in cases {
            assert_eq!(b.command(cmd).unwrap_err().code, code);
        }
        assert!(b
            .command(Command::Break(BreakTarget::Function("main".into())))
            .is_ok());
        // The same line again keeps the breakpoint that is already there.
        let s = b.command(brk(3)).unwrap();
        assert_eq!(s.breakpoints.len(), 1);
    }

    #[test]
    fn registers_track_the_loop() {
        let mut b = MockBackend::new();
        b.command(Command::Seek(103)).unwrap();
        let r = b.registers();
        assert_eq!(r.gprs.len(), 31);
        assert_eq!(r.gprs[0].name, "x0");
        assert_eq!(r.gprs[30].name, "x30");
        // While i < 100 the compare i-100 is negative: N set, C clear.
        assert!(r.pstate.flags.n);
        assert!(!r.pstate.flags.c);
        assert!(r.pstate.raw.starts_with("0x8"));
    }

    #[test]
    fn source_is_served_by_id_only() {
        let mut b = MockBackend::new();
        let list = b.sources();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].file, FILE);
        let src = b.source(&list[0].id).unwrap();
        assert_eq!(src.lines.len(), 12);
        assert!(src.lines[6].contains("counter += i"));
        for id in ["", FILE, "libc-start.c", "/etc/passwd", "../loop_counter.c"] {
            assert_eq!(b.source(id), Err(SourceError::NotFound), "{id:?}");
        }
        // The libc frame has a name but no readable source.
        assert_eq!(b.stack()[1].source_id, None);
    }

    #[test]
    fn nested_variables_expose_children() {
        let mut b = MockBackend::new();
        let vars = b.locals(1);
        let argv = vars.args.iter().find(|v| v.name == "argv").unwrap();
        let children = argv.children.as_ref().unwrap();
        assert_eq!(children[0].name, "argv[0]");
    }

    #[test]
    fn a_failed_session_says_so_and_refuses_commands() {
        let mut b = MockBackend::failed("recording refused: not an AArch64 binary");
        let s = b.state();
        assert_eq!(s.status, Status::Failed);
        assert_eq!(
            s.error.as_deref(),
            Some("recording refused: not an AArch64 binary")
        );
        assert_eq!(s.stop_reason, None);
        assert_eq!(s.exit_code, None);
        assert!(b.stack().is_empty());
        assert!(b.sources().is_empty());
        assert_eq!(b.timeline().total_steps, 0);
        assert_eq!(b.registers(), Registers::unavailable());
        assert_eq!(b.locals(0), LocalsResponse::unavailable());
        for cmd in [Command::Step, Command::Seek(1), brk(7)] {
            assert_eq!(b.command(cmd).unwrap_err().code, ErrorCode::SessionFailed);
        }
    }

    #[test]
    fn disabled_verbs_are_not_advertised_and_not_run() {
        let mut b = MockBackend::new().without_verbs(&[Verb::Finish, Verb::ReverseNext]);
        let caps = b.capabilities();
        assert!(!caps.verbs.contains(&Verb::Finish));
        assert!(!caps.verbs.contains(&Verb::ReverseNext));
        assert!(caps.verbs.contains(&Verb::Step));
        assert_eq!(
            b.command(Command::Finish).unwrap_err().code,
            ErrorCode::Unsupported
        );
        assert_eq!(b.timeline().current_step, 0);
    }
}

//! The live web-UI backend: a [`chronos_server::DebugBackend`] over a recorded
//! [`Recorder`]. The whole run is recorded up front, so the timeline scrubber and
//! every reverse operation are just seeks into the recording — dragging the
//! playhead left issues `reverse`/`seek` commands that reconstruct past state, and
//! the variable/register panels update to show the program as it was.

use anyhow::{Context, Result};
use chronos_record::Recorder;
use chronos_server::{
    BackendKind, BreakTarget, Breakpoint, Capabilities, Command, CommandError, ErrorCode, Frame,
    Gpr, LocalsResponse, Location, Pstate, PstateFlags, Registers, SessionState, SourceEntry,
    SourceError, SourceFile, SourceSet, Status, StopReason, Timeline, Variable, Verb,
};
use std::path::{Path, PathBuf};

/// A registered UI breakpoint (reverse breakpoints on source lines).
struct UiBreakpoint {
    id: u32,
    file: String,
    line: u32,
    addr: String,
}

/// The live backend. The recording is created lazily on first use, because it must
/// happen on the server's backend thread: a `ptrace` tracee can only be controlled
/// by the thread that attached to it, and the server moves the backend onto its own
/// thread. Constructing eagerly and moving would leave every tracee unreachable.
pub struct RecorderBackend {
    program: String,
    stop_file: String,
    stop_line: u64,
    rec: Option<Recorder>,
    init_error: Option<String>,
    breakpoints: Vec<UiBreakpoint>,
    next_bp: u32,
    last_reason: StopReason,
    /// The source files this session may show. Built from the target's line
    /// table and the permitted roots; the only way file contents are read.
    sources: SourceSet,
}

impl RecorderBackend {
    /// Prepare a backend that will record `program` up to `stop_file:stop_line` on
    /// first use. Recording (and thus `ptrace` attachment) is deferred to the
    /// backend thread; see the type-level note.
    pub fn new(program: &str, stop_file: &str, stop_line: u64) -> Result<RecorderBackend> {
        Ok(RecorderBackend {
            program: program.to_string(),
            stop_file: stop_file.to_string(),
            stop_line,
            rec: None,
            init_error: None,
            breakpoints: Vec::new(),
            next_bp: 1,
            last_reason: StopReason::Entry,
            sources: SourceSet::empty(),
        })
    }

    /// Work out which source files the UI may read: the files named in the
    /// target's line table that live under the target binary's directory, the
    /// current directory, or one of `extra_roots` (`--source-root`). Only reads
    /// the ELF file, so it is safe to call before the backend changes threads.
    pub fn load_sources(&mut self, extra_roots: &[PathBuf]) {
        self.sources = session_sources(&self.program, extra_roots);
    }

    /// The source id and display name for a file name reported by the engine
    /// (a full debug-info path or just a base name).
    fn source_ref(&self, debug_file: &str) -> (Option<String>, String) {
        let id = self
            .sources
            .id_for(debug_file)
            .or_else(|| self.sources.id_for_basename(&basename(debug_file)));
        let display = id
            .and_then(|id| self.sources.display_for(id))
            .map(str::to_owned)
            .unwrap_or_else(|| basename(debug_file));
        (id.map(str::to_owned), display)
    }

    /// Why a continue stopped: on one of our breakpoints, or because the
    /// recording ran out in that direction.
    fn reason_after_continue(&self, forward: bool) -> StopReason {
        let pc = self
            .rec
            .as_ref()
            .and_then(|r| r.pc().ok())
            .map(|p| format!("{p}"));
        let hit = pc.and_then(|pc| self.breakpoints.iter().find(|b| b.addr == pc));
        match hit {
            Some(b) => StopReason::Breakpoint {
                breakpoint_id: b.id,
            },
            None if forward => StopReason::EndOfRecording,
            None => StopReason::StartOfHistory,
        }
    }

    /// Ensure the recording exists, recording on this — the backend — thread.
    fn ensure(&mut self) {
        if self.rec.is_none() && self.init_error.is_none() {
            match Recorder::record_until(&self.program, &[], &self.stop_file, self.stop_line) {
                Ok(mut rec) => {
                    // Position at a live replay point near the end so reads succeed
                    // even if the original run reached exit.
                    let target = rec.total_steps().saturating_sub(1);
                    let _ = rec.seek(target);
                    self.rec = Some(rec);
                }
                Err(e) => self.init_error = Some(e.to_string()),
            }
        }
    }

    fn current_location(&self) -> Option<Location> {
        let rec = self.rec.as_ref()?;
        let inf = rec.inferior().ok()?;
        let pc = inf.pc().ok()?;
        let row = inf.source_at(pc)?;
        let (source_id, file) = self.source_ref(&row.file);
        Some(Location {
            source_id,
            file,
            line: row.line as u32,
            column: row.column as u32,
        })
    }

    fn wire_breakpoints(&self) -> Vec<Breakpoint> {
        self.breakpoints
            .iter()
            .map(|b| Breakpoint {
                id: b.id,
                source_id: self.source_ref(&b.file).0,
                file: b.file.clone(),
                line: b.line,
                addrs: vec![b.addr.clone()],
                enabled: true,
                hits: 0,
            })
            .collect()
    }

    fn handle_command(&mut self, cmd: &Command) -> Result<(), CommandError> {
        self.ensure();
        if self.rec.is_none() {
            return Err(CommandError::new(
                ErrorCode::SessionFailed,
                self.init_error
                    .clone()
                    .unwrap_or_else(|| "not recorded".into()),
            ));
        }
        // The engine does not yet say why an operation failed, so every engine
        // error is reported as "cannot go there".
        let engine =
            |e: &dyn std::fmt::Display| CommandError::new(ErrorCode::OutOfRange, e.to_string());
        // The `is_none` check above returns early, so the recording is present here.
        let rec = self.rec.as_mut().expect("recording present");
        match cmd {
            Command::Seek(step) => {
                rec.seek(*step).map_err(|e| engine(&e))?;
                self.last_reason = StopReason::Seek;
            }
            Command::Step | Command::Next => {
                rec.forward_step().map_err(|e| engine(&e))?;
                self.last_reason = StopReason::Step;
            }
            Command::Stepi => {
                rec.stepi().map_err(|e| engine(&e))?;
                self.last_reason = StopReason::Step;
            }
            Command::Continue => {
                rec.forward_continue().map_err(|e| engine(&e))?;
                self.last_reason = self.reason_after_continue(true);
            }
            Command::ReverseStep | Command::ReverseNext => {
                rec.reverse_step().map_err(|e| engine(&e))?;
                self.last_reason = StopReason::Step;
            }
            Command::ReverseStepi => {
                rec.reverse_stepi().map_err(|e| engine(&e))?;
                self.last_reason = StopReason::Step;
            }
            Command::ReverseContinue => {
                rec.reverse_continue().map_err(|e| engine(&e))?;
                self.last_reason = self.reason_after_continue(false);
            }
            Command::Break(BreakTarget::Line { file, line }) => {
                let engine_id = rec
                    .add_breakpoint(file, u64::from(*line))
                    .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))?;
                let addr = rec
                    .breakpoints()
                    .into_iter()
                    .find(|b| b.id == engine_id)
                    .and_then(|b| b.addrs.first().copied())
                    .map(|a| a.to_string())
                    .unwrap_or_default();
                let id = self.next_bp;
                self.next_bp += 1;
                self.breakpoints.push(UiBreakpoint {
                    id,
                    file: basename(file),
                    line: *line,
                    addr,
                });
            }
            Command::Break(BreakTarget::Function(_)) => {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "break needs file:line",
                ));
            }
            Command::Delete(id) => {
                let before = self.breakpoints.len();
                self.breakpoints.retain(|b| b.id != *id);
                if self.breakpoints.len() == before {
                    return Err(CommandError::new(
                        ErrorCode::UnknownBreakpoint,
                        format!("no breakpoint with id {id}"),
                    ));
                }
            }
            Command::Finish => {
                return Err(CommandError::new(
                    ErrorCode::Unsupported,
                    "finish is not supported by this session",
                ));
            }
        }
        Ok(())
    }
}

impl chronos_server::DebugBackend for RecorderBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: BackendKind::Live,
            verbs: vec![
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
            ],
        }
    }

    fn state(&mut self) -> SessionState {
        self.ensure();
        let pc = self
            .rec
            .as_ref()
            .and_then(|r| r.pc().ok())
            .map(|p| format!("{p}"))
            .unwrap_or_default();
        let status = if self.rec.is_some() {
            Status::Stopped
        } else {
            Status::Failed
        };
        SessionState {
            status,
            exit_code: None,
            error: self.init_error.clone(),
            pc,
            location: self.current_location(),
            stop_reason: self.rec.is_some().then_some(self.last_reason),
            breakpoints: self.wire_breakpoints(),
        }
    }

    fn sources(&mut self) -> Vec<SourceEntry> {
        self.sources.list()
    }

    fn source(&mut self, id: &str) -> std::result::Result<SourceFile, SourceError> {
        // `id` comes from the browser. It is only ever looked up in the set
        // built by `load_sources`; it is never used as a path.
        self.sources.read(id)
    }

    fn stack(&mut self) -> Vec<Frame> {
        self.ensure();
        let Some(rec) = self.rec.as_ref() else {
            return Vec::new();
        };
        rec.inferior()
            .ok()
            .and_then(|inf| inf.backtrace().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|f| {
                let (source_id, file) = match f.file.as_deref() {
                    Some(file) => self.source_ref(file),
                    None => (None, String::new()),
                };
                Frame {
                    index: f.index,
                    pc: format!("{}", f.pc),
                    function: f.function.unwrap_or_else(|| "??".into()),
                    source_id,
                    file,
                    line: f.line.unwrap_or(0) as u32,
                }
            })
            .collect()
    }

    fn locals(&mut self, frame: usize) -> LocalsResponse {
        self.ensure();
        let Some(rec) = self.rec.as_mut() else {
            return LocalsResponse {
                args: Vec::new(),
                locals: Vec::new(),
            };
        };
        let _ = rec.select_frame(frame);
        let Ok(inf) = rec.inferior() else {
            return LocalsResponse {
                args: Vec::new(),
                locals: Vec::new(),
            };
        };
        let to_wire = |v: Vec<(String, String, String)>| {
            v.into_iter()
                .map(|(name, ty, value)| Variable {
                    name,
                    ty,
                    value,
                    children: None,
                })
                .collect()
        };
        let args = inf.frame_variables(true).unwrap_or_default();
        let locals = inf.frame_variables(false).unwrap_or_default();
        LocalsResponse {
            args: to_wire(args),
            locals: to_wire(locals),
        }
    }

    fn registers(&mut self) -> Registers {
        self.ensure();
        let regs = self
            .rec
            .as_ref()
            .and_then(|r| r.inferior().ok())
            .and_then(|inf| inf.registers().ok())
            .unwrap_or_default();
        let gprs = (0..31)
            .map(|i| Gpr {
                name: format!("x{i}"),
                value: format!("{:#018x}", regs.regs[i]),
            })
            .collect();
        let f = regs.flags();
        Registers {
            gprs,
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
        self.ensure();
        let Some(rec) = self.rec.as_ref() else {
            return Timeline {
                recording: false,
                current_step: 0,
                total_steps: 0,
                checkpoints: Vec::new(),
                hits: Vec::new(),
            };
        };
        let checkpoints = rec
            .checkpoint_steps()
            .into_iter()
            .enumerate()
            .map(|(id, step)| chronos_server::Checkpoint {
                id: id as u32,
                step,
            })
            .collect();
        Timeline {
            recording: true,
            current_step: rec.current_step(),
            total_steps: rec.total_steps(),
            checkpoints,
            hits: Vec::new(),
        }
    }

    fn command(&mut self, cmd: Command) -> std::result::Result<SessionState, CommandError> {
        self.handle_command(&cmd)?;
        Ok(self.state())
    }
}

/// The `basename` of a path.
fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// The source files of `program` that the UI may read: every file named in
/// its line table that resolves inside the target binary's directory tree, the
/// current working directory, or one of `extra_roots`. A target whose debug info
/// cannot be read simply has no readable sources.
fn session_sources(program: &str, extra_roots: &[PathBuf]) -> SourceSet {
    use chronos_dwarf::{ElfImage, LineTable};
    let files: Vec<String> = match ElfImage::load(program)
        .ok()
        .and_then(|elf| LineTable::build(&elf).ok())
    {
        Some(table) => {
            let mut files: Vec<String> = table
                .rows()
                .iter()
                .filter(|row| !row.end_sequence && !row.file.is_empty())
                .map(|row| row.file.clone())
                .collect();
            files.sort();
            files.dedup();
            files
        }
        None => Vec::new(),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    SourceSet::for_target(Path::new(program), &cwd, extra_roots, files)
}

/// Launch the UI server for `program`, recording up to `stop_file:stop_line`.
pub fn run(
    program: &str,
    port: Option<u16>,
    stop_file: &str,
    stop_line: u64,
    source_roots: &[PathBuf],
) -> Result<()> {
    let mut backend = RecorderBackend::new(program, stop_file, stop_line)?;
    backend.load_sources(source_roots);
    chronos_server::serve(backend, port)
}

/// Compute a default recording stop point for `program`: the highest source line
/// with code inside `main`. Recording to there covers all of `main`'s computation.
pub fn default_stop(program: &str) -> Result<(String, u64)> {
    use chronos_dwarf::{DwarfInfo, ElfImage, LineTable};
    let elf = ElfImage::load(program).context("loading target for stop detection")?;
    let info = DwarfInfo::build(&elf)?;
    let lt = LineTable::build(&elf)?;
    let main = info
        .subprogram_by_name("main")
        .context("target has no main() with debug info")?;
    // Highest line-table row within main's PC range.
    let mut best: Option<(u64, String)> = None;
    for row in lt.rows() {
        if row.end_sequence || row.addr < main.low_pc || row.addr >= main.high_pc {
            continue;
        }
        if best.as_ref().map(|(l, _)| row.line > *l).unwrap_or(true) {
            best = Some((row.line, row.file.clone()));
        }
    }
    let (line, file) = best.context("no line info in main")?;
    Ok((basename(&file), line))
}

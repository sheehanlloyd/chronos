//! The live web-UI backend: a [`chronos_server::DebugBackend`] over a recorded
//! [`Recorder`]. The whole run is recorded up front, so the timeline scrubber and
//! every reverse operation are just seeks into the recording — dragging the
//! playhead left issues `reverse`/`seek` commands that reconstruct past state, and
//! the variable/register panels update to show the program as it was.

use anyhow::{Context, Result};
use chronos_record::Recorder;
use chronos_server::{
    Breakpoint, Command, Frame, Gpr, LocalsResponse, Location, Pstate, PstateFlags, Registers,
    SessionState, SourceFile, Status, StopReason, Timeline, Variable,
};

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
        })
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
        Some(Location {
            file: basename(&row.file),
            line: row.line as u32,
            column: row.column as u32,
        })
    }

    fn wire_breakpoints(&self) -> Vec<Breakpoint> {
        self.breakpoints
            .iter()
            .map(|b| Breakpoint {
                id: b.id,
                file: b.file.clone(),
                line: b.line,
                addr: b.addr.clone(),
                enabled: true,
                hits: 0,
            })
            .collect()
    }

    fn handle_command(&mut self, cmd: &Command) -> Result<(), String> {
        self.ensure();
        let arg = cmd.arg.as_deref().unwrap_or("");
        if self.rec.is_none() {
            return Err(self
                .init_error
                .clone()
                .unwrap_or_else(|| "not recorded".into()));
        }
        // The `is_none` check above returns early, so the recording is present here.
        let rec = self.rec.as_mut().expect("recording present");
        match cmd.cmd.as_str() {
            "seek" => {
                let step: u64 = arg
                    .parse()
                    .map_err(|_| "seek needs a step number".to_string())?;
                rec.seek(step).map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Reverse;
            }
            "step" | "next" => {
                rec.forward_step().map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Step;
            }
            "stepi" => {
                rec.stepi().map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Step;
            }
            "continue" => {
                rec.forward_continue().map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Breakpoint;
            }
            "reverse_step" | "reverse_next" => {
                rec.reverse_step().map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Reverse;
            }
            "reverse_stepi" => {
                rec.reverse_stepi().map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Reverse;
            }
            "reverse_continue" => {
                rec.reverse_continue().map_err(|e| e.to_string())?;
                self.last_reason = StopReason::Reverse;
            }
            "break" => {
                let (file, line) = parse_file_line(arg).ok_or("break needs file:line")?;
                let engine_id = rec.add_breakpoint(&file, line).map_err(|e| e.to_string())?;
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
                    file: basename(&file),
                    line: line as u32,
                    addr,
                });
            }
            "delete" => {
                if let Ok(id) = arg.parse::<u32>() {
                    self.breakpoints.retain(|b| b.id != id);
                }
            }
            other => return Err(format!("unknown command: {other}")),
        }
        Ok(())
    }
}

impl chronos_server::DebugBackend for RecorderBackend {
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
            Status::Exited
        };
        SessionState {
            status,
            exit_code: None,
            pc,
            location: self.current_location(),
            stop_reason: self.last_reason,
            breakpoints: self.wire_breakpoints(),
        }
    }

    fn source(&mut self, file: &str) -> Option<SourceFile> {
        self.ensure();
        let rec = self.rec.as_ref()?;
        // Try the recorded path via the current source row, else read by basename.
        let text = rec
            .source_row()
            .ok()
            .flatten()
            .map(|r| r.file)
            .filter(|f| basename(f) == basename(file))
            .and_then(|f| std::fs::read_to_string(&f).ok())
            .or_else(|| std::fs::read_to_string(file).ok())
            .or_else(|| std::fs::read_to_string(basename(file)).ok())?;
        Some(SourceFile {
            file: basename(file),
            lines: text.lines().map(|l| l.to_string()).collect(),
        })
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
            .map(|f| Frame {
                index: f.index,
                pc: format!("{}", f.pc),
                function: f.function.unwrap_or_else(|| "??".into()),
                file: f.file.unwrap_or_default(),
                line: f.line.unwrap_or(0) as u32,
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
        let Ok(inf) = rec.inferior_mut() else {
            return LocalsResponse {
                args: Vec::new(),
                locals: Vec::new(),
            };
        };
        let _ = inf.select_frame(frame);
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

    fn command(&mut self, cmd: Command) -> std::result::Result<SessionState, String> {
        self.handle_command(&cmd)?;
        Ok(self.state())
    }
}

/// The `basename` of a path.
fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// Parse `file.c:line`.
fn parse_file_line(s: &str) -> Option<(String, u64)> {
    let (file, line) = s.rsplit_once(':')?;
    Some((file.to_string(), line.parse().ok()?))
}

/// Launch the UI server for `program`, recording up to `stop_file:stop_line`.
pub fn run(program: &str, port: Option<u16>, stop_file: &str, stop_line: u64) -> Result<()> {
    let backend = RecorderBackend::new(program, stop_file, stop_line)?;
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

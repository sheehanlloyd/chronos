//! A recorded session as the user sees it.
//!
//! Both front ends — the `chronos replay` REPL and the web UI backend — go
//! through [`Session`]. It is the single implementation of:
//!
//! - where the session is ([`Session::place`]: step, PC, file and line, or
//!   "the program has exited here"),
//! - what a move did ([`Session::run`] returns a [`Stop`] taken from the
//!   engine's own outcome, never guessed from the PC),
//! - breakpoints (the engine's list is the only list),
//! - what can be read at the current point (frames, variables, registers).
//!
//! Because both front ends print what these return, `seek N` followed by
//! `where` in the REPL and the web API's state after `seek N` name the same
//! step, PC, file, line and variable values.
//!
//! # Where a new session is
//!
//! A fresh recording is positioned at its **final recorded point**. That is a
//! live point when recording stopped at a source line, and the exited point
//! (no process, nothing to read) when the program ran to its exit.

use std::path::{Path, PathBuf};

use chronos_arch::{UserRegs, VirtAddr};
use chronos_record::{
    BreakpointId, BreakpointInfo, ContinueOutcome, ObservationMode, Position, RecordError,
    RecordOptions, Recorder, StepOutcome,
};
use chronos_server::{BreakTarget, SourceSet};

/// Where recording stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopAt {
    /// When execution first reaches this source line (or the program exits
    /// first).
    Line {
        /// File name as the debug information knows it.
        file: String,
        /// 1-based line.
        line: u64,
    },
    /// When the program exits.
    Exit,
}

impl std::fmt::Display for StopAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopAt::Line { file, line } => write!(f, "{file}:{line}"),
            StopAt::Exit => write!(f, "program exit"),
        }
    }
}

/// A move the user can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Jump to a step.
    Seek(u64),
    /// One instruction forward.
    Stepi,
    /// One source line forward, into calls.
    Step,
    /// One source line forward, over calls.
    Next,
    /// Forward to the next breakpoint hit.
    Continue,
    /// One instruction backward.
    ReverseStepi,
    /// One source line backward, into calls.
    ReverseStep,
    /// One source line backward, over calls.
    ReverseNext,
    /// Backward to the previous breakpoint hit.
    ReverseContinue,
}

/// Why the session is where it is after a move. Taken from the engine's
/// outcome for that move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A seek landed here.
    Seek,
    /// A step moved here.
    Step,
    /// A continue stopped on this breakpoint.
    Breakpoint(u32),
    /// There was nothing later to stop at; the session is at the final step.
    EndOfRecording,
    /// There was nothing earlier to stop at; the session is at step 0.
    StartOfHistory,
}

impl Stop {
    /// The words both front ends use for this stop. `None` for a plain seek
    /// or step, which need no comment.
    pub fn describe(self) -> Option<String> {
        match self {
            Stop::Seek | Stop::Step => None,
            Stop::Breakpoint(id) => Some(format!("breakpoint {id} hit")),
            Stop::EndOfRecording => Some("end of recording".to_owned()),
            Stop::StartOfHistory => Some("start of history".to_owned()),
        }
    }
}

/// A source position, named the way the user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePos {
    /// Id for the web UI's source endpoint; `None` when the file is not one
    /// the session may read.
    pub source_id: Option<String>,
    /// Display name: the path relative to its source root when the file is
    /// readable, otherwise the path as the debug information has it.
    pub file: String,
    /// 1-based line.
    pub line: u64,
    /// 1-based column, 0 when unknown.
    pub column: u64,
}

/// What is at the current step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum At {
    /// A live point.
    Live {
        /// Program counter.
        pc: VirtAddr,
        /// Source position, when the PC has line information.
        source: Option<SourcePos>,
    },
    /// The program had exited by this point; there is nothing to read.
    Exited {
        /// The exit status.
        code: i32,
    },
}

/// Where the session is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// Current step.
    pub step: u64,
    /// Final step of the recording.
    pub total: u64,
    /// What is there.
    pub at: At,
}

impl std::fmt::Display for Place {
    /// The REPL's `where` line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}/{}] ", self.step, self.total)?;
        match &self.at {
            At::Live {
                pc,
                source: Some(s),
            } => write!(f, "{pc} at {}:{}", s.file, s.line),
            At::Live { pc, source: None } => write!(f, "{pc} (no line information)"),
            At::Exited { code } => write!(
                f,
                "the program has exited with status {code}; there is no state to read here"
            ),
        }
    }
}

/// One stack frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameInfo {
    /// 0 is the innermost frame.
    pub index: usize,
    /// Program counter (a return address for caller frames).
    pub pc: VirtAddr,
    /// Function name, when known.
    pub function: Option<String>,
    /// Source position, when known.
    pub source: Option<SourcePos>,
}

/// A variable: name, type and formatted value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Var {
    /// Name.
    pub name: String,
    /// Type name.
    pub ty: String,
    /// Value, formatted by the debugger core (the same text `print` gives).
    pub value: String,
}

/// A breakpoint, with its file named the way the user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakpointView {
    /// The engine's record: id, line, symbol, addresses, hit count.
    pub info: BreakpointInfo,
    /// Source id of the file, when it is readable.
    pub source_id: Option<String>,
    /// Display name of the file; empty for a symbol breakpoint.
    pub file: String,
}

impl std::fmt::Display for BreakpointView {
    /// One line of the REPL's `info breakpoints`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let b = &self.info;
        write!(f, "{}  ", b.id)?;
        match &b.symbol {
            Some(symbol) => write!(f, "{symbol}")?,
            None => write!(f, "{}:{}", self.file, b.line)?,
        }
        let addrs: Vec<String> = b.addrs.iter().map(|a| a.to_string()).collect();
        write!(
            f,
            "  at {}  ({} in the recording)",
            addrs.join(", "),
            plural(b.hits, "hit")
        )
    }
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The most breakpoint hits listed on the timeline. A breakpoint inside a hot
/// loop can have hundreds of thousands; beyond this they are not listed.
pub const MAX_LISTED_HITS: usize = 5000;

/// A recording plus the source files that belong to it.
pub struct Session {
    rec: Recorder,
    sources: SourceSet,
    /// The breakpoint set the cached hits were computed for, and the hits.
    hits_cache: Option<(Vec<BreakpointInfo>, HitList)>,
}

/// `(step, breakpoint id)` in step order, or `None` when not listed.
type HitList = Option<Vec<(u64, u32)>>;

impl Session {
    /// Record `program` and return the session, positioned at the final
    /// recorded point. Must be called on the thread that will make every
    /// later call: the processes the engine holds are tied to it.
    pub fn record(
        program: &str,
        stop: &StopAt,
        sources: SourceSet,
        opts: RecordOptions,
    ) -> Result<Session, RecordError> {
        let rec = match stop {
            StopAt::Line { file, line } => {
                Recorder::record_until_with(program, &[], file, *line, opts)?
            }
            StopAt::Exit => Recorder::record_with(program, &[], opts)?,
        };
        Ok(Session {
            rec,
            sources,
            hits_cache: None,
        })
    }

    /// The engine, for read-only facts (`total_steps`, `checkpoint_steps`,
    /// `stats`) and for `print` and `verify`.
    pub fn recorder(&self) -> &Recorder {
        &self.rec
    }

    /// The engine, mutably. Front ends should prefer the methods below so
    /// they keep agreeing with each other.
    pub fn recorder_mut(&mut self) -> &mut Recorder {
        &mut self.rec
    }

    /// The source files this session may show.
    pub fn sources(&self) -> &SourceSet {
        &self.sources
    }

    // ---- position ----------------------------------------------------------

    /// Where the session is. Fails only if the live process cannot be read.
    pub fn place(&self) -> Result<Place, RecordError> {
        let total = self.rec.total_steps();
        let at = match self.rec.position() {
            Position::Exited { code, .. } => At::Exited { code },
            Position::Live { .. } => At::Live {
                pc: self.rec.pc()?,
                source: self
                    .rec
                    .source_row()?
                    .map(|row| self.source_pos(&row.file, row.line, row.column)),
            },
        };
        Ok(Place {
            step: self.rec.current_step(),
            total,
            at,
        })
    }

    /// Name a debug-info file the way the user sees it.
    fn source_pos(&self, debug_file: &str, line: u64, column: u64) -> SourcePos {
        let (source_id, file) = self.file_ref(debug_file);
        SourcePos {
            source_id,
            file,
            line,
            column,
        }
    }

    /// The source id and display name for a debug-info path. The path is
    /// looked up exactly as the debug information spells it, so two files
    /// with the same base name stay apart.
    pub fn file_ref(&self, debug_file: &str) -> (Option<String>, String) {
        match self.sources.id_for(debug_file) {
            Some(id) => (
                Some(id.to_owned()),
                self.sources
                    .display_for(id)
                    .unwrap_or(debug_file)
                    .to_owned(),
            ),
            None => (None, debug_file.to_owned()),
        }
    }

    // ---- moving ------------------------------------------------------------

    /// Carry out a move and say why the session is where it now is. On an
    /// error the session has not moved.
    pub fn run(&mut self, op: Op) -> Result<Stop, RecordError> {
        let step = |outcome: StepOutcome| match outcome {
            StepOutcome::Moved { .. } => Stop::Step,
            StepOutcome::StartOfHistory => Stop::StartOfHistory,
            StepOutcome::EndOfRecording => Stop::EndOfRecording,
        };
        let cont = |outcome: ContinueOutcome| match outcome {
            ContinueOutcome::Breakpoint { id, .. } => Stop::Breakpoint(id.0),
            ContinueOutcome::StartOfHistory => Stop::StartOfHistory,
            ContinueOutcome::EndOfRecording => Stop::EndOfRecording,
        };
        Ok(match op {
            Op::Seek(target) => {
                self.rec.seek(target)?;
                Stop::Seek
            }
            Op::Stepi => step(self.rec.stepi()?),
            Op::Step => step(self.rec.forward_step()?),
            Op::Next => step(self.rec.forward_next()?),
            Op::ReverseStepi => step(self.rec.reverse_stepi()?),
            Op::ReverseStep => step(self.rec.reverse_step()?),
            Op::ReverseNext => step(self.rec.reverse_next()?),
            Op::Continue => cont(self.rec.forward_continue()?),
            Op::ReverseContinue => cont(self.rec.reverse_continue()?),
        })
    }

    // ---- breakpoints ---------------------------------------------------------

    /// Add a breakpoint and return its id.
    ///
    /// `file:line` goes to the engine's line breakpoints. The file may be a
    /// display name from [`Session::sources`] (which is what the web UI
    /// sends) or any name the debug information knows; a line without code
    /// moves to the next line that has some. A function name goes to the
    /// engine's symbol breakpoints: the breakpoint is on the function's first
    /// instruction, before its prologue. Asking for a location that already
    /// has a breakpoint returns the id of the one that is there.
    pub fn add_breakpoint(&mut self, target: &BreakTarget) -> Result<BreakpointId, RecordError> {
        match target {
            BreakTarget::Line { file, line } => {
                let file = self
                    .sources
                    .debug_name_for_display(file)
                    .unwrap_or(file.as_str())
                    .to_owned();
                self.rec.add_breakpoint(&file, u64::from(*line))
            }
            BreakTarget::Function(name) => self.rec.add_breakpoint_symbol(name),
        }
    }

    /// Remove a breakpoint. An id that is not set is
    /// [`RecordError::NoSuchBreakpoint`].
    pub fn remove_breakpoint(&mut self, id: u32) -> Result<(), RecordError> {
        self.rec.remove_breakpoint(BreakpointId(id))
    }

    /// The engine's breakpoints, in creation order.
    pub fn breakpoints(&self) -> Vec<BreakpointView> {
        self.rec
            .breakpoints()
            .into_iter()
            .map(|info| {
                let (source_id, file) = if info.symbol.is_some() {
                    (None, String::new())
                } else {
                    self.file_ref(&info.file)
                };
                BreakpointView {
                    info,
                    source_id,
                    file,
                }
            })
            .collect()
    }

    /// One breakpoint by id.
    pub fn breakpoint(&self, id: BreakpointId) -> Option<BreakpointView> {
        self.breakpoints().into_iter().find(|b| b.info.id == id)
    }

    /// Every recorded point at which a breakpoint is hit, as
    /// `(step, breakpoint id)` in step order (the lowest id when several
    /// breakpoints share an address, as `continue` reports it).
    ///
    /// `None` when the list cannot be given truthfully or briefly: the
    /// recording is too long for the engine to have kept every step's PC, or
    /// there are more than [`MAX_LISTED_HITS`] hits. The per-breakpoint count
    /// in [`BreakpointInfo::hits`] is always available.
    pub fn hits(&mut self) -> Option<Vec<(u64, u32)>> {
        let bps = self.rec.breakpoints();
        if let Some((key, hits)) = &self.hits_cache {
            if *key == bps {
                return hits.clone();
            }
        }
        let hits = self.compute_hits(&bps);
        self.hits_cache = Some((bps, hits.clone()));
        hits
    }

    fn compute_hits(&self, bps: &[BreakpointInfo]) -> HitList {
        if bps.is_empty() {
            return Some(Vec::new());
        }
        if self.rec.observation_mode() != ObservationMode::Full {
            return None;
        }
        let expected: u64 = bps.iter().map(|b| b.hits).sum();
        if expected > MAX_LISTED_HITS as u64 {
            return None;
        }
        let mut hits = Vec::new();
        let mut step = 0u64;
        // Complete observations exist for every live step in `Full` mode.
        while let Some(obs) = self.rec.recorded_observation(step) {
            let pc = VirtAddr(obs.pc);
            if let Some(id) = bps
                .iter()
                .filter(|b| b.addrs.contains(&pc))
                .map(|b| b.id.0)
                .min()
            {
                hits.push((step, id));
            }
            step += 1;
        }
        Some(hits)
    }

    // ---- reading -------------------------------------------------------------

    /// The call stack, innermost first. [`RecordError::NoLiveState`] at the
    /// exited point.
    pub fn frames(&self) -> Result<Vec<FrameInfo>, RecordError> {
        let inf = self.rec.inferior()?;
        Ok(inf
            .backtrace()?
            .into_iter()
            .map(|f| {
                // A caller frame's PC is a return address; the call itself is
                // the instruction before it.
                let lookup = if f.index == 0 {
                    f.pc
                } else {
                    VirtAddr(f.pc.raw().wrapping_sub(1))
                };
                let source = inf
                    .source_at(lookup)
                    .map(|row| self.source_pos(&row.file, row.line, row.column));
                FrameInfo {
                    index: f.index,
                    pc: f.pc,
                    function: f.function,
                    source,
                }
            })
            .collect())
    }

    /// Select the frame `print` and [`Session::variables`] read from. Every
    /// move selects frame 0 again.
    pub fn select_frame(&mut self, index: usize) -> Result<(), RecordError> {
        self.rec.select_frame(index)
    }

    /// The parameters and locals of the selected frame.
    pub fn variables(&self) -> Result<(Vec<Var>, Vec<Var>), RecordError> {
        let inf = self.rec.inferior()?;
        let to_vars = |v: Vec<(String, String, String)>| {
            v.into_iter()
                .map(|(name, ty, value)| Var { name, ty, value })
                .collect()
        };
        Ok((
            to_vars(inf.frame_variables(true)?),
            to_vars(inf.frame_variables(false)?),
        ))
    }

    /// Evaluate an expression in the selected frame.
    pub fn print(&self, expr: &str) -> Result<String, RecordError> {
        self.rec.print(expr)
    }

    /// The register file. [`RecordError::NoLiveState`] at the exited point.
    pub fn registers(&self) -> Result<UserRegs, RecordError> {
        self.rec.registers()
    }
}

/// The source files of `program` that a session may read: every file named in
/// its line table, under its full debug-info path, that resolves inside the
/// directory of the target binary, the current working directory, or one of
/// `extra_roots`. Reads only the ELF file. A target whose debug information
/// cannot be read has no readable sources.
pub fn session_sources(program: &str, extra_roots: &[PathBuf]) -> SourceSet {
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

/// The default place to stop recording `program`: the highest source line
/// with code inside `main`. Recording to there covers all of `main`.
pub fn default_stop(program: &str) -> anyhow::Result<StopAt> {
    use anyhow::Context;
    use chronos_dwarf::{DwarfInfo, ElfImage, LineTable};
    let elf = ElfImage::load(program).context("loading target for stop detection")?;
    let info = DwarfInfo::build(&elf)?;
    let lt = LineTable::build(&elf)?;
    let main = info
        .subprogram_by_name("main")
        .context("target has no main() with debug info")?;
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
    Ok(StopAt::Line {
        file: chronos_dwarf::line::basename(&file),
        line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_are_described_in_the_words_the_ui_uses() {
        assert_eq!(Stop::Seek.describe(), None);
        assert_eq!(Stop::Step.describe(), None);
        assert_eq!(
            Stop::Breakpoint(3).describe().as_deref(),
            Some("breakpoint 3 hit")
        );
        assert_eq!(
            Stop::EndOfRecording.describe().as_deref(),
            Some("end of recording")
        );
        assert_eq!(
            Stop::StartOfHistory.describe().as_deref(),
            Some("start of history")
        );
    }

    #[test]
    fn where_lines() {
        let live = Place {
            step: 12,
            total: 340,
            at: At::Live {
                pc: VirtAddr(0xaaaa_aaaa_0760),
                source: Some(SourcePos {
                    source_id: Some("src-0".into()),
                    file: "examples/loop_counter.c".into(),
                    line: 7,
                    column: 9,
                }),
            },
        };
        assert_eq!(
            live.to_string(),
            format!(
                "[12/340] {} at examples/loop_counter.c:7",
                VirtAddr(0xaaaa_aaaa_0760)
            )
        );
        let exited = Place {
            step: 340,
            total: 340,
            at: At::Exited { code: 7 },
        };
        assert_eq!(
            exited.to_string(),
            "[340/340] the program has exited with status 7; there is no state to read here"
        );
    }
}

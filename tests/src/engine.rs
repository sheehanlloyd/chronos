//! The seam between the evidence tooling and the recording engine.
//!
//! The observation tests, the replay fuzz lane and the benchmark harness
//! all need the same handful of things from the debugger: record a
//! program, move to a step, run to a breakpoint, look at variables and
//! registers, verify a recording, and deliberately break something to
//! prove the checks can fail. [`Engine`] and [`Session`] name exactly
//! those things and nothing else, so the tooling can be written and
//! tested without the engine, and the engine can be attached later by
//! implementing two traits.
//!
//! On AArch64 Linux [`attached_engine`] returns the real recorder
//! (`real::ChronosEngine`, a thin adapter over `chronos_record::Recorder`).
//! On every other host it returns [`UnwiredEngine`], which refuses with
//! [`EngineError::NotWired`] (a refusal that names the host, never a
//! pass). [`fake::FakeEngine`] is a scripted stand-in used to test the
//! tooling itself.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;

use crate::obs::{FieldMismatch, Mutation, Nzcv, Observation};

/// Why an engine call did not succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// No real engine is attached to this build of the tooling: the
    /// recorder exists only on AArch64 Linux.
    #[error(
        "engine oracle not wired: not run on this architecture ({}-{}); the recording engine \
         exists only on aarch64-linux, so nothing was recorded or replayed",
        std::env::consts::ARCH,
        std::env::consts::OS
    )]
    NotWired,
    /// The engine declined to record the program (for example because it
    /// imports something that cannot be replayed).
    #[error("engine refused to record: {0}")]
    Refused(String),
    /// The engine does not offer the requested operation.
    #[error("engine does not support: {0}")]
    Unsupported(String),
    /// A state read was asked for at the terminal point of a recording
    /// that ran to the program's exit. There is no process there.
    #[error("no live state at step {step}: the program exited there with status {code}")]
    NoLiveState {
        /// The terminal step.
        step: u64,
        /// The recorded exit status.
        code: i32,
    },
    /// The engine would not move to a step because the replayed state
    /// there does not match the recording. The session stays where it was.
    #[error("replay diverged at step {step}: {detail}")]
    Diverged {
        /// The step at which the difference was found.
        step: u64,
        /// What differed, in the engine's words.
        detail: String,
    },
    /// Any other engine failure.
    #[error("engine error: {0}")]
    Failed(String),
}

/// A place a breakpoint can be put.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Location {
    /// A source line, by file base name and 1-based line number.
    Line {
        /// File base name as it appears in the debug info (`obs_state.c`).
        file: String,
        /// 1-based line.
        line: u64,
    },
    /// The address of an ELF symbol.
    Symbol(String),
}

impl Location {
    /// A source-line location.
    pub fn line(file: &str, line: u64) -> Self {
        Location::Line {
            file: file.to_string(),
            line,
        }
    }
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Location::Line { file, line } => write!(f, "{file}:{line}"),
            Location::Symbol(name) => write!(f, "{name}"),
        }
    }
}

/// What to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordRequest {
    /// The program to launch.
    pub binary: PathBuf,
    /// Its arguments.
    pub args: Vec<String>,
    /// Stop recording on first arrival here; `None` records to exit.
    pub until: Option<Location>,
    /// Steps between checkpoints; `None` keeps the engine default.
    pub checkpoint_interval: Option<u64>,
}

impl RecordRequest {
    /// Record `binary` with no arguments and engine defaults.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            until: None,
            checkpoint_interval: None,
        }
    }

    /// Stop recording on first arrival at `at`.
    pub fn until(mut self, at: Location) -> Self {
        self.until = Some(at);
        self
    }
}

/// Where a forward or reverse continue ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// Stopped at a breakpoint; `step` is the execution point.
    Hit {
        /// Step ordinal of the stop.
        step: u64,
    },
    /// Ran into the end (forward) or start (reverse) of the recording
    /// without meeting a breakpoint.
    NoHit,
}

/// The general registers and status flags at one execution point.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registers {
    /// X0 to X30.
    pub x: [u64; 31],
    /// Stack pointer.
    pub sp: u64,
    /// Program counter.
    pub pc: u64,
    /// Processor state; NZCV in bits 31 to 28.
    pub pstate: u64,
}

impl Registers {
    /// Look a register up by lower-case name (`x0`..`x30`, `sp`, `pc`).
    pub fn get(&self, name: &str) -> Option<u64> {
        match name {
            "sp" => Some(self.sp),
            "pc" => Some(self.pc),
            _ => {
                let idx: usize = name.strip_prefix('x')?.parse().ok()?;
                self.x.get(idx).copied()
            }
        }
    }

    /// The condition flags.
    pub fn nzcv(&self) -> Nzcv {
        Nzcv::from_pstate(self.pstate)
    }
}

/// Where a step sits relative to the recording's checkpoints. When
/// several apply the first in this order wins: start, final, checkpoint,
/// before-checkpoint, after-checkpoint, interior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    /// Step 0.
    Start,
    /// A step at which a checkpoint is held (other than step 0).
    Checkpoint,
    /// The step just before a checkpoint step.
    BeforeCheckpoint,
    /// The step just after a checkpoint step.
    AfterCheckpoint,
    /// Any other step.
    Interior,
    /// The last step of the recording.
    Final,
}

impl Boundary {
    /// Every class, in report order.
    pub const ALL: [Boundary; 6] = [
        Boundary::Start,
        Boundary::Checkpoint,
        Boundary::BeforeCheckpoint,
        Boundary::AfterCheckpoint,
        Boundary::Interior,
        Boundary::Final,
    ];

    /// Snake-case name for reports.
    pub fn name(self) -> &'static str {
        match self {
            Boundary::Start => "start",
            Boundary::Checkpoint => "checkpoint",
            Boundary::BeforeCheckpoint => "before_checkpoint",
            Boundary::AfterCheckpoint => "after_checkpoint",
            Boundary::Interior => "interior",
            Boundary::Final => "final",
        }
    }

    /// Classify `step` from the checkpoint steps and the last step of a
    /// recording. This restates the rule independently of the engine so
    /// the engine's own classification can be checked against it.
    pub fn classify(step: u64, total_steps: u64, checkpoint_steps: &[u64]) -> Boundary {
        let is_cp = |s: u64| checkpoint_steps.contains(&s);
        if step == 0 {
            Boundary::Start
        } else if step == total_steps {
            Boundary::Final
        } else if is_cp(step) {
            Boundary::Checkpoint
        } else if is_cp(step + 1) {
            Boundary::BeforeCheckpoint
        } else if is_cp(step - 1) {
            Boundary::AfterCheckpoint
        } else {
            Boundary::Interior
        }
    }

    /// How many steps of a recording fall in each class.
    pub fn census(total_steps: u64, checkpoint_steps: &[u64]) -> BTreeMap<Boundary, u64> {
        let mut out = BTreeMap::new();
        for step in 0..=total_steps {
            *out.entry(Boundary::classify(step, total_steps, checkpoint_steps))
                .or_insert(0) += 1;
        }
        out
    }
}

/// How a verification pass treats a point that does not match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    /// One attempt per point; any mismatch or acquisition error fails.
    /// This is the only mode a required lane may use.
    Strict,
    /// Up to `max_attempts` attempts per point. For diagnosis only: a
    /// point that matches on a later attempt is reported as "matched
    /// after retries", which is not a strict pass.
    Diagnostic {
        /// Attempts per point.
        max_attempts: u32,
    },
}

/// One register field of one replay attempt that differed from the
/// recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepMismatch {
    /// The step.
    pub step: u64,
    /// Its boundary class.
    pub boundary: Boundary,
    /// `x0`..`x30`, `sp`, `pc`, `nzcv` or `digest`.
    pub field: String,
    /// The recorded value.
    pub expected: u64,
    /// The replayed value.
    pub actual: u64,
    /// Which attempt at this step produced it, from 1.
    pub attempt: u32,
}

/// Result of verifying a recording: every step is rebuilt by replay and
/// its registers are compared with what was recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// The mode the pass ran in.
    pub mode: VerifyMode,
    /// Distinct steps checked.
    pub points_checked: u64,
    /// Steps checked per boundary class.
    pub by_boundary: BTreeMap<Boundary, u64>,
    /// Every differing field of every attempt that did not match.
    pub mismatches: Vec<StepMismatch>,
    /// Attempts in which the state could not be acquired at all (replay
    /// did not complete, or the read failed): `(step, error)`. These are
    /// not mismatches and are never treated as zeroes.
    pub acquisition_errors: Vec<(u64, String)>,
    /// Attempts beyond the first, over all steps. Always 0 when strict.
    pub retries: u64,
    /// Steps for which no attempt matched.
    pub failed_points: Vec<u64>,
}

impl Default for VerifyReport {
    fn default() -> Self {
        Self {
            mode: VerifyMode::Strict,
            points_checked: 0,
            by_boundary: BTreeMap::new(),
            mismatches: Vec::new(),
            acquisition_errors: Vec::new(),
            retries: 0,
            failed_points: Vec::new(),
        }
    }
}

impl VerifyReport {
    /// True only when every step matched on its first and only needed
    /// attempt: no mismatch and no acquisition error anywhere. A
    /// diagnostic pass that needed a retry is not clean.
    pub fn is_clean(&self) -> bool {
        self.mismatches.is_empty()
            && self.acquisition_errors.is_empty()
            && self.failed_points.is_empty()
    }

    /// True when this was a strict pass and it is clean. The only
    /// outcome that counts as passing the strict lane.
    pub fn strict_pass(&self) -> bool {
        self.mode == VerifyMode::Strict && self.is_clean()
    }

    /// The earliest step with a mismatch, an acquisition error or no
    /// matching attempt.
    pub fn first_differing_step(&self) -> Option<u64> {
        self.mismatches
            .iter()
            .map(|m| m.step)
            .chain(self.acquisition_errors.iter().map(|(s, _)| *s))
            .chain(self.failed_points.iter().copied())
            .min()
    }

    /// Steps that had a failed attempt (mismatch or acquisition error).
    pub fn troubled_points(&self) -> Vec<u64> {
        let mut steps: Vec<u64> = self
            .mismatches
            .iter()
            .map(|m| m.step)
            .chain(self.acquisition_errors.iter().map(|(s, _)| *s))
            .collect();
        steps.sort_unstable();
        steps.dedup();
        steps
    }

    /// Steps that failed at least one attempt and then matched on a
    /// later one. Only a diagnostic pass can have any.
    pub fn matched_after_retry(&self) -> Vec<u64> {
        self.troubled_points()
            .into_iter()
            .filter(|s| !self.failed_points.contains(s))
            .collect()
    }

    /// Steps with at least one mismatching field.
    pub fn mismatched_points(&self) -> u64 {
        let mut steps: Vec<u64> = self.mismatches.iter().map(|m| m.step).collect();
        steps.sort_unstable();
        steps.dedup();
        steps.len() as u64
    }

    /// The differing fields at the first troubled step, in the form the
    /// observation comparison uses (`reg:x9`, `reg:nzcv`, ...).
    pub fn first_field_mismatches(&self) -> Vec<FieldMismatch> {
        let Some(first) = self.first_differing_step() else {
            return Vec::new();
        };
        let mut out: Vec<FieldMismatch> = self
            .mismatches
            .iter()
            .filter(|m| m.step == first)
            .map(|m| FieldMismatch {
                field: format!("reg:{}", m.field),
                expected: format!("{:#x}", m.expected),
                actual: format!("{:#x}", m.actual),
            })
            .collect();
        out.extend(
            self.acquisition_errors
                .iter()
                .filter(|(s, _)| *s == first)
                .map(|(_, e)| FieldMismatch {
                    field: "acquisition".to_string(),
                    expected: "state at this step".to_string(),
                    actual: format!("<unavailable: {e}>"),
                }),
        );
        out
    }

    /// One line for logs: counts by class, mismatches, acquisition
    /// errors, retries, and what the outcome is called.
    pub fn summary_line(&self) -> String {
        let classes: Vec<String> = Boundary::ALL
            .iter()
            .map(|b| {
                format!(
                    "{}={}",
                    b.name(),
                    self.by_boundary.get(b).copied().unwrap_or(0)
                )
            })
            .collect();
        let outcome = match self.mode {
            VerifyMode::Strict if self.is_clean() => "STRICT PASS".to_string(),
            VerifyMode::Strict => "STRICT FAIL".to_string(),
            VerifyMode::Diagnostic { .. } if self.is_clean() => {
                "diagnostic: every point matched first time (not a strict-lane result)".to_string()
            }
            VerifyMode::Diagnostic { .. } if self.failed_points.is_empty() => format!(
                "diagnostic: {} point(s) matched after {} retries (NOT a strict pass)",
                self.matched_after_retry().len(),
                self.retries
            ),
            VerifyMode::Diagnostic { .. } => format!(
                "diagnostic: {} point(s) never matched, {} retries (NOT a strict pass)",
                self.failed_points.len(),
                self.retries
            ),
        };
        format!(
            "points={} [{}] mismatched_points={} mismatching_fields={} acquisition_errors={} retries={} -> {outcome}",
            self.points_checked,
            classes.join(" "),
            self.mismatched_points(),
            self.mismatches.len(),
            self.acquisition_errors.len(),
            self.retries,
        )
    }
}

/// A deliberate defect, used to show that a check fails when it should.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The reported value of one observed field is changed after the
    /// engine produced it. This is a self-test of the comparison, not an
    /// engine fault: only the scripted fake supports it and the real
    /// engine refuses it as unsupported.
    Misreport(Mutation),
    /// The replayed process is damaged as replay completes `step`, so
    /// its registers no longer match the recording there. Strict
    /// verification must fail at that step. `step` must not be 0 or a
    /// checkpoint step (replay never executes those to arrive at them);
    /// see [`replayed_step_near`].
    CorruptReplay {
        /// The step at which replay goes wrong.
        step: u64,
    },
    /// Like [`Fault::CorruptReplay`] with the register chosen: after
    /// replay completes `step`, `xor` is flipped into general register
    /// `reg` of the replayed process itself. Real damage that carries
    /// forward.
    CorruptRegister {
        /// The replay step (not 0, not a checkpoint step).
        step: u64,
        /// Register index, 0 to 30.
        reg: usize,
        /// Bits to flip.
        xor: u64,
    },
    /// The low bit of the first byte of the variable `expr` is flipped
    /// in the memory of every replayed process that reaches `step`.
    /// Real damage: the engine compares registers only, so it still
    /// moves to `step`, and what `print` shows there is wrong.
    CorruptVariable {
        /// The step at which the stored value goes wrong.
        step: u64,
        /// The variable, as it would be printed (`obs_global`, `node->acc`).
        expr: String,
    },
    /// The state the engine reads at `step` has `xor` flipped into
    /// register `reg`, without touching the process. With
    /// `attempts: Some(n)` only the first `n` reads are wrong (an
    /// intermittent mismatch); with `None` every read is.
    PerturbRead {
        /// The step.
        step: u64,
        /// Register index, 0 to 30.
        reg: usize,
        /// Bits to flip.
        xor: u64,
        /// How many reads to disturb; `None` for all.
        attempts: Option<u32>,
    },
    /// Every state read at `step` fails: the state is unavailable.
    FailRead {
        /// The step.
        step: u64,
    },
}

/// Numbers describing a session, for reports and benchmarks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Recorded steps.
    pub total_steps: u64,
    /// Steps at which a checkpoint is retained.
    pub checkpoint_steps: Vec<u64>,
    /// Process ids of the retained checkpoint processes.
    pub checkpoint_pids: Vec<i32>,
    /// Process id of the live (positioned) target process, if any.
    pub live_pid: Option<i32>,
    /// Recorded timer reads.
    pub timer_reads: u64,
    /// Recorded steps that were system calls.
    pub syscall_steps: u64,
    /// Exit code of the program, when the recording ran to its exit.
    pub exit_code: Option<i32>,
}

/// A recording engine.
pub trait Engine {
    /// Short name for reports.
    fn name(&self) -> &str;
    /// Record a program. The returned session is positioned at the end
    /// of the recording.
    fn record(&self, request: &RecordRequest) -> Result<Box<dyn Session>, EngineError>;
}

/// One recording and a cursor into it.
///
/// Step ordinals run from 0 (the first recorded instruction, at entry
/// to `main`) to [`Session::total_steps`] (the end of the recording).
pub trait Session {
    /// Number of recorded steps.
    fn total_steps(&self) -> u64;
    /// The step the cursor is at.
    fn current_step(&self) -> u64;
    /// Move the cursor to `step`.
    fn seek(&mut self, step: u64) -> Result<(), EngineError>;
    /// Add a breakpoint for [`Session::continue_forward`] and
    /// [`Session::reverse_continue`].
    fn add_breakpoint(&mut self, at: &Location) -> Result<(), EngineError>;
    /// Remove all breakpoints.
    fn clear_breakpoints(&mut self) -> Result<(), EngineError>;
    /// Move forward to the nearest later step whose program counter is
    /// at a breakpoint. The cursor always moves at least one step unless
    /// it is already at the end.
    fn continue_forward(&mut self) -> Result<StopOutcome, EngineError>;
    /// Move backward to the nearest earlier step whose program counter
    /// is at a breakpoint.
    fn reverse_continue(&mut self) -> Result<StopOutcome, EngineError>;
    /// Evaluate and format an expression in the current frame, the way
    /// the `print` command does.
    fn print(&mut self, expr: &str) -> Result<String, EngineError>;
    /// The registers at the cursor.
    fn registers(&mut self) -> Result<Registers, EngineError>;
    /// Rebuild every step of the recording by replay (stride 1, start,
    /// end and checkpoint boundaries included) and compare it with what
    /// was recorded. The cursor does not move.
    fn verify(&mut self, mode: VerifyMode) -> Result<VerifyReport, EngineError>;
    /// [`Session::verify`] with one attempt per step.
    fn verify_strict(&mut self) -> Result<VerifyReport, EngineError> {
        self.verify(VerifyMode::Strict)
    }
    /// Arm a deliberate defect.
    fn inject_fault(&mut self, fault: &Fault) -> Result<(), EngineError>;
    /// Disarm every defect armed so far. A process already positioned
    /// keeps whatever damage it has until the cursor moves.
    fn clear_faults(&mut self) -> Result<(), EngineError>;
    /// Numbers describing the session.
    fn stats(&self) -> SessionStats;
    /// End the session and release every process it holds.
    fn close(self: Box<Self>) -> Result<(), EngineError>;
}

/// The engine used when none is attached. Every recording attempt is
/// refused with [`EngineError::NotWired`].
#[derive(Debug, Default, Clone, Copy)]
pub struct UnwiredEngine;

impl Engine for UnwiredEngine {
    fn name(&self) -> &str {
        "unwired"
    }

    fn record(&self, _request: &RecordRequest) -> Result<Box<dyn Session>, EngineError> {
        Err(EngineError::NotWired)
    }
}

/// The engine attached to this build of the tooling.
///
/// This is the single place where the real engine is plugged in: the
/// observation tests, the fuzz replay lane and the benchmark harness all
/// ask here. On AArch64 Linux it is the Chronos recorder; anywhere else
/// it is [`UnwiredEngine`], because the recorder cannot run there.
pub fn attached_engine() -> Box<dyn Engine> {
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        Box::new(real::ChronosEngine)
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "linux")))]
    {
        Box::new(UnwiredEngine)
    }
}

/// The first step at or after `wanted` (and at least 1) that replay
/// actually executes to arrive at: not step 0 and not a checkpoint step.
/// `None` when the recording has no such step.
pub fn replayed_step_near(stats: &SessionStats, wanted: u64) -> Option<u64> {
    (wanted.max(1)..=stats.total_steps).find(|s| !stats.checkpoint_steps.contains(s))
}

/// The parts of the engine's description of a register divergence,
/// "`<field>` is `<actual>`, the recording has `<expected>`", as
/// `(field, expected, actual)`.
pub fn parse_divergence(detail: &str) -> Option<(String, u64, u64)> {
    let (field, rest) = detail.split_once(" is ")?;
    let (actual, expected) = rest.split_once(", the recording has ")?;
    let hex = |t: &str| u64::from_str_radix(t.trim().strip_prefix("0x")?, 16).ok();
    Some((field.trim().to_string(), hex(expected)?, hex(actual)?))
}

/// The address in the text `print` shows for a pointer (`&expr`): the
/// last `0x...` number in it.
pub fn parse_address(text: &str) -> Option<u64> {
    let at = text.rfind("0x")?;
    let digits: String = text[at + 2..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    u64::from_str_radix(&digits, 16).ok()
}

/// Move the cursor to the `hit`-th arrival (counting from 1) at `at`,
/// scanning forward from the start of the recording.
///
/// Returns the step of that arrival, or `None` when the recording has
/// fewer arrivals. Breakpoints are cleared before and after. An arrival
/// at step 0 itself is not counted, because a forward continue always
/// leaves the step it starts from.
pub fn goto_hit(
    session: &mut dyn Session,
    at: &Location,
    hit: u32,
) -> Result<Option<u64>, EngineError> {
    session.clear_breakpoints()?;
    session.seek(0)?;
    session.add_breakpoint(at)?;
    let mut found = None;
    for _ in 0..hit.max(1) {
        match session.continue_forward()? {
            StopOutcome::Hit { step } => found = Some(step),
            StopOutcome::NoHit => {
                found = None;
                break;
            }
        }
    }
    session.clear_breakpoints()?;
    Ok(found)
}

/// Read from the session every field that `shape` names: print each
/// variable, and read the registers when any register or the flags are
/// wanted. The values in `shape` are ignored; only its keys matter.
///
/// A variable the engine cannot print is left out of the result, which
/// [`crate::obs::compare`] then reports as missing.
pub fn observe(session: &mut dyn Session, shape: &Observation) -> Result<Observation, EngineError> {
    let mut out = Observation::default();
    for expr in shape.vars.keys() {
        match session.print(expr) {
            Ok(text) => {
                out.vars.insert(expr.clone(), text.trim().to_string());
            }
            Err(EngineError::NotWired) => return Err(EngineError::NotWired),
            Err(_) => {}
        }
    }
    if !shape.regs.is_empty() || shape.nzcv.is_some() {
        let regs = session.registers()?;
        for name in shape.regs.keys() {
            if let Some(v) = regs.get(name) {
                out.regs.insert(name.clone(), v);
            }
        }
        if shape.nzcv.is_some() {
            out.nzcv = Some(regs.nzcv());
        }
    }
    Ok(out)
}

#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
pub mod real {
    //! The Chronos recorder behind the seam.
    //!
    //! A thin adapter: every call goes straight to
    //! `chronos_record::Recorder` and every result is passed on as the
    //! engine gave it. Nothing is retried, defaulted or smoothed over
    //! here. All calls on a session must come from the thread that
    //! recorded it (the kernel ties traced processes to that thread).

    use chronos_record::{
        BoundaryClass, BreakpointId, ContinueOutcome, FaultPlan, RecordError, RecordOptions,
        Recorder, RecordingEnd, VerifyOptions,
    };

    use super::*;

    /// The real engine.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct ChronosEngine;

    fn convert(e: RecordError) -> EngineError {
        match e {
            RecordError::Refused(why) => EngineError::Refused(why),
            RecordError::NoLiveState { step, code } => EngineError::NoLiveState { step, code },
            RecordError::Divergence { step, detail } => EngineError::Diverged { step, detail },
            other => EngineError::Failed(other.to_string()),
        }
    }

    fn boundary(class: BoundaryClass) -> Boundary {
        match class {
            BoundaryClass::Start => Boundary::Start,
            BoundaryClass::Checkpoint => Boundary::Checkpoint,
            BoundaryClass::BeforeCheckpoint => Boundary::BeforeCheckpoint,
            BoundaryClass::AfterCheckpoint => Boundary::AfterCheckpoint,
            BoundaryClass::Interior => Boundary::Interior,
            BoundaryClass::Final => Boundary::Final,
        }
    }

    impl Engine for ChronosEngine {
        fn name(&self) -> &str {
            "chronos-record"
        }

        fn record(&self, request: &RecordRequest) -> Result<Box<dyn Session>, EngineError> {
            let program = request.binary.to_str().ok_or_else(|| {
                EngineError::Failed(format!("non-UTF-8 path {:?}", request.binary))
            })?;
            let mut options = RecordOptions::default();
            if let Some(interval) = request.checkpoint_interval {
                options.checkpoint_interval = interval;
            }
            let rec = match &request.until {
                None => Recorder::record_with(program, &request.args, options),
                Some(Location::Line { file, line }) => {
                    Recorder::record_until_with(program, &request.args, file, *line, options)
                }
                Some(Location::Symbol(name)) => {
                    return Err(EngineError::Unsupported(format!(
                        "recording until a symbol ({name}); the engine stops at source lines only"
                    )))
                }
            }
            .map_err(convert)?;
            Ok(Box::new(RealSession {
                rec,
                breakpoints: Vec::new(),
            }))
        }
    }

    struct RealSession {
        rec: Recorder,
        breakpoints: Vec<BreakpointId>,
    }

    impl Session for RealSession {
        fn total_steps(&self) -> u64 {
            self.rec.total_steps()
        }

        fn current_step(&self) -> u64 {
            self.rec.current_step()
        }

        fn seek(&mut self, step: u64) -> Result<(), EngineError> {
            self.rec.seek(step).map_err(convert)
        }

        fn add_breakpoint(&mut self, at: &Location) -> Result<(), EngineError> {
            let id = match at {
                Location::Line { file, line } => self.rec.add_breakpoint(file, *line),
                Location::Symbol(name) => self.rec.add_breakpoint_symbol(name),
            }
            .map_err(convert)?;
            if !self.breakpoints.contains(&id) {
                self.breakpoints.push(id);
            }
            Ok(())
        }

        fn clear_breakpoints(&mut self) -> Result<(), EngineError> {
            for id in std::mem::take(&mut self.breakpoints) {
                self.rec.remove_breakpoint(id).map_err(convert)?;
            }
            Ok(())
        }

        fn continue_forward(&mut self) -> Result<StopOutcome, EngineError> {
            match self.rec.forward_continue().map_err(convert)? {
                ContinueOutcome::Breakpoint { step, .. } => Ok(StopOutcome::Hit { step }),
                ContinueOutcome::EndOfRecording | ContinueOutcome::StartOfHistory => {
                    Ok(StopOutcome::NoHit)
                }
            }
        }

        fn reverse_continue(&mut self) -> Result<StopOutcome, EngineError> {
            match self.rec.reverse_continue().map_err(convert)? {
                ContinueOutcome::Breakpoint { step, .. } => Ok(StopOutcome::Hit { step }),
                ContinueOutcome::EndOfRecording | ContinueOutcome::StartOfHistory => {
                    Ok(StopOutcome::NoHit)
                }
            }
        }

        fn print(&mut self, expr: &str) -> Result<String, EngineError> {
            self.rec.print(expr).map_err(convert)
        }

        fn registers(&mut self) -> Result<Registers, EngineError> {
            let regs = self.rec.registers().map_err(convert)?;
            Ok(Registers {
                x: regs.regs,
                sp: regs.sp,
                pc: regs.pc,
                pstate: regs.pstate,
            })
        }

        fn verify(&mut self, mode: VerifyMode) -> Result<VerifyReport, EngineError> {
            let engine_mode = match mode {
                VerifyMode::Strict => chronos_record::VerifyMode::Strict,
                VerifyMode::Diagnostic { max_attempts } => {
                    chronos_record::VerifyMode::Diagnostic { max_attempts }
                }
            };
            let report = self
                .rec
                .verify(VerifyOptions {
                    stride: 1,
                    mode: engine_mode,
                    include_boundaries: true,
                })
                .map_err(convert)?;
            Ok(VerifyReport {
                mode,
                points_checked: report.points_checked,
                by_boundary: report
                    .by_boundary
                    .iter()
                    .map(|(class, n)| (boundary(*class), *n))
                    .collect(),
                mismatches: report
                    .mismatches
                    .iter()
                    .map(|m| StepMismatch {
                        step: m.step,
                        boundary: boundary(m.boundary),
                        field: m.field.clone(),
                        expected: m.expected,
                        actual: m.actual,
                        attempt: m.attempt,
                    })
                    .collect(),
                acquisition_errors: report.acquisition_errors,
                retries: report.retries,
                failed_points: report.failed_points,
            })
        }

        fn inject_fault(&mut self, fault: &Fault) -> Result<(), EngineError> {
            let replayed = |rec: &Recorder, step: u64| -> Result<(), EngineError> {
                if step == 0 || rec.checkpoint_steps().contains(&step) {
                    return Err(EngineError::Unsupported(format!(
                        "damaging replay at step {step}: replay starts there from a checkpoint \
                         and never executes that step to arrive at it"
                    )));
                }
                Ok(())
            };
            match fault {
                Fault::Misreport(m) => {
                    return Err(EngineError::Unsupported(format!(
                        "misreporting {} is a self-test of the comparison, not an engine fault",
                        m.field()
                    )))
                }
                Fault::CorruptReplay { step } => {
                    replayed(&self.rec, *step)?;
                    self.rec.inject_fault(FaultPlan::CorruptReplayAt {
                        step: *step,
                        reg: 0,
                        xor: 1,
                    });
                }
                Fault::CorruptRegister { step, reg, xor } => {
                    replayed(&self.rec, *step)?;
                    self.rec.inject_fault(FaultPlan::CorruptReplayAt {
                        step: *step,
                        reg: *reg,
                        xor: *xor,
                    });
                }
                Fault::CorruptVariable { step, expr } => {
                    // Find where the variable lives by asking the engine
                    // at that step, then damage that byte in every replay
                    // that reaches the step.
                    let back = self.rec.current_step();
                    self.rec.seek(*step).map_err(convert)?;
                    let text = self.rec.print(&format!("&{expr}")).map_err(convert)?;
                    let addr = parse_address(&text).ok_or_else(|| {
                        EngineError::Failed(format!("no address in `&{expr}` = {text:?}"))
                    })?;
                    self.rec.inject_fault(FaultPlan::CorruptMemoryAt {
                        step: *step,
                        addr,
                        xor: 1,
                    });
                    // The process now positioned at `step` was built before
                    // the fault existed; rebuild whatever the cursor is on.
                    let away = if *step == 0 { 1 } else { 0 };
                    self.rec.seek(away).map_err(convert)?;
                    self.rec.seek(back).map_err(convert)?;
                }
                Fault::PerturbRead {
                    step,
                    reg,
                    xor,
                    attempts,
                } => self.rec.inject_fault(FaultPlan::PerturbRegister {
                    step: *step,
                    reg: *reg,
                    xor: *xor,
                    attempts: *attempts,
                }),
                Fault::FailRead { step } => {
                    self.rec.inject_fault(FaultPlan::FailReadAt { step: *step });
                }
            }
            Ok(())
        }

        fn clear_faults(&mut self) -> Result<(), EngineError> {
            self.rec.clear_faults();
            Ok(())
        }

        fn stats(&self) -> SessionStats {
            let stats = self.rec.stats();
            let processes = self.rec.processes();
            SessionStats {
                total_steps: stats.total_steps,
                checkpoint_steps: self.rec.checkpoint_steps(),
                checkpoint_pids: processes
                    .checkpoints
                    .iter()
                    .map(|(_, p)| p.as_raw())
                    .collect(),
                live_pid: processes.live.map(|p| p.as_raw()),
                timer_reads: stats.timer_reads as u64,
                syscall_steps: stats.syscall_steps as u64,
                exit_code: match self.rec.recording_end() {
                    RecordingEnd::Exited { code } => Some(code),
                    RecordingEnd::StopLocation => None,
                },
            }
        }

        fn close(self: Box<Self>) -> Result<(), EngineError> {
            // Dropping the recorder kills and reaps the live process and
            // every checkpoint. Callers check for leftovers themselves.
            drop(self);
            Ok(())
        }
    }
}

pub mod fake {
    //! A scripted engine for testing the tooling without a debugger.
    //!
    //! A [`Timeline`] lists, step by step, where the program counter is
    //! and what is visible there. [`FakeEngine`] "records" by handing out
    //! a session over a copy of that timeline. Faults behave the way the
    //! real engine's are meant to: a misreport changes what observations
    //! return, a corrupt replay makes strict verification fail.

    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    use super::*;

    /// What is true at one step of a scripted recording.
    #[derive(Debug, Clone, Default)]
    pub struct FakeStep {
        /// Breakpoint locations the program counter is at.
        pub at: Vec<Location>,
        /// Printable expressions and their text.
        pub vars: BTreeMap<String, String>,
        /// Registers.
        pub regs: Registers,
    }

    /// A scripted recording: index = step ordinal, the last entry is the
    /// end of the recording.
    #[derive(Debug, Clone, Default)]
    pub struct Timeline {
        /// The steps, starting with step 0.
        pub steps: Vec<FakeStep>,
        /// Exit code reported for the recording, if it "ran to exit".
        pub exit_code: Option<i32>,
    }

    impl Timeline {
        /// A timeline of `total_steps + 1` empty steps.
        pub fn with_steps(total_steps: u64) -> Self {
            Self {
                steps: vec![FakeStep::default(); total_steps as usize + 1],
                exit_code: None,
            }
        }

        /// Mark `step` as an arrival at `at` with the given variables.
        /// Variables stay visible until a later call replaces them.
        pub fn arrive(&mut self, step: u64, at: Location, vars: &[(&str, &str)]) {
            let from = step as usize;
            self.steps[from].at.push(at);
            for s in &mut self.steps[from..] {
                for (k, v) in vars {
                    s.vars.insert((*k).to_string(), (*v).to_string());
                }
            }
        }
    }

    /// Counters shared between a fake engine and its sessions, so tests
    /// can see what the tooling did.
    #[derive(Debug, Default)]
    pub struct FakeCounters {
        /// Recordings started.
        pub records: Cell<u64>,
        /// Sessions closed.
        pub closes: Cell<u64>,
        /// Seeks performed.
        pub seeks: Cell<u64>,
    }

    /// An engine that replays a fixed script.
    #[derive(Debug, Clone, Default)]
    pub struct FakeEngine {
        /// The script every recording gets.
        pub timeline: Timeline,
        /// When set, `record` is refused with this message.
        pub refuse: Option<String>,
        /// A defect present from the start, as if the engine were buggy.
        pub built_in_fault: Option<Fault>,
        /// Shared counters.
        pub counters: Rc<FakeCounters>,
    }

    impl FakeEngine {
        /// An engine over `timeline`.
        pub fn new(timeline: Timeline) -> Self {
            Self {
                timeline,
                ..Self::default()
            }
        }
    }

    impl Engine for FakeEngine {
        fn name(&self) -> &str {
            "fake"
        }

        fn record(&self, _request: &RecordRequest) -> Result<Box<dyn Session>, EngineError> {
            if let Some(why) = &self.refuse {
                return Err(EngineError::Refused(why.clone()));
            }
            if self.timeline.steps.is_empty() {
                return Err(EngineError::Failed("empty fake timeline".into()));
            }
            self.counters.records.set(self.counters.records.get() + 1);
            let mut session = FakeSession {
                timeline: self.timeline.clone(),
                cursor: self.timeline.steps.len() as u64 - 1,
                breakpoints: Vec::new(),
                misreports: Vec::new(),
                corrupt_at: None,
                counters: Rc::clone(&self.counters),
            };
            if let Some(fault) = &self.built_in_fault {
                session.inject_fault(fault)?;
            }
            Ok(Box::new(session))
        }
    }

    struct FakeSession {
        timeline: Timeline,
        cursor: u64,
        breakpoints: Vec<Location>,
        misreports: Vec<Mutation>,
        corrupt_at: Option<u64>,
        counters: Rc<FakeCounters>,
    }

    impl FakeSession {
        fn here(&self) -> &FakeStep {
            &self.timeline.steps[self.cursor as usize]
        }

        fn is_hit(&self, step: u64) -> bool {
            self.timeline.steps[step as usize]
                .at
                .iter()
                .any(|l| self.breakpoints.contains(l))
        }

        /// The current step as an observation, with misreports applied.
        fn view(&self) -> Observation {
            let step = self.here();
            let mut obs = Observation {
                vars: step.vars.clone(),
                regs: (0..31).map(|i| (format!("x{i}"), step.regs.x[i])).collect(),
                nzcv: Some(step.regs.nzcv()),
            };
            for m in &self.misreports {
                m.apply(&mut obs);
            }
            obs
        }
    }

    impl Session for FakeSession {
        fn total_steps(&self) -> u64 {
            self.timeline.steps.len() as u64 - 1
        }

        fn current_step(&self) -> u64 {
            self.cursor
        }

        fn seek(&mut self, step: u64) -> Result<(), EngineError> {
            self.counters.seeks.set(self.counters.seeks.get() + 1);
            self.cursor = step.min(self.total_steps());
            Ok(())
        }

        fn add_breakpoint(&mut self, at: &Location) -> Result<(), EngineError> {
            self.breakpoints.push(at.clone());
            Ok(())
        }

        fn clear_breakpoints(&mut self) -> Result<(), EngineError> {
            self.breakpoints.clear();
            Ok(())
        }

        fn continue_forward(&mut self) -> Result<StopOutcome, EngineError> {
            let end = self.total_steps();
            for step in self.cursor + 1..=end {
                if self.is_hit(step) {
                    self.cursor = step;
                    return Ok(StopOutcome::Hit { step });
                }
            }
            self.cursor = end;
            Ok(StopOutcome::NoHit)
        }

        fn reverse_continue(&mut self) -> Result<StopOutcome, EngineError> {
            for step in (0..self.cursor).rev() {
                if self.is_hit(step) {
                    self.cursor = step;
                    return Ok(StopOutcome::Hit { step });
                }
            }
            self.cursor = 0;
            Ok(StopOutcome::NoHit)
        }

        fn print(&mut self, expr: &str) -> Result<String, EngineError> {
            self.view()
                .vars
                .get(expr)
                .cloned()
                .ok_or_else(|| EngineError::Failed(format!("no variable named '{expr}' in scope")))
        }

        fn registers(&mut self) -> Result<Registers, EngineError> {
            let view = self.view();
            let mut regs = self.here().regs.clone();
            for (i, x) in regs.x.iter_mut().enumerate() {
                *x = view.regs[&format!("x{i}")];
            }
            if let Some(f) = view.nzcv {
                regs.pstate = (regs.pstate & !(0xf << 28))
                    | (u64::from(f.n) << 31)
                    | (u64::from(f.z) << 30)
                    | (u64::from(f.c) << 29)
                    | (u64::from(f.v) << 28);
            }
            Ok(regs)
        }

        fn verify(&mut self, mode: VerifyMode) -> Result<VerifyReport, EngineError> {
            let total = self.total_steps();
            let checkpoints = self.stats().checkpoint_steps;
            let mut report = VerifyReport {
                mode,
                points_checked: total + 1,
                by_boundary: Boundary::census(total, &checkpoints),
                ..VerifyReport::default()
            };
            if let Some(step) = self.corrupt_at.filter(|s| *s <= total) {
                report.mismatches.push(StepMismatch {
                    step,
                    boundary: Boundary::classify(step, total, &checkpoints),
                    field: "x0".to_string(),
                    expected: 0,
                    actual: 1,
                    attempt: 1,
                });
                report.failed_points.push(step);
            }
            Ok(report)
        }

        fn inject_fault(&mut self, fault: &Fault) -> Result<(), EngineError> {
            match fault {
                Fault::Misreport(m) => self.misreports.push(m.clone()),
                Fault::CorruptReplay { step } | Fault::CorruptRegister { step, .. } => {
                    self.corrupt_at = Some(*step);
                }
                // The script has one value per variable name, so a wrong
                // stored value is modelled as a wrong printed one.
                Fault::CorruptVariable { expr, .. } => {
                    self.misreports.push(Mutation::Var(expr.clone()));
                }
                Fault::PerturbRead { .. } | Fault::FailRead { .. } => {
                    return Err(EngineError::Unsupported(
                        "the scripted engine has no state reads to disturb".into(),
                    ))
                }
            }
            Ok(())
        }

        fn clear_faults(&mut self) -> Result<(), EngineError> {
            self.misreports.clear();
            self.corrupt_at = None;
            Ok(())
        }

        fn stats(&self) -> SessionStats {
            SessionStats {
                total_steps: self.total_steps(),
                checkpoint_steps: (0..=self.total_steps()).step_by(64).collect(),
                checkpoint_pids: Vec::new(),
                live_pid: None,
                timer_reads: 0,
                syscall_steps: 0,
                exit_code: self.timeline.exit_code,
            }
        }

        fn close(self: Box<Self>) -> Result<(), EngineError> {
            self.counters.closes.set(self.counters.closes.get() + 1);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeEngine, Timeline};
    use super::*;
    use crate::obs::compare;

    fn timeline() -> Timeline {
        let mut t = Timeline::with_steps(200);
        let line = Location::line("t.c", 10);
        t.arrive(20, line.clone(), &[("v", "1")]);
        t.arrive(90, line.clone(), &[("v", "2")]);
        t.arrive(150, Location::Symbol("probe".into()), &[("v", "3")]);
        t.steps[150].regs.x[9] = 5;
        t.steps[150].regs.pstate = 0x6000_0000;
        t
    }

    fn session() -> Box<dyn Session> {
        FakeEngine::new(timeline())
            .record(&RecordRequest::new("/bin/true"))
            .unwrap()
    }

    #[test]
    fn unwired_engine_refuses_and_says_so() {
        let err = UnwiredEngine
            .record(&RecordRequest::new("/bin/true"))
            .err()
            .unwrap();
        assert_eq!(err, EngineError::NotWired);
        assert!(err.to_string().contains("not wired"));
        assert!(err.to_string().contains("not run on this architecture"));
    }

    #[test]
    fn goto_hit_counts_arrivals_from_the_start() {
        let mut s = session();
        assert_eq!(s.current_step(), 200);
        let line = Location::line("t.c", 10);
        assert_eq!(goto_hit(s.as_mut(), &line, 1).unwrap(), Some(20));
        assert_eq!(goto_hit(s.as_mut(), &line, 2).unwrap(), Some(90));
        assert_eq!(s.current_step(), 90);
        assert_eq!(goto_hit(s.as_mut(), &line, 3).unwrap(), None);
        let nowhere = Location::line("t.c", 99);
        assert_eq!(goto_hit(s.as_mut(), &nowhere, 1).unwrap(), None);
    }

    #[test]
    fn reverse_continue_finds_the_nearest_earlier_hit() {
        let mut s = session();
        s.add_breakpoint(&Location::line("t.c", 10)).unwrap();
        assert_eq!(s.reverse_continue().unwrap(), StopOutcome::Hit { step: 90 });
        assert_eq!(s.reverse_continue().unwrap(), StopOutcome::Hit { step: 20 });
        assert_eq!(s.reverse_continue().unwrap(), StopOutcome::NoHit);
        assert_eq!(s.current_step(), 0);
    }

    #[test]
    fn observe_reads_exactly_the_requested_fields() {
        let mut s = session();
        goto_hit(s.as_mut(), &Location::Symbol("probe".into()), 1).unwrap();
        let mut shape = Observation::default();
        shape.vars.insert("v".into(), "3".into());
        shape.regs.insert("x9".into(), 5);
        shape.nzcv = Some(Nzcv {
            n: false,
            z: true,
            c: true,
            v: false,
        });
        let got = observe(s.as_mut(), &shape).unwrap();
        assert!(compare(&shape, &got).is_empty(), "{got:?}");
        assert_eq!(got.regs.len(), 1);
    }

    #[test]
    fn unprintable_variable_shows_up_as_missing() {
        let mut s = session();
        let mut shape = Observation::default();
        shape.vars.insert("nope".into(), "1".into());
        let got = observe(s.as_mut(), &shape).unwrap();
        let diff = compare(&shape, &got);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].actual, "<missing>");
    }

    #[test]
    fn misreport_fault_changes_what_is_observed() {
        let mut s = session();
        goto_hit(s.as_mut(), &Location::Symbol("probe".into()), 1).unwrap();
        let mut shape = Observation::default();
        shape.vars.insert("v".into(), "3".into());
        shape.regs.insert("x9".into(), 5);
        shape.nzcv = Some(Nzcv::from_pstate(0x6000_0000));
        for m in Mutation::all_for(&shape) {
            let mut s = session();
            goto_hit(s.as_mut(), &Location::Symbol("probe".into()), 1).unwrap();
            s.inject_fault(&Fault::Misreport(m.clone())).unwrap();
            let got = observe(s.as_mut(), &shape).unwrap();
            let diff = compare(&shape, &got);
            assert_eq!(diff.len(), 1, "{m:?}: {diff:?}");
            assert_eq!(diff[0].field, m.field());
        }
        // Without a fault the same observation is clean.
        let got = observe(s.as_mut(), &shape).unwrap();
        assert!(compare(&shape, &got).is_empty());
    }

    #[test]
    fn corrupt_replay_fault_fails_strict_verification_at_that_step() {
        let mut s = session();
        assert!(s.verify_strict().unwrap().is_clean());
        s.inject_fault(&Fault::CorruptReplay { step: 77 }).unwrap();
        let report = s.verify_strict().unwrap();
        assert!(!report.is_clean());
        assert!(!report.strict_pass());
        assert_eq!(report.first_differing_step(), Some(77));
        assert!(!report.mismatches.is_empty());
    }

    #[test]
    fn a_retried_match_is_never_a_strict_pass() {
        let troubled = StepMismatch {
            step: 5,
            boundary: Boundary::Interior,
            field: "x1".into(),
            expected: 1,
            actual: 2,
            attempt: 1,
        };
        // Diagnostic: the point matched on its second attempt.
        let diagnostic = VerifyReport {
            mode: VerifyMode::Diagnostic { max_attempts: 3 },
            points_checked: 10,
            mismatches: vec![troubled.clone()],
            retries: 1,
            ..VerifyReport::default()
        };
        assert!(!diagnostic.is_clean());
        assert!(!diagnostic.strict_pass());
        assert_eq!(diagnostic.matched_after_retry(), [5]);
        let line = diagnostic.summary_line();
        assert!(line.contains("matched after 1 retries"), "{line}");
        assert!(line.contains("NOT a strict pass"), "{line}");
        // Even a diagnostic pass with nothing wrong is not a strict pass.
        let quiet = VerifyReport {
            mode: VerifyMode::Diagnostic { max_attempts: 3 },
            ..VerifyReport::default()
        };
        assert!(quiet.is_clean() && !quiet.strict_pass());
        // An unavailable state is its own category.
        let unavailable = VerifyReport {
            acquisition_errors: vec![(7, "read failed".into())],
            failed_points: vec![7],
            ..VerifyReport::default()
        };
        assert!(!unavailable.strict_pass());
        assert_eq!(unavailable.mismatched_points(), 0);
        assert_eq!(unavailable.first_differing_step(), Some(7));
        assert_eq!(unavailable.first_field_mismatches()[0].field, "acquisition");
        assert!(unavailable.summary_line().contains("STRICT FAIL"));
    }

    #[test]
    fn boundary_classes_follow_the_precedence_rule() {
        let cps = [0, 64, 128];
        let class = |s| Boundary::classify(s, 130, &cps);
        assert_eq!(class(0), Boundary::Start);
        assert_eq!(class(1), Boundary::AfterCheckpoint);
        assert_eq!(class(2), Boundary::Interior);
        assert_eq!(class(63), Boundary::BeforeCheckpoint);
        assert_eq!(class(64), Boundary::Checkpoint);
        assert_eq!(class(65), Boundary::AfterCheckpoint);
        assert_eq!(class(127), Boundary::BeforeCheckpoint);
        assert_eq!(class(129), Boundary::AfterCheckpoint);
        assert_eq!(class(130), Boundary::Final);
        let census = Boundary::census(130, &cps);
        assert_eq!(census.values().sum::<u64>(), 131);
        assert_eq!(census[&Boundary::Checkpoint], 2);
        assert_eq!(census[&Boundary::BeforeCheckpoint], 2);
        assert_eq!(census[&Boundary::AfterCheckpoint], 3);
        // With interval 1 every inner step is a checkpoint.
        let all: Vec<u64> = (0..=5).collect();
        assert_eq!(Boundary::census(5, &all)[&Boundary::Checkpoint], 4);
    }

    #[test]
    fn addresses_are_read_from_pointer_text() {
        assert_eq!(parse_address("0xaaaaaaab1010"), Some(0xaaaa_aaab_1010));
        assert_eq!(
            parse_address("(unsigned long *) 0xfffffffff0c8"),
            Some(0xffff_ffff_f0c8)
        );
        assert_eq!(parse_address("42"), None);
    }

    #[test]
    fn divergence_text_is_taken_apart() {
        assert_eq!(
            parse_divergence("x9 is 0x4, the recording has 0x5"),
            Some(("x9".to_string(), 5, 4))
        );
        assert_eq!(
            parse_divergence("nzcv is 0x80000000, the recording has 0x60000000"),
            Some(("nzcv".to_string(), 0x6000_0000, 0x8000_0000))
        );
        assert_eq!(parse_divergence("the replay process exited"), None);
    }

    #[test]
    fn replayed_step_skips_start_and_checkpoints() {
        let stats = SessionStats {
            total_steps: 200,
            checkpoint_steps: vec![0, 64, 128, 192],
            ..SessionStats::default()
        };
        assert_eq!(replayed_step_near(&stats, 0), Some(1));
        assert_eq!(replayed_step_near(&stats, 64), Some(65));
        assert_eq!(replayed_step_near(&stats, 100), Some(100));
        assert_eq!(replayed_step_near(&stats, 201), None);
    }

    #[test]
    fn register_lookup_by_name() {
        let mut r = Registers::default();
        r.x[30] = 7;
        r.sp = 8;
        r.pc = 9;
        assert_eq!(r.get("x30"), Some(7));
        assert_eq!(r.get("sp"), Some(8));
        assert_eq!(r.get("pc"), Some(9));
        assert_eq!(r.get("x31"), None);
        assert_eq!(r.get("w0"), None);
    }
}

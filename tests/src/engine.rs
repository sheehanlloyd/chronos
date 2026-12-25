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
//! Until that happens the only implementations are [`UnwiredEngine`],
//! which refuses with [`EngineError::NotWired`] (a refusal, never a
//! pass), and [`fake::FakeEngine`], a scripted stand-in used to test the
//! tooling itself.

use std::path::PathBuf;

use crate::obs::{FieldMismatch, Mutation, Nzcv, Observation};

/// Why an engine call did not succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// No real engine is attached to this build of the tooling.
    #[error("engine oracle not wired: this build has no recording engine attached, so nothing was recorded or replayed")]
    NotWired,
    /// The engine declined to record the program (for example because it
    /// imports something that cannot be replayed).
    #[error("engine refused to record: {0}")]
    Refused(String),
    /// The engine does not offer the requested operation.
    #[error("engine does not support: {0}")]
    Unsupported(String),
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

/// Result of a strict verification of a recording: replay every step
/// and compare it with what was recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// How many steps were compared.
    pub steps_checked: u64,
    /// The first step whose replayed state differs, if any.
    pub first_differing_step: Option<u64>,
    /// The differing fields at that step.
    pub mismatches: Vec<FieldMismatch>,
}

impl VerifyReport {
    /// True when no step differed.
    pub fn is_clean(&self) -> bool {
        self.first_differing_step.is_none() && self.mismatches.is_empty()
    }
}

/// A deliberate defect, used to show that a check fails when it should.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// From now on the engine misreports one observed field (a printed
    /// variable, a register or a flag). Observation checks must fail.
    Misreport(Mutation),
    /// The replayed state is disturbed at `step` so that it no longer
    /// matches the recording. Strict verification must fail at that step.
    CorruptReplay {
        /// The step at which replay goes wrong.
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
    /// Replay the whole recording and compare every step.
    fn verify_strict(&mut self) -> Result<VerifyReport, EngineError>;
    /// Arm a deliberate defect.
    fn inject_fault(&mut self, fault: &Fault) -> Result<(), EngineError>;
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
/// This is the single place where a real engine gets plugged in: the
/// fuzz replay lane and the benchmark harness both ask here. Nothing is
/// attached yet, so the answer is [`UnwiredEngine`].
pub fn attached_engine() -> Box<dyn Engine> {
    Box::new(UnwiredEngine)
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

        fn verify_strict(&mut self) -> Result<VerifyReport, EngineError> {
            let total = self.total_steps();
            Ok(match self.corrupt_at {
                Some(step) if step <= total => VerifyReport {
                    steps_checked: step,
                    first_differing_step: Some(step),
                    mismatches: vec![FieldMismatch {
                        field: "reg:x0".to_string(),
                        expected: "0x0".to_string(),
                        actual: "0x1".to_string(),
                    }],
                },
                _ => VerifyReport {
                    steps_checked: total,
                    first_differing_step: None,
                    mismatches: Vec::new(),
                },
            })
        }

        fn inject_fault(&mut self, fault: &Fault) -> Result<(), EngineError> {
            match fault {
                Fault::Misreport(m) => self.misreports.push(m.clone()),
                Fault::CorruptReplay { step } => self.corrupt_at = Some(*step),
            }
            Ok(())
        }

        fn stats(&self) -> SessionStats {
            SessionStats {
                total_steps: self.total_steps(),
                checkpoint_steps: (0..=self.total_steps()).step_by(64).collect(),
                checkpoint_pids: Vec::new(),
                live_pid: None,
                timer_reads: 0,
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
        assert_eq!(report.first_differing_step, Some(77));
        assert!(!report.mismatches.is_empty());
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

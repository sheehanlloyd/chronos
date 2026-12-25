//! The recording and reverse-execution engine.
//!
//! Recording single-steps the target from `main` to a stop location or to exit,
//! counting instructions (the execution-point clock), taking checkpoints (cloned
//! snapshots) at intervals, and keeping for every step the registers the first
//! run had there. Every later position is reached by cloning the nearest
//! checkpoint and single-stepping the clone forward, re-injecting recorded timer
//! values on the way.
//!
//! Three rules hold everywhere in this module:
//!
//! 1. **A step is a completed instruction or it is an error.** Recording and
//!    replay classify the stop after every single-step. Anything other than a
//!    completed step — a signal about to be delivered, a clone/fork/exec event,
//!    an unknown trap — is reported as [`RecordError::Unsupported`]; the step
//!    counter never advances past something that was not an instruction. The
//!    one stop that is not judged is a signal sent from outside to a checkpoint
//!    or a replay process: it is discarded and the step is issued again.
//! 2. **A position is published only after it was reached and checked.** A seek
//!    builds a candidate process, validates every replay step, compares the
//!    candidate's registers with the ones recorded at the target step, and only
//!    then replaces the session's live process. On any failure the candidate is
//!    killed and reaped and the session stays where it was.
//! 3. **Every process is owned.** Checkpoints, candidates and the live process
//!    are [`Tracee`] handles that kill and reap on drop, and all of them are
//!    direct children of the debugger, so nothing outlives the session as a
//!    zombie.
//!
//! `docs/ENGINE.md` states the full contract.

use crate::error::{RecordError, Result, UnsupportedEvent};
use crate::observe::{
    BoundaryClass, FidelityReport, Mismatch, Observation, VerifyMode, VerifyOptions,
};
use crate::options::{CancelToken, FaultPlan, ObservationMode, RecordOptions, RecordStats};
use chronos_arch::encoding::{decode_mrs_timer, is_svc};
use chronos_arch::{ModuleAddr, Pid, UserRegs, VirtAddr};
use chronos_core::step::SI_USER;
use chronos_core::CoreError;
use chronos_core::{
    is_svc_step_stop, step_tracee, take_pending_step_trap, BreakpointId, Inferior, PendingTrap,
    Stepped, StopReason,
};
use chronos_dwarf::{CfaRule, LineRow, LineTable};
use chronos_ptrace::{ProcessGroup, PtraceError, PtraceEvent, StraySignal, Tracee};
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Instant;

/// Time functions whose glibc implementation is served by the vDSO, which reads
/// the kernel timekeeping (`vvar`) page with ordinary loads. Those loads are not
/// `MRS` instructions and change over real time, so a recording that uses them
/// diverges on replay.
const VDSO_TIME_FNS: &[&str] = &[
    "clock_gettime",
    "clock_gettime64",
    "__clock_gettime",
    "gettimeofday",
    "clock_getres",
    "time",
];

/// Input functions whose result cannot be reproduced from a checkpoint: file
/// reads (a checkpoint shares the file offset with the process it was cloned
/// from) and other external input (not recorded at all).
const UNISOLABLE_INPUT_FNS: &[&str] = &[
    "fgets",
    "fread",
    "fscanf",
    "getline",
    "getdelim",
    "fgetc",
    "getc",
    "read",
    "pread",
    "pread64",
    "readv",
    "recv",
    "recvfrom",
    "recvmsg",
    "getrandom",
    "getentropy",
    "scanf",
];

/// Refuse to record a target that imports a function from the two lists above.
///
/// This is a pre-flight check against a fixed list of named imports that are
/// known to break replay. It is not a sandbox and not a proof of determinism: a
/// target can reach the same kernel services through a raw `svc`, through a
/// function that is not on the list, or through a library that makes the call on
/// its behalf, and this check will not notice. What happens *during* recording is
/// policed separately, step by step (see [`judge_step`]).
fn refuse_if_unrecordable(elf: &chronos_dwarf::ElfImage) -> Result<()> {
    let imports = elf.imported_functions()?;
    let first_of = |set: &[&str]| -> Option<String> {
        imports.iter().find(|i| set.contains(&i.as_str())).cloned()
    };
    const SCOPE: &str = "This check is a list of named imports known to break replay; it is not a \
                         sandbox, and passing it does not prove a target is deterministic.";
    if let Some(f) = first_of(VDSO_TIME_FNS) {
        return Err(RecordError::Refused(format!(
            "target imports `{f}`, which is on the list of calls Chronos cannot replay: glibc serves \
             it from the vDSO, which reads the kernel timekeeping (vvar) page, and those reads are \
             not recorded, so the replayed value would differ. Direct `mrs` counter reads are \
             supported. {SCOPE}"
        )));
    }
    if let Some(f) = first_of(UNISOLABLE_INPUT_FNS) {
        return Err(RecordError::Refused(format!(
            "target imports `{f}`, which is on the list of calls Chronos cannot replay: it reads \
             input that a checkpoint does not capture (a checkpoint shares file offsets with the \
             process it was cloned from, and external input is not recorded), so a replay would \
             read different data. {SCOPE}"
        )));
    }
    Ok(())
}

/// Why a signal for the target ends a recording.
const SIGNAL_DETAIL: &str =
    "Chronos does not record or replay signal delivery (handlers, or a fatal signal such \
     as a crash), so it stops here instead of treating the signal as an instruction.";

/// The verdict on the stop that followed one single-step.
enum StepKind {
    /// Exactly one instruction completed.
    Completed,
    /// The instruction was an exit system call; the process is gone.
    Exited(i32),
    /// Something else happened; the step does not count.
    Rejected(UnsupportedEvent, &'static str),
}

/// Decide what the stop after a single-step means.
///
/// A completed step is a `SIGTRAP` the kernel attributes to single-stepping
/// (`TRAP_TRACE`), or — only when the stepped instruction was an `svc` — the
/// `SI_USER` trap raised on return from the system call. A system call is
/// therefore one step: the kernel runs it to completion inside the step. Its
/// effects are not recorded; replay re-executes it. The step over an `svc` is
/// finished by [`finish_svc_step`].
fn judge_step(stop: StopReason, stepped_svc: bool) -> StepKind {
    match stop {
        StopReason::SingleStep => StepKind::Completed,
        stop if stepped_svc && is_svc_step_stop(stop) => StepKind::Completed,
        StopReason::Exited { code } => StepKind::Exited(code),
        StopReason::Terminated { signal } => StepKind::Rejected(
            UnsupportedEvent::Killed(signal),
            "The process being stepped no longer exists.",
        ),
        StopReason::Signal { signal } => {
            StepKind::Rejected(UnsupportedEvent::Signal(signal), SIGNAL_DETAIL)
        }
        StopReason::PtraceEvent {
            event: PtraceEvent::Clone | PtraceEvent::Fork | PtraceEvent::Vfork,
        } => StepKind::Rejected(
            UnsupportedEvent::ProcessCreation,
            "Chronos supports single-threaded, single-process targets only.",
        ),
        StopReason::PtraceEvent {
            event: PtraceEvent::Exec,
        } => StepKind::Rejected(
            UnsupportedEvent::Exec,
            "Chronos cannot follow a target into a new program image.",
        ),
        StopReason::PtraceEvent { .. } => StepKind::Rejected(
            UnsupportedEvent::PtraceEvent,
            "The step did not end as a completed instruction.",
        ),
        StopReason::SyscallStop => StepKind::Rejected(
            UnsupportedEvent::SyscallStop,
            "The step did not end as a completed instruction.",
        ),
        StopReason::Breakpoint { .. } => StepKind::Rejected(
            UnsupportedEvent::Breakpoint,
            "A `brk` in the target's own code raises a signal, which Chronos does not replay.",
        ),
        StopReason::HwBreakpoint => StepKind::Rejected(
            UnsupportedEvent::HwBreakpoint,
            "The step did not end as a completed instruction.",
        ),
        StopReason::UnknownTrap { si_code } => StepKind::Rejected(
            UnsupportedEvent::UnknownTrap(si_code),
            "The step did not end as a completed instruction.",
        ),
    }
}

/// Finish a step over an `svc` that [`judge_step`] accepted, so that the
/// process is left exactly as after any other completed instruction.
///
/// The kernel leaves the step trap pending after a stepped system call (see
/// [`chronos_core::step`]). Counting that stop would give every system call
/// two steps, the second identical to the first; and because writing the
/// registers re-arms the step, a checkpoint taken at the first would make the
/// second disappear. So the pending trap is taken here, inside the step that
/// the `svc` is, and checked: it has to be a step trap and the program counter
/// must not have moved.
fn finish_svc_step<T: Stepped>(target: &mut T) -> Result<StepKind>
where
    RecordError: From<T::Error>,
{
    Ok(match take_pending_step_trap(target)? {
        PendingTrap::NotPending | PendingTrap::Taken => StepKind::Completed,
        PendingTrap::Ran => StepKind::Rejected(
            UnsupportedEvent::UnknownTrap(SI_USER),
            "An instruction ran where the step trap left pending by a system call was expected.",
        ),
        PendingTrap::Other(stop) => judge_step(stop, false),
    })
}

/// A recorded checkpoint: a stopped cloned process at a known execution point.
struct Checkpoint {
    step: u64,
    tracee: Tracee,
}

/// The always-kept part of a step's first-run state.
#[derive(Clone, Copy)]
struct TracePoint {
    pc: u64,
    sp: u64,
    fp: u64,
    digest: u64,
}

/// How a recording ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingEnd {
    /// Execution reached the requested stop location; the final point is live.
    StopLocation,
    /// The target exited; the final point is a terminal point with no live state.
    Exited {
        /// The exit status.
        code: i32,
    },
}

/// Where the session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    /// At a point with a live process: registers and memory can be read.
    Live {
        /// The execution point.
        step: u64,
    },
    /// At the terminal point of a recording that ended with the target exiting.
    /// There is no process here; state reads return
    /// [`RecordError::NoLiveState`].
    Exited {
        /// The execution point (always the final step).
        step: u64,
        /// The recorded exit status.
        code: i32,
    },
}

/// The result of a step-like move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// The session moved to `step`.
    Moved {
        /// The new execution point.
        step: u64,
    },
    /// There was nothing earlier to stop at. The session is at step 0 (it was
    /// moved there if it was not there already).
    StartOfHistory,
    /// There was nothing later to stop at. The session is at the final step (it
    /// was moved there if it was not there already).
    EndOfRecording,
}

/// The result of a continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContinueOutcome {
    /// Stopped at a breakpoint: the PC at `step` is one of its addresses, i.e.
    /// the source line is about to execute.
    Breakpoint {
        /// The breakpoint that stopped execution (the lowest id if several match).
        id: BreakpointId,
        /// The execution point of the hit; the session is now there.
        step: u64,
    },
    /// No breakpoint was hit going backward. The session is at step 0.
    StartOfHistory,
    /// No breakpoint was hit going forward. The session is at the final step.
    EndOfRecording,
}

/// The processes a session holds (see [`Recorder::processes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProcesses {
    /// The live process at the current position; `None` at the terminal point.
    pub live: Option<Pid>,
    /// `(step, pid)` of every checkpoint, in step order.
    pub checkpoints: Vec<(u64, Pid)>,
}

/// A breakpoint as the engine holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BreakpointInfo {
    /// Stable id, never reused within a session.
    pub id: BreakpointId,
    /// The source file, as its path is written in the debug information. Empty
    /// for a symbol breakpoint.
    pub file: String,
    /// The line the breakpoint is on. This is the requested line, or the next
    /// line in the file that has code when the requested one has none. 0 for a
    /// symbol breakpoint.
    pub line: u64,
    /// The symbol name, for a breakpoint added with
    /// [`Recorder::add_breakpoint_symbol`].
    pub symbol: Option<String>,
    /// Every address the breakpoint covers (see [`Recorder::add_breakpoint`]).
    pub addrs: Vec<VirtAddr>,
    /// How many recorded execution points have their PC at one of `addrs`, over
    /// the whole recording.
    pub hits: u64,
}

/// Everything recorded about the first run that replay needs.
struct Tape {
    /// Step → (destination register, recorded timer value).
    mrs: HashMap<u64, (u8, u64)>,
    /// Steps whose instruction was an `svc`.
    svc_steps: HashSet<u64>,
    /// Per-step PC/SP/FP/digest. Index = step; live points only.
    trace: Vec<TracePoint>,
    /// Complete observations for a prefix of the steps.
    full: Vec<Observation>,
    total_steps: u64,
    end: RecordingEnd,
}

impl Tape {
    fn push_point(&mut self, obs: Observation, budget_bytes: usize) {
        self.trace.push(TracePoint {
            pc: obs.pc,
            sp: obs.sp,
            fp: obs.regs[29],
            digest: obs.digest(),
        });
        let complete = self.full.len() as u64 == obs.step;
        let fits = (self.full.len() + 1) * std::mem::size_of::<Observation>() <= budget_bytes;
        if complete && fits {
            self.full.push(obs);
        }
    }

    /// The fields in which `actual` differs from the first run at its step.
    fn compare(&self, actual: &Observation) -> Vec<(String, u64, u64)> {
        if let Some(expected) = self.full.get(actual.step as usize) {
            return expected.diff(actual);
        }
        match self.trace.get(actual.step as usize) {
            Some(t) if t.digest == actual.digest() => Vec::new(),
            Some(t) => vec![("digest".to_string(), t.digest, actual.digest())],
            None => vec![("digest".to_string(), 0, actual.digest())],
        }
    }

    fn exit_code(&self) -> Option<i32> {
        match self.end {
            RecordingEnd::Exited { code } => Some(code),
            RecordingEnd::StopLocation => None,
        }
    }
}

/// Active test faults, with a use count per plan.
#[derive(Default)]
struct Faults {
    plans: Vec<(FaultPlan, Cell<u32>)>,
}

impl Faults {
    fn any(&self, pred: impl Fn(&FaultPlan) -> bool) -> bool {
        self.plans.iter().any(|(p, _)| pred(p))
    }

    fn kill_at(&self, g: u64) -> bool {
        self.any(|p| matches!(p, FaultPlan::KillReplayAt { step } if *step == g))
    }

    fn interrupt_at(&self, g: u64) -> bool {
        self.any(|p| matches!(p, FaultPlan::InterruptReplayAt { step } if *step == g))
    }

    /// The `(register, xor)` corruptions to apply to the replay process after
    /// replay step `g`.
    fn corruptions_at(&self, g: u64) -> Vec<(usize, u64)> {
        self.plans
            .iter()
            .filter_map(|(p, _)| match p {
                FaultPlan::CorruptReplayAt { step, reg, xor } if *step == g => Some((*reg, *xor)),
                _ => None,
            })
            .collect()
    }

    /// The `(address, xor)` byte corruptions to apply to a replay process that
    /// has just reached point `s`.
    fn memory_corruptions_at(&self, s: u64) -> Vec<(u64, u8)> {
        self.plans
            .iter()
            .filter_map(|(p, _)| match p {
                FaultPlan::CorruptMemoryAt { step, addr, xor } if *step == s => Some((*addr, *xor)),
                _ => None,
            })
            .collect()
    }

    fn fail_read_at(&self, s: u64) -> bool {
        self.any(|p| matches!(p, FaultPlan::FailReadAt { step } if *step == s))
    }

    fn fail_checkpoint_at(&self, s: u64) -> bool {
        self.any(|p| matches!(p, FaultPlan::FailCheckpointAt { step } if *step == s))
    }

    fn perturb(&self, obs: &mut Observation) {
        for (plan, used) in &self.plans {
            if let FaultPlan::PerturbRegister { step, attempts, .. } = plan {
                if *step == obs.step && attempts.map(|m| used.get() < m).unwrap_or(true) {
                    used.set(used.get() + 1);
                    obs.perturb(plan);
                }
            }
        }
    }
}

/// Read the observed state at `step` through `read`, applying test faults.
fn acquire<E: Into<RecordError>>(
    read: impl FnOnce() -> std::result::Result<UserRegs, E>,
    step: u64,
    faults: &Faults,
) -> Result<Observation> {
    if faults.fail_read_at(step) {
        return Err(RecordError::Injected(format!(
            "state read at step {step} failed"
        )));
    }
    let regs = read().map_err(Into::into)?;
    let mut obs = Observation::from_regs(step, &regs);
    faults.perturb(&mut obs);
    Ok(obs)
}

/// Apply the test-only memory corruptions planned for point `step` to a replay
/// process that has just reached it.
fn corrupt_memory(tracee: &Tracee, step: u64, faults: &Faults) -> Result<()> {
    for (addr, xor) in faults.memory_corruptions_at(step) {
        let byte = tracee.read_mem(VirtAddr(addr), 1)?;
        tracee.write_data(VirtAddr(addr), &[byte[0] ^ xor])?;
    }
    Ok(())
}

/// Kill and reap the process a clone/fork/vfork event just announced, so the
/// rejected target does not leave a traced child behind.
fn reap_spawned<E>(event_msg: std::result::Result<u64, E>) {
    if let Ok(pid) = event_msg {
        if pid > 0 && pid <= i32::MAX as u64 {
            chronos_ptrace::kill_and_reap(Pid(pid as i32));
        }
    }
}

/// A reconstructed execution point that has not been published.
struct Candidate {
    tracee: Tracee,
    step: u64,
    /// `Some(code)` when the candidate ran into the recorded exit.
    exit: Option<i32>,
}

/// The most signals from outside that are discarded within one replay step.
const MAX_STRAY_SIGNALS: u32 = 256;

/// Whether the signal a replay process is stopped for was sent to it from
/// outside (by another process, or by the kernel on a terminal's behalf)
/// rather than raised by the instruction it just ran. The kernel marks a fault
/// with a positive `si_code`; a signal it sends itself has `SI_KERNEL`.
fn sent_from_outside(tracee: &Tracee, signal: i32) -> Result<bool> {
    let code = tracee.siginfo()?.si_code;
    let fault = matches!(
        signal,
        libc::SIGSEGV | libc::SIGBUS | libc::SIGILL | libc::SIGFPE | libc::SIGSYS
    );
    Ok(code <= 0 || (code == libc::SI_KERNEL && !fault))
}

/// A process the engine replays in. Nothing recorded contains a signal, so a
/// signal that reaches such a process from outside is not part of the
/// execution being reproduced: it is discarded and the step is issued again.
/// The kernel reports such a signal before the stepped instruction runs or
/// after it has completed, so the instruction still runs exactly once.
struct ReplayProcess<'a>(&'a mut Tracee);

impl Stepped for ReplayProcess<'_> {
    type Error = RecordError;
    fn step_once(&mut self) -> Result<StopReason> {
        for _ in 0..MAX_STRAY_SIGNALS {
            match step_tracee(self.0)? {
                StopReason::Signal { signal } if sent_from_outside(self.0, signal)? => {
                    tracing::debug!(
                        target: "chronos::record",
                        pid = self.0.pid().as_raw(),
                        signal,
                        "discarding a signal sent to a replay process"
                    );
                }
                stop => return Ok(stop),
            }
        }
        Err(RecordError::Replay(format!(
            "more than {MAX_STRAY_SIGNALS} signals reached the replay process within one step"
        )))
    }
    fn current_regs(&self) -> Result<UserRegs> {
        Ok(self.0.get_regs()?)
    }
}

/// Execute replay step `g` (taking the candidate from point `g - 1` to `g`) and
/// validate it. Returns `Some(code)` when the step was the recorded exit.
fn replay_step(tracee: &mut Tracee, g: u64, tape: &Tape, faults: &Faults) -> Result<Option<i32>> {
    let stop = if faults.kill_at(g) {
        tracee.kill()?;
        StopReason::Terminated {
            signal: libc::SIGKILL,
        }
    } else {
        let stop = ReplayProcess(tracee).step_once()?;
        if faults.interrupt_at(g) && !stop.is_terminal() {
            StopReason::Signal {
                signal: libc::SIGSTOP,
            }
        } else {
            stop
        }
    };
    let recorded_exit = if g == tape.total_steps {
        tape.exit_code()
    } else {
        None
    };
    let stepped_svc = tape.svc_steps.contains(&g);
    let kind = match judge_step(stop, stepped_svc) {
        StepKind::Completed if stepped_svc => finish_svc_step(&mut ReplayProcess(tracee))?,
        kind => kind,
    };
    match kind {
        StepKind::Completed => {
            if let Some(code) = recorded_exit {
                return Err(RecordError::Divergence {
                    step: g,
                    detail: format!(
                        "the recording ends here with exit status {code}, but the replay process \
                         kept running"
                    ),
                });
            }
            if let Some((rt, val)) = tape.mrs.get(&g).copied() {
                let mut regs = tracee.get_regs()?;
                regs.set_x(rt as usize, val);
                tracee.set_regs(&regs)?;
            }
            let corruptions = faults.corruptions_at(g);
            if !corruptions.is_empty() {
                let mut regs = tracee.get_regs()?;
                for (reg, xor) in corruptions {
                    if let Some(old) = regs.x(reg) {
                        regs.set_x(reg, old ^ xor);
                    }
                }
                tracee.set_regs(&regs)?;
            }
            corrupt_memory(tracee, g, faults)?;
            Ok(None)
        }
        StepKind::Exited(code) if recorded_exit == Some(code) => Ok(Some(code)),
        StepKind::Exited(code) => {
            Err(RecordError::Divergence {
                step: g,
                detail: match recorded_exit {
                    Some(rec) => {
                        format!("the replay process exited with status {code}, the recording with {rec}")
                    }
                    None => format!(
                    "the replay process exited with status {code} where the recording kept running"
                ),
                },
            })
        }
        StepKind::Rejected(UnsupportedEvent::Killed(signal), _) => Err(RecordError::Divergence {
            step: g,
            detail: format!("the replay process was killed by signal {signal}"),
        }),
        StepKind::Rejected(event, detail) => {
            if event == UnsupportedEvent::ProcessCreation {
                reap_spawned(tracee.event_msg());
            }
            Err(RecordError::Unsupported {
                step: g,
                event,
                detail: detail.to_string(),
            })
        }
    }
}

struct Bp {
    id: BreakpointId,
    file: String,
    line: u64,
    symbol: Option<String>,
    addrs: Vec<VirtAddr>,
    hits: u64,
}

/// Owns a recorded target and supports reverse execution over it.
///
/// All calls on one `Recorder` must come from the thread that created it: the
/// kernel ties a traced process to the thread that attached to it.
pub struct Recorder {
    inf: Inferior,
    checkpoints: Vec<Checkpoint>,
    tape: Tape,
    cur_step: u64,
    breakpoints: Vec<Bp>,
    next_bp_id: u32,
    opts: RecordOptions,
    faults: Faults,
    checkpoint_cap_reached: bool,
}

impl Recorder {
    // ---- recording ---------------------------------------------------------

    /// Launch `program`, run to `main`, and record single-stepped to exit, with
    /// default options.
    ///
    /// Recording to exit single-steps through libc teardown, which is slow;
    /// [`Recorder::record_until`] bounds the recording to the interesting part.
    pub fn record(program: &str, args: &[String]) -> Result<Recorder> {
        Self::record_with(program, args, RecordOptions::default())
    }

    /// [`Recorder::record`] with explicit options.
    pub fn record_with(program: &str, args: &[String], opts: RecordOptions) -> Result<Recorder> {
        Self::record_impl(program, args, &[], opts)
    }

    /// Like [`Recorder::record`] but stops recording when execution first reaches
    /// any instruction of `file:line` (or the target exits first), with default
    /// options.
    pub fn record_until(program: &str, args: &[String], file: &str, line: u64) -> Result<Recorder> {
        Self::record_until_with(program, args, file, line, RecordOptions::default())
    }

    /// [`Recorder::record_until`] with explicit options.
    pub fn record_until_with(
        program: &str,
        args: &[String],
        file: &str,
        line: u64,
        opts: RecordOptions,
    ) -> Result<Recorder> {
        // Resolve the stop addresses before the target runs.
        let elf = chronos_dwarf::ElfImage::load(program)?;
        let lt = LineTable::build(&elf)?;
        let stop_modules = lt.addresses_for_line(file, line);
        if stop_modules.is_empty() {
            return Err(RecordError::NoCodeAt {
                file: file.to_string(),
                line,
            });
        }
        Self::record_impl(program, args, &stop_modules, opts)
    }

    fn record_impl(
        program: &str,
        args: &[String],
        stop_modules: &[u64],
        opts: RecordOptions,
    ) -> Result<Recorder> {
        if opts.checkpoint_interval == 0 || opts.max_checkpoints == 0 {
            return Err(RecordError::Record(
                "checkpoint_interval and max_checkpoints must both be at least 1".into(),
            ));
        }
        refuse_if_unrecordable(&chronos_dwarf::ElfImage::load(program)?)?;

        // Launch-to-main is ordinary forward execution: a breakpoint at `main` and
        // a continue. Nothing before `main` is recorded or policed step by step;
        // whatever the loader and libc start-up did is simply part of the state
        // the first checkpoint captures.
        // The target gets its own process group, so signals a terminal sends to
        // the foreground group never reach it or the processes cloned from it.
        let mut inf = Inferior::launch_in(program, args, ProcessGroup::Own)?;
        let (bp, _) = inf.set_breakpoint_function("main")?;
        match inf.resume()? {
            StopReason::Breakpoint { .. } => {}
            other => {
                return Err(RecordError::Record(format!(
                    "the target did not reach main: {other:?}"
                )))
            }
        }
        // Remove the breakpoint so recording and every checkpoint see clean code.
        inf.remove_breakpoint(bp)?;

        let stop_addrs: Vec<VirtAddr> = stop_modules
            .iter()
            .map(|m| inf.translator().to_virt(ModuleAddr(*m)))
            .collect();

        let mut rec = Recorder {
            inf,
            checkpoints: Vec::new(),
            tape: Tape {
                mrs: HashMap::new(),
                svc_steps: HashSet::new(),
                trace: Vec::new(),
                full: Vec::new(),
                total_steps: 0,
                end: RecordingEnd::StopLocation,
            },
            cur_step: 0,
            breakpoints: Vec::new(),
            next_bp_id: 1,
            faults: Faults {
                plans: opts
                    .faults
                    .iter()
                    .cloned()
                    .map(|p| (p, Cell::new(0)))
                    .collect(),
            },
            opts,
            checkpoint_cap_reached: false,
        };
        // On an error below `rec` is dropped, which kills and reaps the target and
        // every checkpoint taken so far.
        rec.run_record(&stop_addrs)?;
        Ok(rec)
    }

    /// The single-step recording loop, stopping at exit or at any `stop_addrs`.
    fn run_record(&mut self, stop_addrs: &[VirtAddr]) -> Result<()> {
        let started = Instant::now();
        let budget = self.opts.observation_budget_bytes;
        self.checkpoint_here(0)?;
        let mut regs = self.inf.registers()?;
        self.tape
            .push_point(Observation::from_regs(0, &regs), budget);
        let mut cur = 0u64;
        let end = loop {
            let pc = VirtAddr(regs.pc);
            if stop_addrs.contains(&pc) {
                break RecordingEnd::StopLocation;
            }
            if self.opts.cancel.take() {
                return Err(RecordError::Cancelled);
            }
            if let Some(limit) = self.opts.deadline {
                if started.elapsed() > limit {
                    return Err(RecordError::DeadlineExceeded { limit, steps: cur });
                }
            }
            if cur >= self.opts.max_steps {
                return Err(RecordError::StepBudgetExceeded {
                    max_steps: self.opts.max_steps,
                });
            }
            let word = self.read_word(pc)?;
            let step = cur + 1;
            let stop = self.inf.raw_step()?;
            let kind = match judge_step(stop, is_svc(word)) {
                StepKind::Completed if is_svc(word) => finish_svc_step(&mut self.inf)?,
                kind => kind,
            };
            match kind {
                StepKind::Completed => {}
                StepKind::Exited(code) => {
                    cur = step;
                    break RecordingEnd::Exited { code };
                }
                StepKind::Rejected(event, detail) => {
                    if event == UnsupportedEvent::ProcessCreation {
                        reap_spawned(self.inf.event_msg());
                    }
                    return Err(RecordError::Unsupported {
                        step,
                        event,
                        detail: detail.to_string(),
                    });
                }
            }
            cur = step;
            regs = self.inf.registers()?;
            if is_svc(word) {
                self.tape.svc_steps.insert(cur);
            }
            if let Some((_, rt)) = decode_mrs_timer(word) {
                // `rt == 31` is the zero register: nothing to record or inject.
                if let Some(value) = regs.x(rt as usize) {
                    self.tape.mrs.insert(cur, (rt, value));
                }
            }
            self.tape
                .push_point(Observation::from_regs(cur, &regs), budget);
            if cur.is_multiple_of(self.opts.checkpoint_interval) {
                if self.checkpoints.len() < self.opts.max_checkpoints {
                    self.checkpoint_here(cur)?;
                } else {
                    self.checkpoint_cap_reached = true;
                }
            }
        };
        self.tape.total_steps = cur;
        self.tape.end = end;
        self.cur_step = cur;
        tracing::info!(
            target: "chronos::record",
            total_steps = cur,
            checkpoints = self.checkpoints.len(),
            timer_reads = self.tape.mrs.len(),
            ?end,
            "recording complete"
        );
        Ok(())
    }

    fn read_word(&self, pc: VirtAddr) -> Result<u32> {
        let b = self.inf.read_mem_raw(pc, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn checkpoint_here(&mut self, step: u64) -> Result<()> {
        if self.faults.fail_checkpoint_at(step) {
            return Err(RecordError::Injected(format!(
                "checkpoint at step {step} failed"
            )));
        }
        // A signal that reaches the target while the snapshot is being made is a
        // signal for the target, like one that shows up between two steps.
        let tracee = self.inf.fork_checkpoint().map_err(|e| match e {
            CoreError::Ptrace(PtraceError::SignalDuringInjection { signal, .. }) => {
                RecordError::Unsupported {
                    step: step + 1,
                    event: UnsupportedEvent::Signal(signal),
                    detail: SIGNAL_DETAIL.to_string(),
                }
            }
            other => other.into(),
        })?;
        self.checkpoints.push(Checkpoint { step, tracee });
        Ok(())
    }

    // ---- facts about the recording -----------------------------------------

    /// The final recorded step. Valid steps are `0..=total_steps()`.
    pub fn total_steps(&self) -> u64 {
        self.tape.total_steps
    }

    /// The current execution point (step ordinal).
    pub fn current_step(&self) -> u64 {
        self.cur_step
    }

    /// How the recording ended.
    pub fn recording_end(&self) -> RecordingEnd {
        self.tape.end
    }

    /// Where the session is, including whether there is live state there.
    pub fn position(&self) -> Position {
        match self.terminal_code() {
            Some(code) => Position::Exited {
                step: self.cur_step,
                code,
            },
            None => Position::Live {
                step: self.cur_step,
            },
        }
    }

    /// The exit status if the session is at the terminal point, else `None`.
    fn terminal_code(&self) -> Option<i32> {
        if self.cur_step == self.tape.total_steps {
            self.tape.exit_code()
        } else {
            None
        }
    }

    /// The options this recording was made with.
    pub fn options(&self) -> &RecordOptions {
        &self.opts
    }

    /// Facts about the recording.
    pub fn stats(&self) -> RecordStats {
        RecordStats {
            total_steps: self.tape.total_steps,
            checkpoints: self.checkpoints.len(),
            checkpoint_cap_reached: self.checkpoint_cap_reached,
            timer_reads: self.tape.mrs.len(),
            syscall_steps: self.tape.svc_steps.len(),
            observation_mode: self.observation_mode(),
            trace_bytes: self.tape.trace.len() * std::mem::size_of::<TracePoint>()
                + self.tape.full.len() * std::mem::size_of::<Observation>(),
        }
    }

    /// Whether a checkpoint was due but skipped because
    /// [`RecordOptions::max_checkpoints`] had been reached. When true, seeks past
    /// the last checkpoint replay from it and take time in proportion to the
    /// distance.
    pub fn checkpoint_cap_reached(&self) -> bool {
        self.checkpoint_cap_reached
    }

    /// A clone of the session's cancellation token.
    pub fn cancel_token(&self) -> CancelToken {
        self.opts.cancel.clone()
    }

    /// The number of checkpoints retained.
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.len()
    }

    /// The number of recorded generic-timer reads.
    pub fn timer_read_count(&self) -> usize {
        self.tape.mrs.len()
    }

    /// The execution points at which a checkpoint exists (ascending).
    pub fn checkpoint_steps(&self) -> Vec<u64> {
        self.checkpoints.iter().map(|c| c.step).collect()
    }

    /// The number of steps that have a recorded first-run state: every step, or
    /// every step but the last when the recording ended in exit.
    pub fn digest_count(&self) -> usize {
        self.tape.trace.len()
    }

    /// How first-run observations are kept (see
    /// [`RecordOptions::observation_budget_bytes`]).
    pub fn observation_mode(&self) -> ObservationMode {
        if self.tape.full.len() == self.tape.trace.len() {
            ObservationMode::Full
        } else {
            ObservationMode::Prefix {
                full_steps: self.tape.full.len() as u64,
            }
        }
    }

    /// The complete first-run observation at `step`, if one was kept. `None` for
    /// steps beyond the observation budget, for the terminal point, and for steps
    /// outside the recording.
    pub fn recorded_observation(&self, step: u64) -> Option<&Observation> {
        self.tape.full.get(step as usize)
    }

    /// The digest of the first-run observation at `step` (kept for every live
    /// step). Errors for steps outside the recording and for the terminal point.
    pub fn recorded_digest(&self, step: u64) -> Result<u64> {
        self.check_range(step)?;
        match self.tape.trace.get(step as usize) {
            Some(t) => Ok(t.digest),
            None => Err(self.no_live_state(step)),
        }
    }

    /// Where `step` sits relative to the checkpoints.
    pub fn boundary_class(&self, step: u64) -> Result<BoundaryClass> {
        self.check_range(step)?;
        let is_cp = |s: u64| {
            self.checkpoints
                .binary_search_by_key(&s, |c| c.step)
                .is_ok()
        };
        Ok(if step == 0 {
            BoundaryClass::Start
        } else if step == self.tape.total_steps {
            BoundaryClass::Final
        } else if is_cp(step) {
            BoundaryClass::Checkpoint
        } else if is_cp(step + 1) {
            BoundaryClass::BeforeCheckpoint
        } else if is_cp(step - 1) {
            BoundaryClass::AfterCheckpoint
        } else {
            BoundaryClass::Interior
        })
    }

    fn check_range(&self, step: u64) -> Result<()> {
        if step > self.tape.total_steps {
            return Err(RecordError::OutOfRange {
                requested: step,
                total: self.tape.total_steps,
            });
        }
        Ok(())
    }

    fn no_live_state(&self, step: u64) -> RecordError {
        RecordError::NoLiveState {
            step,
            code: self.tape.exit_code().unwrap_or(0),
        }
    }

    // ---- reading state at the current position ------------------------------

    /// The positioned inferior, for `print`, `backtrace`, locals and memory reads.
    /// It is a view for reading; do not change the process through it. At the
    /// terminal point there is no process and this is
    /// [`RecordError::NoLiveState`].
    pub fn inferior(&self) -> Result<&Inferior> {
        match self.terminal_code() {
            Some(_) => Err(self.no_live_state(self.cur_step)),
            None => Ok(&self.inf),
        }
    }

    /// Select the stack frame that `print` and locals are evaluated in (0 is the
    /// innermost). Every move resets the selection to frame 0. Same terminal rule
    /// as [`Recorder::inferior`].
    ///
    /// The engine does not hand out mutable access to the live process: running
    /// it directly would move it away from `current_step()` behind the engine's
    /// back.
    pub fn select_frame(&mut self, index: usize) -> Result<()> {
        if self.terminal_code().is_some() {
            return Err(self.no_live_state(self.cur_step));
        }
        Ok(self.inf.select_frame(index)?)
    }

    /// The observed register state at the current position, read from the live
    /// process. A failed read is an error, never a zeroed observation.
    pub fn observe(&self) -> Result<Observation> {
        let inf = self.inferior()?;
        acquire(|| inf.registers(), self.cur_step, &self.faults)
    }

    /// The full register file (x0..x30, SP, PC, PSTATE) at the current position.
    pub fn registers(&self) -> Result<UserRegs> {
        Ok(self.inferior()?.registers()?)
    }

    /// The processes this session holds right now: the live process at the
    /// current position (none at the terminal point) and one per checkpoint.
    pub fn processes(&self) -> SessionProcesses {
        SessionProcesses {
            live: match self.terminal_code() {
                Some(_) => None,
                None => Some(self.inf.pid()),
            },
            checkpoints: self
                .checkpoints
                .iter()
                .map(|c| (c.step, c.tracee.pid()))
                .collect(),
        }
    }

    /// The program counter at the current position.
    pub fn pc(&self) -> Result<VirtAddr> {
        Ok(self.inferior()?.pc()?)
    }

    /// The line-table row for the current position, or `None` when the PC has no
    /// line information.
    pub fn source_row(&self) -> Result<Option<LineRow>> {
        let inf = self.inferior()?;
        Ok(inf.source_at(inf.pc()?).cloned())
    }

    /// Evaluate `expr` in the selected frame at the current position.
    pub fn print(&self, expr: &str) -> Result<String> {
        Ok(self.inferior()?.print_expression(expr)?)
    }

    // ---- reconstruction ----------------------------------------------------

    /// Build a candidate process at `target` by cloning the nearest checkpoint at
    /// or before it and single-stepping forward, validating every step. The
    /// session itself is not touched. On error the candidate has already been
    /// killed and reaped (its handle is dropped on the way out).
    fn reconstruct(&mut self, target: u64) -> Result<Candidate> {
        self.check_range(target)?;
        let Recorder {
            checkpoints,
            tape,
            faults,
            opts,
            ..
        } = self;
        let idx = checkpoints
            .iter()
            .rposition(|c| c.step <= target)
            .ok_or_else(|| {
                RecordError::Replay(format!("no checkpoint at or before step {target}"))
            })?;
        let base = checkpoints[idx].step;
        if opts.cancel.take() {
            return Err(RecordError::Cancelled);
        }
        if faults.fail_checkpoint_at(base) {
            return Err(RecordError::Injected(format!(
                "cloning the checkpoint at step {base} failed"
            )));
        }
        let pid = checkpoints[idx].tracee.checkpoint(StraySignal::Discard)?;
        let mut cand = Candidate {
            tracee: Tracee::from_stopped(pid, true),
            step: base,
            exit: None,
        };
        corrupt_memory(&cand.tracee, base, faults)?;
        while cand.step < target {
            if opts.cancel.take() {
                return Err(RecordError::Cancelled);
            }
            let g = cand.step + 1;
            cand.exit = replay_step(&mut cand.tracee, g, tape, faults)?;
            cand.step = g;
        }
        Ok(cand)
    }

    /// Compare a candidate with the first run at its step. A terminal candidate
    /// has no state to compare (its exit status was checked by the last step).
    fn check_candidate(&self, cand: &Candidate) -> Result<Vec<(String, u64, u64)>> {
        if cand.exit.is_some() {
            return Ok(Vec::new());
        }
        let obs = acquire(|| cand.tracee.get_regs(), cand.step, &self.faults)?;
        Ok(self.tape.compare(&obs))
    }

    /// Seek to an execution point by replay.
    ///
    /// Step 0 is the first recorded point (the breakpoint location in `main`),
    /// step `N` is the state after `N` instructions, and `total_steps()` is the
    /// final recorded point. A step beyond that is
    /// [`RecordError::OutOfRange`]; nothing is clamped.
    ///
    /// The new position is published only after the replay process reached the
    /// step with every instruction completing as recorded and its registers equal
    /// to the first run's. If anything fails the session keeps its previous
    /// position and the replay process is killed and reaped.
    pub fn seek(&mut self, step: u64) -> Result<()> {
        self.check_range(step)?;
        if step == self.cur_step {
            return Ok(());
        }
        let cand = self.reconstruct(step)?;
        if let Some((field, expected, actual)) = self.check_candidate(&cand)?.into_iter().next() {
            return Err(RecordError::Divergence {
                step,
                detail: format!("{field} is {actual:#x}, the recording has {expected:#x}"),
            });
        }
        let Candidate { tracee, step, exit } = cand;
        self.inf.replace_tracee(tracee);
        if exit.is_some() {
            self.inf.mark_exited();
        }
        self.cur_step = step;
        Ok(())
    }

    // ---- instruction and line stepping ---------------------------------------

    /// Forward one instruction. At the final step this is a no-op reported as
    /// [`StepOutcome::EndOfRecording`].
    pub fn stepi(&mut self) -> Result<StepOutcome> {
        if self.cur_step >= self.tape.total_steps {
            return Ok(StepOutcome::EndOfRecording);
        }
        let step = self.cur_step + 1;
        self.seek(step)?;
        Ok(StepOutcome::Moved { step })
    }

    /// Back one instruction. At step 0 this is a no-op reported as
    /// [`StepOutcome::StartOfHistory`].
    pub fn reverse_stepi(&mut self) -> Result<StepOutcome> {
        if self.cur_step == 0 {
            return Ok(StepOutcome::StartOfHistory);
        }
        let step = self.cur_step - 1;
        self.seek(step)?;
        Ok(StepOutcome::Moved { step })
    }

    /// Forward to the next execution point whose source location (file and line)
    /// is known and differs from the current one, entering called functions.
    pub fn forward_step(&mut self) -> Result<StepOutcome> {
        self.line_move(true, false)
    }

    /// Like [`Recorder::forward_step`], but execution points inside functions
    /// called from the current frame are skipped: the stop is in the current
    /// frame or, after a return, in a caller.
    pub fn forward_next(&mut self) -> Result<StepOutcome> {
        self.line_move(true, true)
    }

    /// Back to the start of the previous source line.
    ///
    /// Going backward from the current point, the first point with a known source
    /// location (file and line) different from the current one is found; the
    /// session then lands on the first point of the uninterrupted run of points
    /// sharing that location, i.e. where that line began executing. Points
    /// without line information (libc, PLT stubs) are passed over. Called
    /// functions with line information are entered.
    pub fn reverse_step(&mut self) -> Result<StepOutcome> {
        self.line_move(false, false)
    }

    /// Like [`Recorder::reverse_step`], but does not stop inside callees: only
    /// points in the current frame or a shallower one are considered, and a call
    /// made by the line being landed on is treated as part of that line. Frame
    /// depth is the canonical frame address from the unwind information.
    pub fn reverse_next(&mut self) -> Result<StepOutcome> {
        self.line_move(false, true)
    }

    fn line_move(&mut self, forward: bool, over_calls: bool) -> Result<StepOutcome> {
        let target = if forward {
            self.forward_line_target(over_calls)?
        } else {
            self.reverse_line_target(over_calls)?
        };
        match target {
            Some(step) => {
                self.seek(step)?;
                Ok(StepOutcome::Moved { step })
            }
            None if forward => {
                self.seek(self.tape.total_steps)?;
                Ok(StepOutcome::EndOfRecording)
            }
            None => {
                self.seek(0)?;
                Ok(StepOutcome::StartOfHistory)
            }
        }
    }

    /// The source identity `(file path, line)` of the PC recorded at `step`, or
    /// `None` when the step has no line information (or is the terminal point).
    fn key_at(&self, step: u64) -> Option<(&str, u64)> {
        let t = self.tape.trace.get(step as usize)?;
        self.inf
            .source_at(VirtAddr(t.pc))
            .filter(|r| r.line != 0)
            .map(|r| (r.file.as_str(), r.line))
    }

    fn forward_line_target(&self, over_calls: bool) -> Result<Option<u64>> {
        let cur = self.cur_step;
        let mut frames = FrameDepths::new(self);
        let k0 = self.key_at(cur);
        let f0 = if over_calls { frames.cfa(cur)? } else { None };
        for s in cur + 1..self.tape.trace.len() as u64 {
            if over_calls && deeper(frames.cfa(s)?, f0) {
                continue;
            }
            let k = self.key_at(s);
            if k.is_some() && k != k0 {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    fn reverse_line_target(&self, over_calls: bool) -> Result<Option<u64>> {
        let mut frames = FrameDepths::new(self);
        let k0 = self.key_at(self.cur_step);
        let f0 = if over_calls {
            frames.cfa(self.cur_step)?
        } else {
            None
        };
        // Phase 1: the nearest earlier point on a different known line (in this
        // frame or a shallower one when stepping over calls).
        let mut s = self.cur_step.min(self.tape.trace.len() as u64);
        let land = loop {
            if s == 0 {
                return Ok(None);
            }
            s -= 1;
            if over_calls && deeper(frames.cfa(s)?, f0) {
                continue;
            }
            let k = self.key_at(s);
            if k.is_some() && k != k0 {
                break s;
            }
        };
        // Phase 2: walk back to where that line's run began.
        let k1 = self.key_at(land);
        let f1 = if over_calls { frames.cfa(land)? } else { None };
        let mut start = land;
        let mut p = land;
        while p > 0 {
            p -= 1;
            let kp = self.key_at(p);
            if kp.is_none() {
                continue;
            }
            if over_calls {
                let fp = frames.cfa(p)?;
                if deeper(fp, f1) {
                    continue;
                }
                if kp == k1 && same_frame(fp, f1) {
                    start = p;
                    continue;
                }
                break;
            }
            if kp == k1 {
                start = p;
            } else {
                break;
            }
        }
        Ok(Some(start))
    }

    // ---- breakpoints -------------------------------------------------------

    /// Add a breakpoint on a source line and return its id.
    ///
    /// `file` may be a full path as written in the debug information or any
    /// trailing part of one on a directory boundary (usually just the file name).
    /// If it matches more than one source file the call fails with
    /// [`RecordError::AmbiguousFile`] naming them.
    ///
    /// The breakpoint covers **every place the line begins** in the line table:
    /// rows are taken in address order (one row per address, the last one the
    /// line program emitted), grouped into maximal runs of consecutive rows with
    /// the same file and line, and the breakpoint gets the address of the first
    /// `is_stmt` row of each run. A line that the compiler split into several
    /// pieces (a `for` header, an inlined or duplicated body) therefore has
    /// several addresses and is hit each time execution enters any of them.
    ///
    /// If the line has no code, the next line in the same file that has code is
    /// used, and [`BreakpointInfo::line`] reports that line. If there is none the
    /// call fails with [`RecordError::NoCodeAt`].
    ///
    /// Adding a location that already has a breakpoint returns the existing id.
    pub fn add_breakpoint(&mut self, file: &str, line: u64) -> Result<BreakpointId> {
        let lt = self.inf.line_table();
        let path = resolve_source_file(lt, file, line)?;
        let (line, modules) =
            line_start_addresses(lt, &path, line).ok_or_else(|| RecordError::NoCodeAt {
                file: file.to_string(),
                line,
            })?;
        if let Some(existing) = self
            .breakpoints
            .iter()
            .find(|b| b.symbol.is_none() && b.file == path && b.line == line)
        {
            return Ok(existing.id);
        }
        let addrs: Vec<VirtAddr> = modules
            .into_iter()
            .map(|m| self.inf.translator().to_virt(ModuleAddr(m)))
            .collect();
        Ok(self.push_breakpoint(path, line, None, addrs))
    }

    /// Add a breakpoint at the address of an ELF symbol (a function, or a label
    /// in hand-written assembly) and return its id.
    ///
    /// The breakpoint covers exactly the symbol's address: for a C function that
    /// is its first instruction, before the prologue has run. A name the symbol
    /// table does not define is [`RecordError::NoSuchSymbol`]. Adding a symbol
    /// that already has a breakpoint returns the existing id.
    pub fn add_breakpoint_symbol(&mut self, name: &str) -> Result<BreakpointId> {
        let module = self
            .inf
            .elf()
            .symbol(name)?
            .ok_or_else(|| RecordError::NoSuchSymbol(name.to_string()))?;
        if let Some(existing) = self
            .breakpoints
            .iter()
            .find(|b| b.symbol.as_deref() == Some(name))
        {
            return Ok(existing.id);
        }
        let addr = self.inf.translator().to_virt(module);
        Ok(self.push_breakpoint(String::new(), 0, Some(name.to_string()), vec![addr]))
    }

    fn push_breakpoint(
        &mut self,
        file: String,
        line: u64,
        symbol: Option<String>,
        addrs: Vec<VirtAddr>,
    ) -> BreakpointId {
        let hits = self
            .tape
            .trace
            .iter()
            .filter(|t| addrs.contains(&VirtAddr(t.pc)))
            .count() as u64;
        let id = BreakpointId(self.next_bp_id);
        self.next_bp_id += 1;
        self.breakpoints.push(Bp {
            id,
            file,
            line,
            symbol,
            addrs,
            hits,
        });
        id
    }

    /// Remove a breakpoint. An id that does not exist (including one already
    /// removed) is [`RecordError::NoSuchBreakpoint`].
    pub fn remove_breakpoint(&mut self, id: BreakpointId) -> Result<()> {
        let idx = self
            .breakpoints
            .iter()
            .position(|b| b.id == id)
            .ok_or(RecordError::NoSuchBreakpoint(id.0))?;
        self.breakpoints.remove(idx);
        Ok(())
    }

    /// All breakpoints, in creation order.
    pub fn breakpoints(&self) -> Vec<BreakpointInfo> {
        self.breakpoints
            .iter()
            .map(|b| BreakpointInfo {
                id: b.id,
                file: b.file.clone(),
                line: b.line,
                symbol: b.symbol.clone(),
                addrs: b.addrs.clone(),
                hits: b.hits,
            })
            .collect()
    }

    /// The lowest-id breakpoint whose addresses include the PC recorded at `step`.
    fn breakpoint_at(&self, step: u64) -> Option<BreakpointId> {
        let pc = VirtAddr(self.tape.trace.get(step as usize)?.pc);
        self.breakpoints
            .iter()
            .filter(|b| b.addrs.contains(&pc))
            .map(|b| b.id)
            .min()
    }

    /// Go back to the latest execution point strictly before the current one at
    /// which a breakpoint's address is the PC. With no such point the session
    /// moves to step 0 and the result is [`ContinueOutcome::StartOfHistory`].
    pub fn reverse_continue(&mut self) -> Result<ContinueOutcome> {
        let hit = (0..self.cur_step)
            .rev()
            .find_map(|s| self.breakpoint_at(s).map(|id| (id, s)));
        match hit {
            Some((id, step)) => {
                self.seek(step)?;
                Ok(ContinueOutcome::Breakpoint { id, step })
            }
            None => {
                self.seek(0)?;
                Ok(ContinueOutcome::StartOfHistory)
            }
        }
    }

    /// Go forward to the earliest execution point strictly after the current one
    /// at which a breakpoint's address is the PC. With no such point the session
    /// moves to the final step and the result is
    /// [`ContinueOutcome::EndOfRecording`].
    pub fn forward_continue(&mut self) -> Result<ContinueOutcome> {
        let hit = (self.cur_step + 1..=self.tape.total_steps)
            .find_map(|s| self.breakpoint_at(s).map(|id| (id, s)));
        match hit {
            Some((id, step)) => {
                self.seek(step)?;
                Ok(ContinueOutcome::Breakpoint { id, step })
            }
            None => {
                self.seek(self.tape.total_steps)?;
                Ok(ContinueOutcome::EndOfRecording)
            }
        }
    }

    // ---- verification ------------------------------------------------------

    /// Check replay against the first run.
    ///
    /// For each selected execution point a fresh replay process is built exactly
    /// as a seek would build it, its observed state is read, and it is compared
    /// field by field with the state recorded during the first run (by digest for
    /// steps beyond the observation budget). At a terminal final point the check
    /// is that replay exits there with the recorded status.
    ///
    /// Verification never moves the session: the replay processes it builds are
    /// discarded, and [`Recorder::current_step`] is the same before and after.
    /// The only error it returns is [`RecordError::Cancelled`]; every other
    /// failure is data in the report.
    pub fn verify(&mut self, opts: VerifyOptions) -> Result<FidelityReport> {
        let total = self.tape.total_steps;
        let stride = opts.stride.max(1);
        let mut points: BTreeSet<u64> = (0..=total).step_by(stride as usize).collect();
        if opts.include_boundaries {
            points.insert(0);
            points.insert(total);
            for c in self.checkpoints.iter().map(|c| c.step) {
                points.extend([c.saturating_sub(1), c, (c + 1).min(total)]);
            }
        }
        let max_attempts = match opts.mode {
            VerifyMode::Strict => 1,
            VerifyMode::Diagnostic { max_attempts } => max_attempts.max(1),
        };
        let mut report = FidelityReport::new(opts.mode);
        for step in points {
            let boundary = self.boundary_class(step)?;
            report.points_checked += 1;
            *report.by_boundary.entry(boundary).or_insert(0) += 1;
            let mut matched = false;
            for attempt in 1..=max_attempts {
                if attempt > 1 {
                    report.retries += 1;
                }
                let outcome = self
                    .reconstruct(step)
                    .and_then(|cand| self.check_candidate(&cand));
                match outcome {
                    Ok(diffs) if diffs.is_empty() => {
                        matched = true;
                        break;
                    }
                    Ok(diffs) => {
                        for (field, expected, actual) in diffs {
                            report.mismatches.push(Mismatch {
                                step,
                                boundary,
                                field,
                                expected,
                                actual,
                                attempt,
                            });
                        }
                    }
                    Err(RecordError::Cancelled) => return Err(RecordError::Cancelled),
                    Err(e) => report.acquisition_errors.push((step, e.to_string())),
                }
            }
            if !matched {
                report.failed_points.push(step);
            }
        }
        tracing::info!(
            target: "chronos::record",
            points = report.points_checked,
            mismatches = report.mismatches.len(),
            acquisition_errors = report.acquisition_errors.len(),
            retries = report.retries,
            "replay verification finished"
        );
        Ok(report)
    }

    /// Legacy form of [`Recorder::verify`]: a strict pass at `stride` with
    /// boundaries included, returning the first step that failed, if any.
    pub fn verify_fidelity(&mut self, stride: u64) -> Result<Option<u64>> {
        let report = self.verify(VerifyOptions {
            stride,
            ..VerifyOptions::default()
        })?;
        Ok(report.failed_points.first().copied())
    }

    // ---- test support ------------------------------------------------------

    /// Arm a deliberate failure. Test-only; see [`FaultPlan`].
    #[doc(hidden)]
    pub fn inject_fault(&mut self, plan: FaultPlan) {
        self.faults.plans.push((plan, Cell::new(0)));
    }

    /// Disarm every injected fault.
    #[doc(hidden)]
    pub fn clear_faults(&mut self) {
        self.faults.plans.clear();
    }
}

/// Whether frame address `cfa` belongs to a callee of the frame at `reference`
/// (the stack grows down, so a callee's CFA is lower). Unknown depths are never
/// treated as deeper.
fn deeper(cfa: Option<u64>, reference: Option<u64>) -> bool {
    matches!((cfa, reference), (Some(c), Some(r)) if c < r)
}

/// Whether two frame addresses denote the same activation. Unknown depths are
/// treated as the same frame.
fn same_frame(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Frame depth (canonical frame address) of recorded steps, with the unwind rule
/// cached per PC because looking one up walks the unwind table.
struct FrameDepths<'a> {
    rec: &'a Recorder,
    rules: HashMap<u64, Option<CfaRule>>,
}

impl<'a> FrameDepths<'a> {
    fn new(rec: &'a Recorder) -> Self {
        FrameDepths {
            rec,
            rules: HashMap::new(),
        }
    }

    /// The CFA at `step`, or `None` when the step is the terminal point, its PC
    /// has no unwind information, or the rule is not based on SP or the frame
    /// pointer.
    fn cfa(&mut self, step: u64) -> Result<Option<u64>> {
        let Some(t) = self.rec.tape.trace.get(step as usize) else {
            return Ok(None);
        };
        let rule = match self.rules.get(&t.pc) {
            Some(rule) => rule.clone(),
            None => {
                let rule = self.rec.inf.cfa_rule_at(VirtAddr(t.pc))?;
                self.rules.insert(t.pc, rule.clone());
                rule
            }
        };
        Ok(match rule {
            Some(CfaRule::RegisterOffset { reg: 31, offset }) => {
                Some((t.sp as i64).wrapping_add(offset) as u64)
            }
            Some(CfaRule::RegisterOffset { reg: 29, offset }) => {
                Some((t.fp as i64).wrapping_add(offset) as u64)
            }
            _ => None,
        })
    }
}

/// Resolve a user-supplied file name to exactly one source path in the line
/// table: an exact match, or a match of trailing path components.
fn resolve_source_file(lt: &LineTable, file: &str, line: u64) -> Result<String> {
    let suffix = format!("/{file}");
    let candidates: BTreeSet<&str> = lt
        .rows()
        .iter()
        .filter(|r| !r.end_sequence)
        .map(|r| r.file.as_str())
        .filter(|f| *f == file || f.ends_with(&suffix))
        .collect();
    let mut it = candidates.iter();
    match (it.next(), it.next()) {
        (Some(only), None) => Ok(only.to_string()),
        (None, _) => Err(RecordError::NoCodeAt {
            file: file.to_string(),
            line,
        }),
        _ => Err(RecordError::AmbiguousFile {
            file: file.to_string(),
            candidates: candidates.iter().map(|c| c.to_string()).collect(),
        }),
    }
}

/// The module addresses at which `path:line` begins (see
/// [`Recorder::add_breakpoint`]), together with the line actually used: `line`
/// itself, or the next line of `path` that has code.
fn line_start_addresses(lt: &LineTable, path: &str, line: u64) -> Option<(u64, Vec<u64>)> {
    // One effective row per address: the last one emitted, which is also the row
    // `LineTable::line_for_address` reports for that address.
    let rows = lt.rows();
    let mut effective: Vec<&LineRow> = Vec::with_capacity(rows.len());
    for r in rows {
        match effective.last_mut() {
            Some(last) if last.addr == r.addr => *last = r,
            _ => effective.push(r),
        }
    }
    // Run starts per line of this file.
    let mut starts: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut i = 0;
    while i < effective.len() {
        let head = effective[i];
        let mut j = i + 1;
        while j < effective.len()
            && !head.end_sequence
            && !effective[j].end_sequence
            && effective[j].file == head.file
            && effective[j].line == head.line
        {
            j += 1;
        }
        if !head.end_sequence && head.file == path && head.line != 0 {
            if let Some(first_stmt) = effective[i..j].iter().find(|r| r.is_stmt) {
                starts.entry(head.line).or_default().push(first_stmt.addr);
            }
        }
        i = j;
    }
    let used = if starts.contains_key(&line) {
        line
    } else {
        starts.keys().copied().filter(|l| *l > line).min()?
    };
    let mut addrs = starts.remove(&used)?;
    addrs.sort_unstable();
    addrs.dedup();
    Some((used, addrs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronos_core::step::PSTATE_SS;

    #[test]
    fn only_completed_instructions_count_as_steps() {
        use StopReason as S;
        assert!(matches!(
            judge_step(S::SingleStep, false),
            StepKind::Completed
        ));
        // The syscall-return trap counts only when the instruction was an svc.
        assert!(matches!(
            judge_step(S::UnknownTrap { si_code: SI_USER }, true),
            StepKind::Completed
        ));
        assert!(matches!(
            judge_step(S::UnknownTrap { si_code: SI_USER }, false),
            StepKind::Rejected(UnsupportedEvent::UnknownTrap(0), _)
        ));
        assert!(matches!(
            judge_step(S::Signal { signal: 10 }, false),
            StepKind::Rejected(UnsupportedEvent::Signal(10), _)
        ));
        for event in [PtraceEvent::Clone, PtraceEvent::Fork, PtraceEvent::Vfork] {
            assert!(matches!(
                judge_step(S::PtraceEvent { event }, true),
                StepKind::Rejected(UnsupportedEvent::ProcessCreation, _)
            ));
        }
        assert!(matches!(
            judge_step(
                S::PtraceEvent {
                    event: PtraceEvent::Exec
                },
                true
            ),
            StepKind::Rejected(UnsupportedEvent::Exec, _)
        ));
        assert!(matches!(
            judge_step(S::SyscallStop, true),
            StepKind::Rejected(UnsupportedEvent::SyscallStop, _)
        ));
        assert!(matches!(
            judge_step(S::HwBreakpoint, false),
            StepKind::Rejected(UnsupportedEvent::HwBreakpoint, _)
        ));
        assert!(matches!(
            judge_step(S::Exited { code: 3 }, true),
            StepKind::Exited(3)
        ));
        assert!(matches!(
            judge_step(S::Terminated { signal: 9 }, false),
            StepKind::Rejected(UnsupportedEvent::Killed(9), _)
        ));
    }

    /// A stand-in process: `pending` says whether a step trap is pending, and
    /// each step either takes it or runs an instruction (PC + 4).
    struct FakeProcess {
        pc: u64,
        pending: bool,
        next_stop: Option<StopReason>,
        steps: u32,
    }

    impl Stepped for FakeProcess {
        type Error = RecordError;
        fn step_once(&mut self) -> Result<StopReason> {
            self.steps += 1;
            if let Some(stop) = self.next_stop.take() {
                return Ok(stop);
            }
            if self.pending {
                self.pending = false;
            } else {
                self.pc += 4;
            }
            Ok(StopReason::SingleStep)
        }
        fn current_regs(&self) -> Result<UserRegs> {
            Ok(UserRegs {
                pc: self.pc,
                pstate: if self.pending { 0 } else { PSTATE_SS },
                ..UserRegs::default()
            })
        }
    }

    #[test]
    fn a_system_call_step_takes_the_pending_step_trap() {
        let fake = |pending, next_stop| FakeProcess {
            pc: 0x1000,
            pending,
            next_stop,
            steps: 0,
        };
        // Pending: one more stop is taken, and nothing runs.
        let mut p = fake(true, None);
        assert!(matches!(finish_svc_step(&mut p), Ok(StepKind::Completed)));
        assert_eq!((p.steps, p.pc, p.pending), (1, 0x1000, false));
        // Not pending: the process is left alone.
        let mut p = fake(false, None);
        assert!(matches!(finish_svc_step(&mut p), Ok(StepKind::Completed)));
        assert_eq!((p.steps, p.pc), (0, 0x1000));
        // A signal arriving instead of the trap is not a completed step.
        let mut p = fake(true, Some(StopReason::Signal { signal: 10 }));
        assert!(matches!(
            finish_svc_step(&mut p),
            Ok(StepKind::Rejected(UnsupportedEvent::Signal(10), _))
        ));
        // Neither is a second system-call trap.
        let mut p = fake(true, Some(StopReason::UnknownTrap { si_code: SI_USER }));
        assert!(matches!(
            finish_svc_step(&mut p),
            Ok(StepKind::Rejected(UnsupportedEvent::UnknownTrap(0), _))
        ));
        // If the stop ran an instruction, the step is refused, not miscounted.
        let mut p = fake(true, None);
        p.pending = false;
        let mut lying = LyingRegs(p);
        assert!(matches!(
            finish_svc_step(&mut lying),
            Ok(StepKind::Rejected(UnsupportedEvent::UnknownTrap(0), _))
        ));
    }

    /// Reports a pending trap at the first read although the next step runs an
    /// instruction.
    struct LyingRegs(FakeProcess);

    impl Stepped for LyingRegs {
        type Error = RecordError;
        fn step_once(&mut self) -> Result<StopReason> {
            self.0.step_once()
        }
        fn current_regs(&self) -> Result<UserRegs> {
            let mut regs = self.0.current_regs()?;
            if self.0.steps == 0 {
                regs.pstate = 0;
            }
            Ok(regs)
        }
    }

    #[test]
    fn frame_depth_comparisons() {
        assert!(deeper(Some(0x100), Some(0x200)));
        assert!(!deeper(Some(0x200), Some(0x200)));
        assert!(!deeper(Some(0x300), Some(0x200)));
        assert!(!deeper(None, Some(0x200)));
        assert!(!deeper(Some(0x100), None));
        assert!(same_frame(Some(1), Some(1)));
        assert!(!same_frame(Some(1), Some(2)));
        assert!(same_frame(None, Some(2)));
    }
}

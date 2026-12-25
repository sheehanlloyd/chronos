//! Error type for the record/replay engine.
//!
//! Every variant documents what state the session is in after it is returned.
//! The short version: an error from a recording call means there is no session
//! (everything it started has been killed and reaped), and an error from any call
//! on an existing [`crate::Recorder`] leaves the session at the position it had
//! before the call.

use std::time::Duration;

/// What the engine saw instead of a completed single instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsupportedEvent {
    /// A signal was about to be delivered to the target (signal-delivery stop).
    Signal(i32),
    /// The target created a thread or a child process (clone/fork/vfork event).
    ProcessCreation,
    /// The target replaced its image with `execve`.
    Exec,
    /// Some other ptrace event stop.
    PtraceEvent,
    /// A syscall-entry/exit stop, which single-stepping never asks for.
    SyscallStop,
    /// The target executed its own `BRK` instruction.
    Breakpoint,
    /// A hardware breakpoint or watchpoint trap.
    HwBreakpoint,
    /// A `SIGTRAP` with an `si_code` the engine does not attribute to a step.
    UnknownTrap(i32),
    /// The target was killed by a signal from outside while being stepped.
    Killed(i32),
}

impl std::fmt::Display for UnsupportedEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnsupportedEvent::Signal(s) => write!(f, "signal {s} delivered to the target"),
            UnsupportedEvent::ProcessCreation => {
                write!(f, "the target created a thread or child process")
            }
            UnsupportedEvent::Exec => write!(f, "the target called execve"),
            UnsupportedEvent::PtraceEvent => write!(f, "unexpected ptrace event"),
            UnsupportedEvent::SyscallStop => write!(f, "unexpected syscall stop"),
            UnsupportedEvent::Breakpoint => {
                write!(f, "the target executed its own breakpoint instruction")
            }
            UnsupportedEvent::HwBreakpoint => write!(f, "hardware breakpoint trap"),
            UnsupportedEvent::UnknownTrap(c) => write!(f, "unrecognised trap (si_code {c})"),
            UnsupportedEvent::Killed(s) => write!(f, "the target was killed by signal {s}"),
        }
    }
}

/// Failures during recording or reverse execution.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// An error from the debugger core. Session state: unchanged (see module docs).
    #[error(transparent)]
    Core(#[from] chronos_core::CoreError),

    /// An error from the ptrace layer. Session state: unchanged.
    #[error(transparent)]
    Ptrace(#[from] chronos_ptrace::PtraceError),

    /// An error from the ELF/DWARF layer. Session state: unchanged.
    #[error(transparent)]
    Dwarf(#[from] chronos_dwarf::DwarfError),

    /// Recording could not be set up or completed (bad options, the target never
    /// reached `main`, a checkpoint could not be taken). No session exists.
    #[error("recording failed: {0}")]
    Record(String),

    /// Recording was refused before the target ran because it imports a function
    /// on the list of calls known to break replay (clock reads through the vDSO,
    /// file and external input). The list is a set of named known-bad imports; it
    /// is not a sandbox and does not prove that a target that passes it is
    /// deterministic. No session exists.
    #[error("cannot record faithfully: {0}")]
    Refused(String),

    /// While single-stepping, something other than one completed instruction
    /// happened at `step` (the ordinal of the instruction that did not complete).
    /// During recording no session exists afterwards; during replay the session
    /// stays at its previous position.
    #[error("unsupported event at step {step}: {event}. {detail}")]
    Unsupported {
        /// The ordinal of the step that did not complete.
        step: u64,
        /// What was observed.
        event: UnsupportedEvent,
        /// Why the engine cannot continue past it.
        detail: String,
    },

    /// Recording reached the step budget ([`crate::RecordOptions::max_steps`])
    /// before the stop location or exit. No session exists.
    #[error("recording stopped: the target ran more than {max_steps} instructions without reaching the stop location or exiting")]
    StepBudgetExceeded {
        /// The budget that was exhausted.
        max_steps: u64,
    },

    /// Recording ran past its wall-clock deadline. No session exists.
    #[error("recording stopped: deadline of {limit:?} passed after {steps} instructions")]
    DeadlineExceeded {
        /// The configured deadline.
        limit: Duration,
        /// Instructions recorded when the deadline passed.
        steps: u64,
    },

    /// The operation was cancelled through its [`crate::CancelToken`]. During
    /// recording no session exists; otherwise the session stays at its previous
    /// position.
    #[error("operation cancelled")]
    Cancelled,

    /// A seek asked for a step beyond the recording. Session state: unchanged.
    #[error("step {requested} is outside the recording (valid steps are 0..={total})")]
    OutOfRange {
        /// The requested step.
        requested: u64,
        /// The final recorded step.
        total: u64,
    },

    /// Replay did not reproduce the recording at `step`: the replay process ended
    /// early, ended with a different exit status, or its registers differ from the
    /// ones recorded. Session state: unchanged; the diverged replay process has
    /// been killed and reaped.
    #[error("replay diverged from the recording at step {step}: {detail}")]
    Divergence {
        /// The step at which the difference was detected.
        step: u64,
        /// What differed.
        detail: String,
    },

    /// A state read was asked for at the terminal point of a recording that ended
    /// with the target exiting. There is no process there, so there are no
    /// registers or memory to read. Session state: unchanged.
    #[error("no live state at step {step}: the target exited with status {code} there")]
    NoLiveState {
        /// The terminal step.
        step: u64,
        /// The recorded exit status.
        code: i32,
    },

    /// No machine code is attributed to this source location (after also looking
    /// for a later line in the same file). Session state: unchanged.
    #[error("no code at {file}:{line}")]
    NoCodeAt {
        /// The file as given.
        file: String,
        /// The line as given.
        line: u64,
    },

    /// The ELF symbol table does not define this name. Session state: unchanged.
    #[error("no symbol named {0:?}")]
    NoSuchSymbol(String),

    /// A file name matches more than one source file in the debug information.
    /// Session state: unchanged.
    #[error("file name {file:?} is ambiguous; it matches {}", candidates.join(", "))]
    AmbiguousFile {
        /// The name as given.
        file: String,
        /// Every source path it matches.
        candidates: Vec<String>,
    },

    /// A breakpoint id that does not exist (never created, or already removed).
    /// Session state: unchanged.
    #[error("no breakpoint with id {0}")]
    NoSuchBreakpoint(u32),

    /// A failure produced on purpose by the test-only fault-injection hook.
    /// Session state: unchanged.
    #[error("injected fault: {0}")]
    Injected(String),

    /// Replay failed for a reason not covered above. Session state: unchanged.
    #[error("replay failed: {0}")]
    Replay(String),
}

/// Convenience alias for results from this crate.
pub type Result<T> = std::result::Result<T, RecordError>;

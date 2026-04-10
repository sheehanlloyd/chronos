//! Semantic classification of why the inferior stopped.
//!
//! The ptrace layer decodes a wait status structurally ([`chronos_ptrace::WaitOutcome`]).
//! This layer refines a `SIGTRAP` stop using `siginfo.si_code` into the debugger's
//! notion of the event: a breakpoint hit, a completed single-step, a hardware
//! breakpoint, or something else. The `si_code` values were observed empirically
//! (spike 2: a `BRK` reports `TRAP_BRKPT`) and are unit-tested here against
//! synthetic values.

use chronos_arch::VirtAddr;
use chronos_ptrace::PtraceEvent;

/// `si_code` for a software breakpoint (`BRK`) trap.
pub const TRAP_BRKPT: i32 = 1;
/// `si_code` for a completed hardware single-step.
pub const TRAP_TRACE: i32 = 2;
/// `si_code` for a hardware breakpoint or watchpoint.
pub const TRAP_HWBKPT: i32 = 4;

/// The kind of `SIGTRAP`, from `si_code`. Pure, unit-tested in isolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrapKind {
    /// A software breakpoint (`BRK`) fired.
    Breakpoint,
    /// A single-step completed.
    SingleStep,
    /// A hardware breakpoint or watchpoint fired.
    HwBreakpoint,
    /// A `SIGTRAP` whose `si_code` matches none of the above.
    Other(i32),
}

/// Classify a `SIGTRAP` from its `si_code`.
pub fn classify_sigtrap(si_code: i32) -> TrapKind {
    match si_code {
        TRAP_BRKPT => TrapKind::Breakpoint,
        TRAP_TRACE => TrapKind::SingleStep,
        TRAP_HWBKPT => TrapKind::HwBreakpoint,
        other => TrapKind::Other(other),
    }
}

/// Why the inferior stopped, at the debugger's level of meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// A software breakpoint at this address was hit. On AArch64 the PC points at
    /// the `BRK`, so this address equals the PC (no off-by-four).
    Breakpoint {
        /// The breakpoint's virtual address (== PC at the stop).
        addr: VirtAddr,
    },
    /// A single instruction step completed; the PC is at the next instruction.
    SingleStep,
    /// A hardware breakpoint/watchpoint fired.
    HwBreakpoint,
    /// Stopped at a syscall entry/exit boundary.
    SyscallStop,
    /// Stopped by a ptrace event (fork/clone/exec/...).
    PtraceEvent {
        /// Which event.
        event: PtraceEvent,
    },
    /// Stopped by delivery of an ordinary signal (not an internal `SIGTRAP`).
    Signal {
        /// The signal number.
        signal: i32,
    },
    /// A `SIGTRAP` that is neither a breakpoint nor a step (e.g. the target's own
    /// `BRK`, or a kernel-generated trap we do not attribute).
    UnknownTrap {
        /// The observed `si_code`.
        si_code: i32,
    },
    /// The inferior exited normally.
    Exited {
        /// Exit code.
        code: i32,
    },
    /// The inferior was terminated by a signal.
    Terminated {
        /// Terminating signal.
        signal: i32,
    },
}

impl StopReason {
    /// Whether this stop means the inferior is gone (exited or terminated).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            StopReason::Exited { .. } | StopReason::Terminated { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigtrap_classification() {
        assert_eq!(classify_sigtrap(TRAP_BRKPT), TrapKind::Breakpoint);
        assert_eq!(classify_sigtrap(TRAP_TRACE), TrapKind::SingleStep);
        assert_eq!(classify_sigtrap(TRAP_HWBKPT), TrapKind::HwBreakpoint);
        assert_eq!(classify_sigtrap(0x42), TrapKind::Other(0x42));
        // SI_KERNEL (0x80) is an x86 int3 quirk; on AArch64 we simply report Other
        // and do not special-case it, matching the spike-2 observation of TRAP_BRKPT.
        assert_eq!(classify_sigtrap(0x80), TrapKind::Other(0x80));
    }

    #[test]
    fn terminal_predicate() {
        assert!(StopReason::Exited { code: 0 }.is_terminal());
        assert!(StopReason::Terminated { signal: 9 }.is_terminal());
        assert!(!StopReason::SingleStep.is_terminal());
        assert!(!StopReason::Breakpoint {
            addr: VirtAddr(0x1000)
        }
        .is_terminal());
    }
}

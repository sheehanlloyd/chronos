//! Single-stepping across a system call.
//!
//! On AArch64 Linux a single-step over an `svc` is reported from the kernel's
//! system-call exit path: `SIGTRAP` with `si_code` `SI_USER` instead of
//! `TRAP_TRACE`, with the step trap still pending (`PSTATE.SS` clear). Asked to
//! step again, the process takes that trap at once, at the same PC, without
//! running an instruction. The functions here recognise the first stop and
//! take the pending trap, so that a step over an `svc` leaves the process
//! exactly as a step over any other instruction does. Live `stepi`, the
//! recorder and replay all use them.

use crate::error::CoreError;
use crate::inferior::{step_tracee, Inferior};
use crate::stop::StopReason;
use chronos_arch::UserRegs;
use chronos_ptrace::Tracee;

/// `si_code` of the trap the kernel raises when a single-stepped system call
/// returns.
pub const SI_USER: i32 = 0;

/// The software-step bit of `PSTATE` as ptrace shows it. While a process is
/// being single-stepped, set means "the next instruction runs and then traps"
/// and clear means "a step trap is pending and is taken before anything runs".
pub const PSTATE_SS: u64 = 1 << 21;

/// A process that can be single-stepped and whose registers can be read.
pub trait Stepped {
    /// The error its operations return.
    type Error;
    /// Single-step once and classify the stop.
    fn step_once(&mut self) -> Result<StopReason, Self::Error>;
    /// The registers at the current stop.
    fn current_regs(&self) -> Result<UserRegs, Self::Error>;
}

impl Stepped for Tracee {
    type Error = CoreError;
    fn step_once(&mut self) -> Result<StopReason, CoreError> {
        step_tracee(self)
    }
    fn current_regs(&self) -> Result<UserRegs, CoreError> {
        Ok(self.get_regs()?)
    }
}

impl Stepped for Inferior {
    type Error = CoreError;
    fn step_once(&mut self) -> Result<StopReason, CoreError> {
        self.raw_step()
    }
    fn current_regs(&self) -> Result<UserRegs, CoreError> {
        self.registers()
    }
}

/// Whether `stop` is how the kernel reports a completed single-step over an
/// `svc`. Only meaningful when the stepped instruction was an `svc`.
pub fn is_svc_step_stop(stop: StopReason) -> bool {
    stop == StopReason::UnknownTrap { si_code: SI_USER }
}

/// What [`take_pending_step_trap`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingTrap {
    /// No trap was pending; the process was left alone.
    NotPending,
    /// The pending trap was taken and no instruction ran.
    Taken,
    /// The extra step ran an instruction: the PC moved.
    Ran,
    /// The extra step ended in some other stop.
    Other(StopReason),
}

/// After a single-step over an `svc` (see [`is_svc_step_stop`]), take the step
/// trap the kernel left pending, so the next step runs the next instruction.
pub fn take_pending_step_trap<T: Stepped>(target: &mut T) -> Result<PendingTrap, T::Error> {
    let before = target.current_regs()?;
    if before.pstate & PSTATE_SS != 0 {
        return Ok(PendingTrap::NotPending);
    }
    Ok(match target.step_once()? {
        StopReason::SingleStep if target.current_regs()?.pc == before.pc => PendingTrap::Taken,
        StopReason::SingleStep => PendingTrap::Ran,
        other => PendingTrap::Other(other),
    })
}

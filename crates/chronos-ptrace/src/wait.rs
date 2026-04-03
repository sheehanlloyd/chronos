//! `waitpid` and structural decoding of a wait status.
//!
//! This layer classifies a stop only as far as the wait status itself allows:
//! exit, termination by signal, a syscall-stop (needs `TRACESYSGOOD`), a
//! ptrace-event stop, or an ordinary signal-delivery stop. Distinguishing a
//! breakpoint `SIGTRAP` from a single-step `SIGTRAP` requires `siginfo.si_code`
//! and is done one layer up in `chronos-core`, which is where the debugger's
//! semantic notion of "why did we stop" lives.

use crate::error::{PtraceError, Result};
use chronos_arch::Pid;
use std::io;

/// The kind of ptrace event carried in the high byte of a stopped status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtraceEvent {
    /// `PTRACE_EVENT_FORK`.
    Fork,
    /// `PTRACE_EVENT_VFORK`.
    Vfork,
    /// `PTRACE_EVENT_CLONE` — how a new thread is detected (and rejected).
    Clone,
    /// `PTRACE_EVENT_EXEC`.
    Exec,
    /// `PTRACE_EVENT_VFORK_DONE`.
    VforkDone,
    /// `PTRACE_EVENT_EXIT`.
    Exit,
    /// `PTRACE_EVENT_SECCOMP`.
    Seccomp,
    /// An event code not in the set above.
    Other(i32),
}

impl PtraceEvent {
    fn from_code(code: i32) -> PtraceEvent {
        match code {
            libc::PTRACE_EVENT_FORK => PtraceEvent::Fork,
            libc::PTRACE_EVENT_VFORK => PtraceEvent::Vfork,
            libc::PTRACE_EVENT_CLONE => PtraceEvent::Clone,
            libc::PTRACE_EVENT_EXEC => PtraceEvent::Exec,
            libc::PTRACE_EVENT_VFORK_DONE => PtraceEvent::VforkDone,
            libc::PTRACE_EVENT_EXIT => PtraceEvent::Exit,
            libc::PTRACE_EVENT_SECCOMP => PtraceEvent::Seccomp,
            other => PtraceEvent::Other(other),
        }
    }
}

/// The decoded outcome of a `waitpid` on a tracee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The tracee called `exit`/`_exit` with this code.
    Exited {
        /// Exit status code.
        code: i32,
    },
    /// The tracee was terminated by a signal.
    Signaled {
        /// Terminating signal number.
        signal: i32,
    },
    /// Stopped at a syscall-entry or -exit boundary (`SIGTRAP | 0x80`), only
    /// distinguishable when `PTRACE_O_TRACESYSGOOD` is set.
    SyscallStop,
    /// Stopped due to a ptrace event (fork/clone/exec/exit/...).
    PtraceEvent {
        /// Which event fired.
        event: PtraceEvent,
    },
    /// An ordinary signal-delivery stop carrying this signal. A plain `SIGTRAP`
    /// here is refined into breakpoint vs single-step by the caller via siginfo.
    Stopped {
        /// The signal that caused the stop.
        signal: i32,
    },
}

/// The raw status word alongside its decoded form, so tracing can show both.
#[derive(Clone, Copy, Debug)]
pub struct WaitResult {
    /// The raw status word from `waitpid`.
    pub raw: i32,
    /// The structural decoding.
    pub outcome: WaitOutcome,
}

/// Block until `pid` changes state, returning the decoded result. `options` is
/// passed through to `waitpid` (e.g. `libc::WNOHANG` for a non-blocking poll,
/// `__WALL` to also wait on clone children).
pub fn wait(pid: Pid, options: libc::c_int) -> Result<Option<WaitResult>> {
    let mut status: libc::c_int = 0;
    // `__WALL` is always included: checkpoints are created with `clone` and an
    // exit-signal of 0 (to avoid a SIGCHLD storm during replay), which makes them
    // "clone children". Without `__WALL`, `waitpid` filters those out by type, and
    // under concurrent load that manifests as a tracee's stop being missed — the
    // source of intermittent replay divergence. `__WALL` is a superset (it also
    // waits on ordinary SIGCHLD children, i.e. the launched target), so it is always
    // safe here. This is the crate's only waitpid call site.
    // SAFETY: waitpid writes the status through the provided pointer; `status` is a
    // live owned int.
    let ret = unsafe { libc::waitpid(pid.as_raw(), &mut status, options | libc::__WALL) };
    if ret == -1 {
        return Err(PtraceError::Wait {
            pid,
            source: io::Error::last_os_error(),
        });
    }
    if ret == 0 {
        // WNOHANG and no state change.
        return Ok(None);
    }
    let outcome = decode(status);
    tracing::debug!(
        target: "chronos::wait",
        pid = pid.as_raw(),
        raw = format_args!("{status:#010x}"),
        ?outcome,
        "waitpid returned"
    );
    Ok(Some(WaitResult {
        raw: status,
        outcome,
    }))
}

/// Decode a raw `waitpid` status word into a [`WaitOutcome`]. Pure, so it is unit
/// tested against synthetic status values.
pub fn decode(status: i32) -> WaitOutcome {
    if libc_wifexited(status) {
        return WaitOutcome::Exited {
            code: libc_wexitstatus(status),
        };
    }
    if libc_wifsignaled(status) {
        return WaitOutcome::Signaled {
            signal: libc_wtermsig(status),
        };
    }
    // Stopped.
    let stopsig = libc_wstopsig(status);
    // Syscall-stop: SIGTRAP with bit 0x80 set (requires TRACESYSGOOD).
    if stopsig == (libc::SIGTRAP | 0x80) {
        return WaitOutcome::SyscallStop;
    }
    // ptrace-event stop: WSTOPSIG is SIGTRAP and the event code lives in bits
    // [23:16] of the status word (status = (event << 16) | (SIGTRAP << 8) | 0x7f).
    let event_code = (status >> 16) & 0xff;
    if stopsig == libc::SIGTRAP && event_code != 0 {
        return WaitOutcome::PtraceEvent {
            event: PtraceEvent::from_code(event_code),
        };
    }
    WaitOutcome::Stopped { signal: stopsig }
}

// The WIF* macros are C macros, not exported by libc as functions; reimplement the
// small bit-twiddling here so decoding is self-contained and testable.
fn libc_wifexited(status: i32) -> bool {
    (status & 0x7f) == 0
}
fn libc_wexitstatus(status: i32) -> i32 {
    (status >> 8) & 0xff
}
fn libc_wifsignaled(status: i32) -> bool {
    // A status is "signalled" when the low 7 bits are a real signal (not 0 and not 0x7f).
    let sig = status & 0x7f;
    sig != 0 && sig != 0x7f
}
fn libc_wtermsig(status: i32) -> i32 {
    status & 0x7f
}
fn libc_wstopsig(status: i32) -> i32 {
    (status >> 8) & 0xff
}

#[cfg(test)]
mod tests {
    use super::*;

    // Status word construction mirrors the kernel encoding used by the WIF* macros.
    fn stopped(sig: i32) -> i32 {
        (sig << 8) | 0x7f
    }
    fn exited(code: i32) -> i32 {
        code << 8
    }
    fn signalled(sig: i32) -> i32 {
        sig
    }
    fn event(sig: i32, ev: i32) -> i32 {
        (ev << 16) | (sig << 8) | 0x7f
    }

    #[test]
    fn decodes_exit_and_signal() {
        assert_eq!(decode(exited(7)), WaitOutcome::Exited { code: 7 });
        assert_eq!(decode(exited(0)), WaitOutcome::Exited { code: 0 });
        assert_eq!(
            decode(signalled(libc::SIGKILL)),
            WaitOutcome::Signaled {
                signal: libc::SIGKILL
            }
        );
    }

    #[test]
    fn decodes_plain_sigtrap_and_syscall_stop() {
        assert_eq!(
            decode(stopped(libc::SIGTRAP)),
            WaitOutcome::Stopped {
                signal: libc::SIGTRAP
            }
        );
        assert_eq!(
            decode(stopped(libc::SIGTRAP | 0x80)),
            WaitOutcome::SyscallStop
        );
    }

    #[test]
    fn decodes_ptrace_events() {
        assert_eq!(
            decode(event(libc::SIGTRAP, libc::PTRACE_EVENT_FORK)),
            WaitOutcome::PtraceEvent {
                event: PtraceEvent::Fork
            }
        );
        assert_eq!(
            decode(event(libc::SIGTRAP, libc::PTRACE_EVENT_EXEC)),
            WaitOutcome::PtraceEvent {
                event: PtraceEvent::Exec
            }
        );
        assert_eq!(
            decode(event(libc::SIGTRAP, libc::PTRACE_EVENT_CLONE)),
            WaitOutcome::PtraceEvent {
                event: PtraceEvent::Clone
            }
        );
    }

    #[test]
    fn ordinary_stop_signals_are_not_events() {
        assert_eq!(
            decode(stopped(libc::SIGSTOP)),
            WaitOutcome::Stopped {
                signal: libc::SIGSTOP
            }
        );
    }
}

//! Error type for the ptrace layer. Errors are values and carry the context a
//! reader needs: which pid, which operation, which address.

use chronos_arch::{Pid, VirtAddr};
use std::io;

/// Failures from interacting with a tracee via `ptrace`, `waitpid`, and the
/// `/proc` filesystem.
#[derive(Debug, thiserror::Error)]
pub enum PtraceError {
    /// A `ptrace` request failed. `op` is the request name; the source is the
    /// OS error from `errno`.
    #[error("ptrace {op} failed for pid {pid} (addr {addr:?}): {source}")]
    Ptrace {
        /// The ptrace request name, e.g. `"PTRACE_CONT"`.
        op: &'static str,
        /// The target pid.
        pid: Pid,
        /// The address argument, if the request took one.
        addr: Option<VirtAddr>,
        /// The underlying OS error.
        source: io::Error,
    },

    /// A register-set transfer moved fewer bytes than the register struct's size,
    /// which means the kernel and Chronos disagree on the layout — always a hard
    /// error.
    #[error("short regset transfer for pid {pid}: kernel moved {got} bytes, expected {want}")]
    ShortRegsetTransfer {
        /// The target pid.
        pid: Pid,
        /// Bytes the kernel actually transferred (from `iov_len`).
        got: usize,
        /// Bytes expected (size of the register struct).
        want: usize,
    },

    /// `fork`/`execvp` while launching a target failed.
    #[error("failed to launch {program:?}: {source}")]
    Launch {
        /// The program path that could not be launched.
        program: String,
        /// The underlying OS error.
        source: io::Error,
    },

    /// A `waitpid` call failed.
    #[error("waitpid failed for pid {pid}: {source}")]
    Wait {
        /// The target pid.
        pid: Pid,
        /// The underlying OS error.
        source: io::Error,
    },

    /// Reading or writing a `/proc/<pid>/...` file failed.
    #[error("proc access {path} for pid {pid} failed: {source}")]
    Proc {
        /// The target pid.
        pid: Pid,
        /// The `/proc` path involved.
        path: String,
        /// The underlying OS error.
        source: io::Error,
    },

    /// A signal sent to the process from outside was reported while an injected
    /// system call was being stepped, and the caller asked for that to be
    /// reported rather than discarded. The process has been put back as it was;
    /// the signal has not been delivered.
    #[error("signal {signal} arrived for pid {pid} during an injected system call")]
    SignalDuringInjection {
        /// The target pid.
        pid: Pid,
        /// The signal that was reported.
        signal: i32,
    },

    /// A partial memory transfer: fewer bytes moved than requested.
    #[error("partial memory transfer for pid {pid} at {addr:?}: moved {got} of {want} bytes")]
    ShortMemTransfer {
        /// The target pid.
        pid: Pid,
        /// The address of the transfer.
        addr: VirtAddr,
        /// Bytes actually moved.
        got: usize,
        /// Bytes requested.
        want: usize,
    },
}

/// Convenience alias for results from this crate.
pub type Result<T> = std::result::Result<T, PtraceError>;

//! Safe wrapper over raw `ptrace` for AArch64 Linux. **All `unsafe` in the
//! debugger itself lives in this crate** (confined further to [`raw`] and the
//! child side of [`Tracee::launch`]); the other debugger crates build on the safe
//! API here. The benchmark tool and the test harness, which are not part of the
//! debugger, make a few direct libc calls of their own.
//!
//! # Responsibilities
//! - Launch a target under `ptrace` with ASLR disabled and stop it at its first
//!   instruction ([`Tracee::launch`]).
//! - Transfer the AArch64 register file via `GETREGSET`/`SETREGSET` with
//!   `NT_PRSTATUS`, checking the transfer length so a layout mismatch is a hard
//!   error, never silent corruption.
//! - Read and write tracee memory, with a deliberate type-level split between data
//!   writes and cache-coherent code writes ([`mem`]).
//! - Drive execution (`continue`, single-step, syscall-step) and decode every
//!   stop structurally ([`wait`]).
//! - Cancel a syscall via the `NT_ARM_SYSTEM_CALL` regset — the mechanism the
//!   replay engine depends on.
//!
//! # Invariants
//! - A [`Tracee`] is always either ptrace-stopped or has exited; methods that
//!   drive it assume it is stopped, as ptrace requires.
//! - Register transfers that move fewer than 272 bytes are rejected.

#![warn(missing_docs)]

pub mod checkpoint;
pub mod error;
pub mod mem;
pub mod raw;
pub mod wait;

pub use checkpoint::{open_file_fds, read_fd_offset, StraySignal};
pub use error::{PtraceError, Result};
pub use wait::{PtraceEvent, WaitOutcome, WaitResult};

use chronos_arch::{InstructionWord, Pid, UserRegs, VirtAddr};
use std::ffi::CString;
use std::mem::size_of;

/// The default `PTRACE_SETOPTIONS` bitmask Chronos applies after the initial stop.
/// `TRACECLONE` is how a multi-threaded target is detected and rejected;
/// `EXITKILL` guarantees the tracee dies with the debugger.
pub const DEFAULT_OPTIONS: libc::c_int = libc::PTRACE_O_EXITKILL
    | libc::PTRACE_O_TRACEEXEC
    | libc::PTRACE_O_TRACESYSGOOD
    | libc::PTRACE_O_TRACECLONE
    | libc::PTRACE_O_TRACEFORK
    | libc::PTRACE_O_TRACEVFORK;

/// Which process group a launched target runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessGroup {
    /// The debugger's own group. The terminal's signals (Ctrl-C, Ctrl-Z, a
    /// resize) reach the target and the target can read the terminal: what a
    /// live, forward-only session wants.
    Inherit,
    /// A new group led by the target. Signals the terminal sends to the
    /// foreground group do not reach the target or anything cloned from it:
    /// what a recording wants, since signals are not recorded.
    Own,
}

/// A handle to a traced process (a launched target or a checkpoint).
///
/// Dropping a tracee that still owns its process kills and reaps it, so a dropped
/// handle never leaks a process. Use [`Tracee::release`] to relinquish ownership
/// (e.g. when a checkpoint's lifecycle is managed elsewhere).
#[derive(Debug)]
pub struct Tracee {
    pid: Pid,
    reap_on_drop: bool,
    exited: bool,
}

impl Tracee {
    /// The tracee's pid.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Adopt an already-stopped process (e.g. a checkpoint child that auto-attached
    /// via `PTRACE_O_TRACEFORK`) as a [`Tracee`]. `reap_on_drop` controls whether
    /// dropping the handle kills and reaps the process.
    pub fn from_stopped(pid: Pid, reap_on_drop: bool) -> Tracee {
        Tracee {
            pid,
            reap_on_drop,
            exited: false,
        }
    }

    /// Relinquish ownership, returning the raw pid and preventing the destructor
    /// from killing it. The caller becomes responsible for the process.
    pub fn release(mut self) -> Pid {
        self.reap_on_drop = false;
        self.pid
    }

    /// Launch `program` with `args` (not including the program name) under ptrace,
    /// in the debugger's process group. See [`Tracee::launch_in`].
    pub fn launch(program: &str, args: &[String]) -> Result<Tracee> {
        Tracee::launch_in(program, args, ProcessGroup::Inherit)
    }

    /// Launch `program` with `args` (not including the program name) under ptrace.
    ///
    /// The child disables ASLR via `personality(ADDR_NO_RANDOMIZE)`, asks to be
    /// killed if the debugger dies (`PR_SET_PDEATHSIG`), moves to its own process
    /// group when `group` says so, calls `PTRACE_TRACEME`, and `execvp`s the
    /// program; the parent waits for the resulting exec stop and applies
    /// [`DEFAULT_OPTIONS`]. On return the tracee is stopped at its entry point.
    ///
    /// The target dies with the debugger whichever group it is in: from the
    /// first stop on through `PTRACE_O_EXITKILL`, and before that through the
    /// parent-death signal.
    pub fn launch_in(program: &str, args: &[String], group: ProcessGroup) -> Result<Tracee> {
        // Build all C strings before forking: after fork the child may only call
        // async-signal-safe functions, so no allocation there.
        let c_program = CString::new(program).map_err(|e| PtraceError::Launch {
            program: program.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, e),
        })?;
        let mut c_args: Vec<CString> = Vec::with_capacity(args.len() + 1);
        c_args.push(c_program.clone());
        for a in args {
            c_args.push(CString::new(a.as_str()).map_err(|e| PtraceError::Launch {
                program: program.to_string(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, e),
            })?);
        }
        let mut argv: Vec<*const libc::c_char> = c_args.iter().map(|c| c.as_ptr()).collect();
        argv.push(std::ptr::null());

        // SAFETY: getpid is a plain system call.
        let debugger = unsafe { libc::getpid() };
        // SAFETY: fork is async-signal-safe; the child branch below calls only
        // async-signal-safe functions (personality, prctl, getppid, setpgid,
        // ptrace, execvp, _exit) and touches only pre-forked, already-allocated
        // data.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(PtraceError::Launch {
                program: program.to_string(),
                source: std::io::Error::last_os_error(),
            });
        }
        if pid == 0 {
            // Child. Nothing here may allocate or unwind.
            // SAFETY: async-signal-safe syscalls on pre-forked data.
            unsafe {
                libc::personality(libc::ADDR_NO_RANDOMIZE as libc::c_ulong);
                // Die with the debugger even before it has set EXITKILL. If the
                // debugger is already gone the signal will never come, so check.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                if libc::getppid() != debugger {
                    libc::_exit(125);
                }
                if group == ProcessGroup::Own && libc::setpgid(0, 0) == -1 {
                    libc::_exit(125);
                }
                if raw::traceme() == -1 {
                    // Never run the program untraced.
                    libc::_exit(126);
                }
                libc::execvp(c_program.as_ptr(), argv.as_ptr());
                // execvp only returns on failure.
                libc::_exit(127);
            }
        }

        // From here the handle owns the child, so every early return kills and
        // reaps it.
        let mut tracee = Tracee {
            pid: Pid(pid),
            reap_on_drop: true,
            exited: false,
        };
        // Wait for the initial stop (the exec SIGTRAP, before options are set).
        match tracee.wait(0)?.map(|r| r.outcome) {
            Some(WaitOutcome::Stopped { .. }) | Some(WaitOutcome::PtraceEvent { .. }) => {}
            other => {
                return Err(PtraceError::Launch {
                    program: program.to_string(),
                    source: std::io::Error::other(format!(
                        "target did not stop at exec: {other:?}"
                    )),
                })
            }
        }
        raw::set_options(tracee.pid, DEFAULT_OPTIONS)?;
        tracing::info!(target: "chronos::launch", pid = tracee.pid.as_raw(), program, "target launched and stopped at entry");
        Ok(tracee)
    }

    /// Fetch the general-purpose register file (`NT_PRSTATUS`). Rejects a short
    /// transfer, which would indicate a struct-layout mismatch.
    pub fn get_regs(&self) -> Result<UserRegs> {
        let mut regs = UserRegs::default();
        let want = size_of::<UserRegs>();
        // SAFETY: buffer is a live, owned UserRegs of exactly `want` bytes, writable.
        let got = unsafe {
            raw::regset(
                "PTRACE_GETREGSET",
                true,
                self.pid,
                raw::NT_PRSTATUS,
                &mut regs as *mut UserRegs as *mut u8,
                want,
            )
        }?;
        if got != want {
            return Err(PtraceError::ShortRegsetTransfer {
                pid: self.pid,
                got,
                want,
            });
        }
        Ok(regs)
    }

    /// Write the general-purpose register file back to the tracee.
    pub fn set_regs(&self, regs: &UserRegs) -> Result<()> {
        let want = size_of::<UserRegs>();
        // SAFETY: buffer is a live, readable UserRegs of exactly `want` bytes; the
        // kernel only reads it for SETREGSET.
        let got = unsafe {
            raw::regset(
                "PTRACE_SETREGSET",
                false,
                self.pid,
                raw::NT_PRSTATUS,
                regs as *const UserRegs as *mut u8,
                want,
            )
        }?;
        if got != want {
            return Err(PtraceError::ShortRegsetTransfer {
                pid: self.pid,
                got,
                want,
            });
        }
        Ok(())
    }

    /// Read `len` bytes of tracee memory at `addr`.
    pub fn read_mem(&self, addr: VirtAddr, len: usize) -> Result<Vec<u8>> {
        mem::read_mem(self.pid, addr, len)
    }

    /// Write bytes to a tracee **data** page. Never use for code (see [`Self::write_code`]).
    pub fn write_data(&self, addr: VirtAddr, data: &[u8]) -> Result<()> {
        mem::write_data(self.pid, addr, data)
    }

    /// Read the 4-byte instruction word at `addr`.
    pub fn read_instruction(&self, addr: VirtAddr) -> Result<InstructionWord> {
        mem::read_instruction(self.pid, addr)
    }

    /// Write one 4-byte instruction word at `addr` via the cache-coherent
    /// `PTRACE_POKETEXT` path. This is the only correct way to patch code.
    pub fn write_code(&self, addr: VirtAddr, insn: InstructionWord) -> Result<()> {
        mem::write_code(self.pid, addr, insn)
    }

    /// `PTRACE_CONT`, optionally delivering `signal` (0 for none).
    pub fn cont(&self, signal: i32) -> Result<()> {
        raw::control(
            "PTRACE_CONT",
            libc::PTRACE_CONT as libc::c_uint,
            self.pid,
            signal,
        )
    }

    /// `PTRACE_SINGLESTEP`, optionally delivering `signal` (0 for none).
    pub fn single_step(&self, signal: i32) -> Result<()> {
        raw::control(
            "PTRACE_SINGLESTEP",
            libc::PTRACE_SINGLESTEP as libc::c_uint,
            self.pid,
            signal,
        )
    }

    /// `PTRACE_SYSCALL`: resume until the next syscall entry or exit.
    pub fn syscall_step(&self, signal: i32) -> Result<()> {
        raw::control(
            "PTRACE_SYSCALL",
            libc::PTRACE_SYSCALL as libc::c_uint,
            self.pid,
            signal,
        )
    }

    /// Override `PTRACE_SETOPTIONS`.
    pub fn set_options(&self, options: libc::c_int) -> Result<()> {
        raw::set_options(self.pid, options)
    }

    /// The `siginfo_t` for the current stop.
    pub fn siginfo(&self) -> Result<libc::siginfo_t> {
        raw::get_siginfo(self.pid)
    }

    /// The message associated with the current ptrace event (e.g. a new child pid).
    pub fn event_msg(&self) -> Result<u64> {
        raw::get_eventmsg(self.pid)
    }

    /// Cancel the syscall at the current syscall-entry stop by writing `-1` to the
    /// `NT_ARM_SYSTEM_CALL` regset. The kernel then performs no syscall; the caller
    /// must set `x0` to the intended return value at the exit stop.
    pub fn cancel_syscall(&self) -> Result<()> {
        self.set_syscall_nr(-1)
    }

    /// Set the syscall number via the `NT_ARM_SYSTEM_CALL` regset. `-1` cancels.
    pub fn set_syscall_nr(&self, nr: i32) -> Result<()> {
        let mut val = nr;
        // SAFETY: buffer is a live, readable int of the exact size this regset
        // expects (a single int); the kernel only reads it for SETREGSET.
        let got = unsafe {
            raw::regset(
                "PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL)",
                false,
                self.pid,
                raw::NT_ARM_SYSTEM_CALL,
                &mut val as *mut i32 as *mut u8,
                size_of::<i32>(),
            )
        }?;
        if got != size_of::<i32>() {
            return Err(PtraceError::ShortRegsetTransfer {
                pid: self.pid,
                got,
                want: size_of::<i32>(),
            });
        }
        Ok(())
    }

    /// Block until the tracee changes state. `options` is passed to `waitpid`.
    /// Records exit so the destructor does not try to reap an already-gone process.
    pub fn wait(&mut self, options: libc::c_int) -> Result<Option<WaitResult>> {
        let r = wait::wait(self.pid, options)?;
        if let Some(WaitResult {
            outcome: WaitOutcome::Exited { .. } | WaitOutcome::Signaled { .. },
            ..
        }) = r
        {
            self.exited = true;
        }
        Ok(r)
    }

    /// Kill the tracee with `SIGKILL` and reap it. Safe to call on an
    /// already-exited tracee, where it does nothing.
    pub fn kill(&mut self) -> Result<()> {
        if self.exited {
            return Ok(());
        }
        kill_and_reap(self.pid);
        self.exited = true;
        Ok(())
    }
}

impl Drop for Tracee {
    fn drop(&mut self) {
        if self.reap_on_drop && !self.exited {
            kill_and_reap(self.pid);
        }
    }
}

/// Kill a process this debugger traces (or parents) with `SIGKILL` and wait until
/// it is actually gone.
///
/// The wait loops because a traced process can report one more stop before the
/// kill takes effect; only an exit/termination status (or the kernel saying there
/// is nothing left to wait for) ends it. `__WALL` makes the wait match clone
/// children regardless of their exit signal. Failures are ignored: this is
/// teardown, and the only outcome that matters is that the pid no longer exists.
pub fn kill_and_reap(pid: Pid) {
    // SAFETY: kill is a plain syscall on a pid this debugger owns.
    unsafe { libc::kill(pid.as_raw(), libc::SIGKILL) };
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid writes the status through the pointer; `status` is a live
        // owned int.
        let ret = unsafe { libc::waitpid(pid.as_raw(), &mut status, libc::__WALL) };
        if ret == -1 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if matches!(
            wait::decode(status),
            WaitOutcome::Exited { .. } | WaitOutcome::Signaled { .. }
        ) {
            break;
        }
    }
}

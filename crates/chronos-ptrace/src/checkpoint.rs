//! Syscall injection: checkpoint creation via `clone`, and general syscall
//! injection.
//!
//! There is no `fork` syscall on AArch64, so Chronos injects a `clone` into the
//! target itself: patch an `SVC #0` at the current PC, set `x8`/`x0..` for the
//! syscall, single-step it, read the result, then restore the saved registers and
//! instruction word. The clone child is a copy-on-write snapshot that
//! `PTRACE_O_TRACECLONE` auto-attaches and leaves stopped — a ready checkpoint.
//! This sequence was proven in spike 5.
//!
//! A signal sent to the process from outside can show up while the injected
//! instruction is being stepped. It has nothing to do with the injection, so
//! the caller says what to do with it ([`StraySignal`]): discard it and carry
//! on, or stop and report it.

use crate::error::{PtraceError, Result};
use crate::wait::{PtraceEvent, WaitOutcome};
use crate::Tracee;
use chronos_arch::{InstructionWord, Pid, UserRegs, VirtAddr, SVC_WORD};
use std::cell::Cell;

/// `SYS_clone` on AArch64.
const SYS_CLONE: u64 = 220;
/// `CLONE_PARENT`: the new process becomes a child of the caller's parent rather
/// than of the caller.
const CLONE_PARENT: u64 = 0x0000_8000;
/// Clone flags for a checkpoint: `CLONE_PARENT` with a zero exit signal.
///
/// `CLONE_PARENT` makes every snapshot a direct child of the debugger (the
/// launched target's parent), not of the process it was cloned from. That matters
/// for cleanup: a process whose real parent is a stopped tracee can be reaped by
/// the debugger only as its tracer, after which the kernel hands the corpse back
/// to the real parent, where it stays a zombie until that parent dies. With
/// `CLONE_PARENT` the debugger is both tracer and parent, so one `waitpid` removes
/// the process completely, and its death never signals another tracee.
///
/// The zero exit-signal byte makes the kernel report `PTRACE_EVENT_CLONE`, and
/// `PTRACE_O_TRACECLONE` auto-attaches the child.
const CLONE_FLAGS: u64 = CLONE_PARENT;

/// The most stops other than the completed step that one injection (or the
/// adoption of one snapshot) works through before giving up. Each pending
/// signal costs one stop, so this is far more than a process ever has queued.
const MAX_EXTRA_STOPS: u32 = 256;

/// What an injection does with a signal that was sent to the process from
/// outside and is reported while the injected instruction is being stepped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StraySignal {
    /// Discard the signal and step again. For processes the engine holds for
    /// its own use (checkpoints, replay processes): nothing they run is meant to
    /// see a signal.
    Discard,
    /// Stop the injection, restore the process and return
    /// [`PtraceError::SignalDuringInjection`]. For a target whose signals the
    /// caller has to account for.
    Report,
}

thread_local! {
    static FAIL_NEXT_EVENT_MSG: Cell<bool> = const { Cell::new(false) };
}

/// Make the next read of a clone event's message on this thread fail, as if the
/// kernel had refused it. Test-only: it lets a test check that a snapshot whose
/// pid could not be read is still killed and reaped.
#[doc(hidden)]
pub fn fail_next_event_msg() {
    FAIL_NEXT_EVENT_MSG.with(|f| f.set(true));
}

impl Tracee {
    /// Create a checkpoint of this (stopped) tracee by injecting a `clone`.
    ///
    /// Returns the child pid. The child is ptrace-stopped, attached to us, a direct
    /// child of the debugger, and has had its registers and the instruction word at
    /// PC restored to this tracee's saved state, so it is a snapshot at the same
    /// execution point (not a process sitting at the injected `clone`). The caller
    /// adopts it (e.g. via [`Tracee::from_stopped`]) and owns its lifetime. This
    /// tracee is also restored, so it continues exactly as before.
    ///
    /// On any failure the half-made child (if one exists) is killed and reaped
    /// before the error is returned, and this tracee's registers and code are put
    /// back as far as the kernel still allows.
    ///
    /// `on_signal` says what happens to a signal sent to this tracee from
    /// outside that is reported during the injection. A signal that reaches the
    /// new child before it is adopted is always discarded.
    ///
    /// The caller must ensure no software breakpoints (`BRK`) are present in the
    /// tracee's memory at checkpoint time, so the forked snapshot has clean code.
    pub fn checkpoint(&mut self, on_signal: StraySignal) -> Result<Pid> {
        let (child, _ret) =
            self.inject(SYS_CLONE, [CLONE_FLAGS, 0, 0, 0, 0, 0], true, on_signal)?;
        child.ok_or_else(|| self.inject_error("clone-checkpoint", "clone produced no child"))
    }

    /// Inject a syscall into the stopped tracee at its current PC and return its
    /// result (`x0`). Registers and the PC instruction are restored afterward.
    pub fn inject_syscall(
        &mut self,
        nr: u64,
        args: [u64; 6],
        on_signal: StraySignal,
    ) -> Result<i64> {
        let (_child, ret) = self.inject(nr, args, false, on_signal)?;
        Ok(ret)
    }

    fn inject_error(&self, op: &'static str, detail: impl Into<String>) -> PtraceError {
        PtraceError::Ptrace {
            op,
            pid: self.pid(),
            addr: None,
            source: std::io::Error::other(detail.into()),
        }
    }

    /// Core injection sequence. If `expect_fork`, the clone event is awaited and
    /// the new child's pid returned alongside `x0`.
    fn inject(
        &mut self,
        nr: u64,
        args: [u64; 6],
        expect_fork: bool,
        on_signal: StraySignal,
    ) -> Result<(Option<Pid>, i64)> {
        let saved = self.get_regs()?;
        let pc = VirtAddr(saved.pc);
        let original = self.read_instruction(pc)?;

        // Patch SVC #0 at PC (cache-coherent code write) and set up the syscall.
        self.write_code(pc, InstructionWord(SVC_WORD))?;
        let mut work = saved;
        work.regs[8] = nr;
        work.regs[..6].copy_from_slice(&args);

        let mut child = None;
        let ret = self
            .set_regs(&work)
            .and_then(|()| self.step_injected_svc(saved.pc, expect_fork, on_signal, &mut child))
            .map(|after| after.regs[0] as i64);

        // Put the original instruction word and registers back in this tracee
        // whether or not the injection worked.
        let restored = self
            .write_code(pc, original)
            .and_then(|()| self.set_regs(&saved));

        // If a snapshot child was produced, make it a copy at the saved point:
        // consume its initial stop, restore the registers the clone overwrote and
        // the instruction word the injection patched, and set ptrace options (so it
        // can itself be cloned during replay).
        let outcome = match (ret, restored) {
            (Ok(ret), Ok(())) => match child {
                Some(cpid) => adopt_snapshot(cpid, &saved, pc, original).map(|()| ret),
                None => Ok(ret),
            },
            (Err(e), _) | (_, Err(e)) => Err(e),
        };
        match outcome {
            Ok(ret) => Ok((child, ret)),
            Err(e) => {
                if let Some(cpid) = child {
                    crate::kill_and_reap(cpid);
                }
                Err(e)
            }
        }
    }

    /// Single-step the patched `SVC` at `svc_pc` to completion and return the
    /// registers after it. A completed step shows up as a `SIGTRAP` stop with the
    /// PC past the `SVC`; when a clone is expected, one clone/fork event comes
    /// first.
    ///
    /// Two kinds of stop can come before that and are stepped through: a signal
    /// sent from outside (handled as `on_signal` says), and a `SIGTRAP` with the
    /// PC still on the `SVC`, which is what the kernel reports when a signal
    /// arrived just as the system call was entered and made it restart. Any
    /// other stop means the injection did not run cleanly and is an error.
    ///
    /// `child` is set as soon as the new process is known, also when this
    /// returns an error, so the caller can kill it.
    fn step_injected_svc(
        &mut self,
        svc_pc: u64,
        expect_fork: bool,
        on_signal: StraySignal,
        child: &mut Option<Pid>,
    ) -> Result<UserRegs> {
        // Set when a clone happened but its event message could not be read.
        let mut unread_child: Option<PtraceError> = None;
        let mut extra_stops = 0;
        self.single_step(0)?;
        loop {
            let res = self
                .wait(0)?
                .ok_or_else(|| self.inject_error("inject-wait", "no state change"))?;
            match res.outcome {
                WaitOutcome::PtraceEvent {
                    event: PtraceEvent::Fork | PtraceEvent::Vfork | PtraceEvent::Clone,
                } if expect_fork && child.is_none() && unread_child.is_none() => {
                    let msg = if FAIL_NEXT_EVENT_MSG.with(|f| f.replace(false)) {
                        Err(self.inject_error("PTRACE_GETEVENTMSG", "injected fault"))
                    } else {
                        self.event_msg()
                    };
                    match msg {
                        Ok(pid) => *child = Some(Pid(pid as i32)),
                        // The child exists all the same. Finish the step: the
                        // system call's result is the child's pid.
                        Err(e) => unread_child = Some(e),
                    }
                    self.single_step(0)?;
                    continue;
                }
                WaitOutcome::Stopped { signal } if signal == libc::SIGTRAP => {
                    let regs = self.get_regs()?;
                    if regs.pc != svc_pc {
                        return match unread_child {
                            None => Ok(regs),
                            Some(e) => {
                                if let Ok(pid @ 1..) = i32::try_from(regs.regs[0]) {
                                    *child = Some(Pid(pid));
                                }
                                Err(e)
                            }
                        };
                    }
                }
                WaitOutcome::Stopped { signal } => {
                    if on_signal == StraySignal::Report {
                        return Err(PtraceError::SignalDuringInjection {
                            pid: self.pid(),
                            signal,
                        });
                    }
                    tracing::debug!(
                        target: "chronos::checkpoint",
                        pid = self.pid().as_raw(),
                        signal,
                        "discarding a signal sent to a held process"
                    );
                }
                other => {
                    return Err(self.inject_error(
                        "inject-unexpected",
                        format!("injected syscall did not complete as a single step: {other:?}"),
                    ))
                }
            }
            // The system call has not run yet: step again, delivering nothing.
            extra_stops += 1;
            if extra_stops > MAX_EXTRA_STOPS {
                return Err(self.inject_error(
                    "inject-unexpected",
                    format!("injected syscall still not complete after {MAX_EXTRA_STOPS} stops"),
                ));
            }
            self.single_step(0)?;
        }
    }
}

/// Turn a freshly cloned child into a usable snapshot. The child's first stop is
/// the `SIGSTOP` the kernel queues for an auto-attached process; a signal sent
/// to it from outside can be reported ahead of that and is discarded.
fn adopt_snapshot(
    cpid: Pid,
    saved: &chronos_arch::UserRegs,
    pc: VirtAddr,
    original: InstructionWord,
) -> Result<()> {
    let mut c = Tracee::from_stopped(cpid, false);
    for _ in 0..MAX_EXTRA_STOPS {
        match c.wait(0)?.map(|r| r.outcome) {
            Some(WaitOutcome::Stopped { signal }) if signal == libc::SIGSTOP => {
                c.set_options(crate::DEFAULT_OPTIONS)?;
                c.set_regs(saved)?;
                c.write_code(pc, original)?;
                return Ok(());
            }
            // The initial stop is still queued, so the child stops again before
            // it runs anything.
            Some(WaitOutcome::Stopped { signal }) if signal != libc::SIGTRAP => c.cont(0)?,
            other => {
                return Err(PtraceError::Ptrace {
                    op: "clone-checkpoint",
                    pid: cpid,
                    addr: None,
                    source: std::io::Error::other(format!(
                        "snapshot child did not report its initial stop: {other:?}"
                    )),
                })
            }
        }
    }
    Err(PtraceError::Ptrace {
        op: "clone-checkpoint",
        pid: cpid,
        addr: None,
        source: std::io::Error::other("snapshot child never reported its initial stop"),
    })
}

/// Read a file descriptor's current offset from `/proc/<pid>/fdinfo/<fd>`.
pub fn read_fd_offset(pid: Pid, fd: i32) -> Result<u64> {
    let path = format!("/proc/{}/fdinfo/{}", pid.as_raw(), fd);
    let text = std::fs::read_to_string(&path).map_err(|source| PtraceError::Proc {
        pid,
        path: path.clone(),
        source,
    })?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("pos:") {
            if let Ok(v) = rest.trim().parse::<u64>() {
                return Ok(v);
            }
        }
    }
    Err(PtraceError::Proc {
        pid,
        path,
        source: std::io::Error::other("no pos: field in fdinfo"),
    })
}

/// The open file descriptors of a process that back real files, as `(fd, path)`.
pub fn open_file_fds(pid: Pid) -> Result<Vec<(i32, String)>> {
    let dir = format!("/proc/{}/fd", pid.as_raw());
    let mut out = Vec::new();
    let entries = std::fs::read_dir(&dir).map_err(|source| PtraceError::Proc {
        pid,
        path: dir.clone(),
        source,
    })?;
    for entry in entries.flatten() {
        if let Ok(fd) = entry.file_name().to_string_lossy().parse::<i32>() {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                let t = target.to_string_lossy().into_owned();
                // Only real files (skip pipes, sockets, /dev, the tty).
                if t.starts_with('/') && !t.starts_with("/dev") && !t.contains("(deleted)") {
                    out.push((fd, t));
                }
            }
        }
    }
    Ok(out)
}

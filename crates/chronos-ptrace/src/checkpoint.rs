//! Syscall injection: checkpoint creation via `clone`, and general syscall
//! injection (used to re-seek file descriptors on a restored checkpoint).
//!
//! There is no `fork` syscall on AArch64, so Chronos injects a `clone` into the
//! target itself: patch an `SVC #0` at the current PC, set `x8`/`x0..` for the
//! syscall, single-step it, read the result, then restore the saved registers and
//! instruction word. The clone child is a copy-on-write snapshot that
//! `PTRACE_O_TRACEFORK` auto-attaches and leaves stopped — a ready checkpoint.
//! This sequence was proven in spike 5.

use crate::error::{PtraceError, Result};
use crate::wait::{PtraceEvent, WaitOutcome};
use crate::Tracee;
use chronos_arch::{InstructionWord, Pid, VirtAddr, SVC_WORD};

/// `SYS_clone` on AArch64.
const SYS_CLONE: u64 = 220;
/// Clone flags/exit-signal. We pass **0** (no exit signal) rather than `SIGCHLD`:
/// the snapshot is still a copy-on-write child, but its death does not raise
/// `SIGCHLD` on the parent checkpoint. That matters during replay, where many
/// short-lived replay processes are forked from a checkpoint and reaped — a
/// pending `SIGCHLD` would otherwise interrupt the next injection's single-step.
/// With a zero exit signal the kernel reports `PTRACE_EVENT_CLONE` (handled the
/// same as a fork event here) and `PTRACE_O_TRACECLONE` auto-attaches the child.
const CLONE_FLAGS: u64 = 0;

impl Tracee {
    /// Create a checkpoint of this (stopped) tracee by injecting a `clone`.
    ///
    /// Returns the child pid. The child is ptrace-stopped, attached to us, and — key
    /// point — has had its registers and the instruction word at PC restored to this
    /// tracee's saved state, so it is an exact snapshot at the same execution point
    /// (not a process sitting at the injected `clone`). The caller adopts it (e.g.
    /// via [`Tracee::from_stopped`]) and manages its lifetime. This tracee is also
    /// restored, so it continues exactly as before.
    ///
    /// The caller must ensure no software breakpoints (`BRK`) are present in the
    /// tracee's memory at checkpoint time, so the forked snapshot has clean code.
    pub fn checkpoint(&mut self) -> Result<Pid> {
        let (child, _ret) = self.inject(SYS_CLONE, [CLONE_FLAGS, 0, 0, 0, 0, 0], true)?;
        child.ok_or_else(|| PtraceError::Ptrace {
            op: "clone-checkpoint",
            pid: self.pid(),
            addr: None,
            source: std::io::Error::other("clone produced no child"),
        })
    }

    /// Inject a syscall into the stopped tracee at its current PC and return its
    /// result (`x0`). Registers and the PC instruction are restored afterward.
    pub fn inject_syscall(&mut self, nr: u64, args: [u64; 6]) -> Result<i64> {
        let (_child, ret) = self.inject(nr, args, false)?;
        Ok(ret)
    }

    /// Core injection sequence. If `expect_fork`, a `PTRACE_EVENT_FORK` is awaited
    /// and the new child's pid returned alongside `x0`.
    fn inject(&mut self, nr: u64, args: [u64; 6], expect_fork: bool) -> Result<(Option<Pid>, i64)> {
        let saved = self.get_regs()?;
        let pc = VirtAddr(saved.pc);
        let original = self.read_instruction(pc)?;

        // Patch SVC #0 at PC (cache-coherent code write) and set up the syscall.
        self.write_code(pc, InstructionWord(SVC_WORD))?;
        let mut work = saved;
        work.regs[8] = nr;
        work.regs[0] = args[0];
        work.regs[1] = args[1];
        work.regs[2] = args[2];
        work.regs[3] = args[3];
        work.regs[4] = args[4];
        work.regs[5] = args[5];
        self.set_regs(&work)?;

        // Single-step the SVC; if a fork is expected, capture the child pid from the
        // fork event, then wait for the step to complete.
        let mut child = None;
        self.single_step(0)?;
        loop {
            let res = self.wait(0)?.ok_or_else(|| PtraceError::Ptrace {
                op: "inject-wait",
                pid: self.pid(),
                addr: None,
                source: std::io::Error::other("no state change during injection"),
            })?;
            match res.outcome {
                WaitOutcome::PtraceEvent {
                    event: PtraceEvent::Fork | PtraceEvent::Vfork | PtraceEvent::Clone,
                } if expect_fork && child.is_none() => {
                    child = Some(Pid(self.event_msg()? as i32));
                    self.single_step(0)?;
                }
                WaitOutcome::Stopped { .. } | WaitOutcome::SyscallStop => break,
                WaitOutcome::PtraceEvent { .. } => {
                    self.single_step(0)?;
                }
                other => {
                    return Err(PtraceError::Ptrace {
                        op: "inject-unexpected",
                        pid: self.pid(),
                        addr: None,
                        source: std::io::Error::other(format!("{other:?}")),
                    })
                }
            }
        }

        let after = self.get_regs()?;
        let ret = after.regs[0] as i64;

        // Restore the original instruction word and registers in this tracee.
        self.write_code(pc, original)?;
        self.set_regs(&saved)?;

        // If a snapshot child was produced, make it an exact copy at the saved
        // point: consume its initial stop, restore the registers the clone
        // overwrote and the instruction word the injection patched, and set ptrace
        // options (so it can itself be re-forked during replay).
        if let Some(cpid) = child {
            let mut c = Tracee::from_stopped(cpid, false);
            c.wait(0)?;
            c.set_options(crate::DEFAULT_OPTIONS)?;
            c.set_regs(&saved)?;
            c.write_code(pc, original)?;
            let _ = c.release();
        }
        Ok((child, ret))
    }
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

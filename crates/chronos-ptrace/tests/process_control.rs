//! Launch a real target, read the full AArch64 register file at the
//! entry stop, assert the PC lies inside an executable mapping, and run to exit.
//! Also: the process group a target is launched in, and what a checkpoint does
//! with a signal from outside and with a snapshot whose pid it could not read.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_arch::{Pid, UserRegs, VirtAddr};
use chronos_ptrace::{ProcessGroup, PtraceError, StraySignal, Tracee, WaitOutcome};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

/// Held by every test, so a test that counts child processes sees only its own.
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// The pids of this process's direct children, zombies included, in order.
fn children() -> Vec<i32> {
    let me = std::process::id() as i32;
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...`; comm may contain spaces and parentheses.
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let ppid = stat[close + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<i32>().ok());
        if ppid == Some(me) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

/// The registers of a stopped process, without the single-step bit of PSTATE,
/// which says whether the process was last resumed by a step and is not part
/// of the program's state.
fn program_regs(tracee: &Tracee) -> UserRegs {
    let mut regs = tracee.get_regs().unwrap();
    regs.pstate &= !(1 << 21);
    regs
}

fn send(pid: Pid, signal: i32) {
    // SAFETY: kill is a plain system call on a process this test launched.
    unsafe { libc::kill(pid.as_raw(), signal) };
}

fn example(name: &str) -> PathBuf {
    // crate dir is crates/chronos-ptrace; examples live at the workspace root.
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p
}

/// Executable virtual-address ranges from /proc/<pid>/maps.
fn executable_ranges(pid: Pid) -> Vec<(u64, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{}/maps", pid.as_raw())).unwrap();
    let mut ranges = Vec::new();
    for line in text.lines() {
        // "aaaa-bbbb r-xp ..."
        let mut parts = line.split_whitespace();
        let (Some(range), Some(perms)) = (parts.next(), parts.next()) else {
            continue;
        };
        if perms.as_bytes().get(2) == Some(&b'x') {
            if let Some((lo, hi)) = range.split_once('-') {
                if let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo, 16), u64::from_str_radix(hi, 16))
                {
                    ranges.push((lo, hi));
                }
            }
        }
    }
    ranges
}

fn in_executable(pid: Pid, addr: VirtAddr) -> bool {
    executable_ranges(pid)
        .iter()
        .any(|&(lo, hi)| addr.raw() >= lo && addr.raw() < hi)
}

#[test]
fn launch_read_registers_and_run_to_exit() {
    let _guard = serial();
    let bin = example("hello");
    assert!(bin.exists(), "build examples first: {}", bin.display());

    let mut tracee = Tracee::launch(bin.to_str().unwrap(), &[]).expect("launch");

    // Full register file transfers (a short transfer would have errored in get_regs).
    let regs = tracee.get_regs().expect("get_regs");
    assert_eq!(regs.regs.len(), 31, "all 31 GPRs present");

    // The entry-stop PC must lie within an executable mapping.
    let pc = VirtAddr(regs.pc);
    assert!(
        in_executable(tracee.pid(), pc),
        "entry PC {pc} not in any executable mapping of pid {}",
        tracee.pid()
    );
    // SP should be a plausible userspace stack address (non-zero, high half).
    assert!(regs.sp != 0, "SP is zero at entry");

    // Register round-trip: reading PC, writing it back unchanged, re-reading.
    tracee.set_regs(&regs).expect("set_regs");
    let regs2 = tracee.get_regs().expect("get_regs 2");
    assert_eq!(regs.pc, regs2.pc);

    // Run to completion and collect the exit code.
    tracee.cont(0).expect("cont");
    let mut exit_code = None;
    for _ in 0..64 {
        match tracee.wait(0).expect("wait") {
            Some(res) => match res.outcome {
                WaitOutcome::Exited { code } => {
                    exit_code = Some(code);
                    break;
                }
                WaitOutcome::Signaled { signal } => panic!("target killed by signal {signal}"),
                // Any intermediate stop (e.g. a signal): continue it.
                _ => tracee.cont(0).expect("cont resume"),
            },
            None => break,
        }
    }
    assert_eq!(exit_code, Some(0), "hello should exit 0");
}

#[test]
fn short_lived_targets_do_not_leak() {
    let _guard = serial();
    // Launch and drop without running to exit: the destructor must reap it.
    let bin = example("hello");
    let pid = {
        let tracee = Tracee::launch(bin.to_str().unwrap(), &[]).expect("launch");
        tracee.pid()
    }; // dropped here -> killed and reaped

    // After reaping, /proc/<pid> should be gone (or a different process). Give the
    // kernel a moment; poll briefly.
    let mut gone = false;
    for _ in 0..100 {
        if !PathBuf::from(format!("/proc/{}", pid.as_raw())).exists() {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(gone, "pid {pid} leaked after Tracee drop");
}

#[test]
fn a_target_is_launched_in_the_group_that_was_asked_for() {
    let _guard = serial();
    let bin = example("hello");
    // SAFETY: getpgid and getpgrp are plain system calls.
    let group_of = |pid: Pid| unsafe { libc::getpgid(pid.as_raw()) };
    let mine = unsafe { libc::getpgrp() };

    let inherit = Tracee::launch(bin.to_str().unwrap(), &[]).expect("launch");
    assert_eq!(group_of(inherit.pid()), mine);

    let mut own = Tracee::launch_in(bin.to_str().unwrap(), &[], ProcessGroup::Own).expect("launch");
    assert_eq!(group_of(own.pid()), own.pid().as_raw());
    // A checkpoint stays in the group of the process it was cloned from.
    let snapshot = Tracee::from_stopped(own.checkpoint(StraySignal::Discard).unwrap(), true);
    assert_eq!(group_of(snapshot.pid()), own.pid().as_raw());

    drop((inherit, own, snapshot));
    assert_eq!(children(), Vec::<i32>::new());
}

#[test]
fn a_signal_from_outside_during_a_checkpoint_is_discarded_or_reported() {
    let _guard = serial();
    let bin = example("hello");
    let mut tracee = Tracee::launch(bin.to_str().unwrap(), &[]).expect("launch");
    let before = program_regs(&tracee);
    let word = tracee.read_instruction(VirtAddr(before.pc)).unwrap();

    // Reported: no snapshot is made and the process is as it was.
    send(tracee.pid(), libc::SIGWINCH);
    match tracee.checkpoint(StraySignal::Report) {
        Err(PtraceError::SignalDuringInjection { pid, signal }) => {
            assert_eq!((pid, signal), (tracee.pid(), libc::SIGWINCH));
        }
        other => panic!("expected the signal to be reported, got {other:?}"),
    }
    assert_eq!(children(), vec![tracee.pid().as_raw()]);
    assert_eq!(program_regs(&tracee), before);
    assert_eq!(tracee.read_instruction(VirtAddr(before.pc)).unwrap(), word);

    // Discarded: each pending signal costs one extra stop, then the snapshot
    // is made and is a copy of the process.
    for signal in [libc::SIGWINCH, libc::SIGINT, libc::SIGTSTP, libc::SIGUSR1] {
        send(tracee.pid(), signal);
    }
    let snapshot = Tracee::from_stopped(
        tracee.checkpoint(StraySignal::Discard).expect("checkpoint"),
        true,
    );
    assert_eq!(program_regs(&snapshot), before);
    assert_eq!(program_regs(&tracee), before);
    assert_eq!(
        snapshot.read_instruction(VirtAddr(before.pc)).unwrap(),
        word
    );
    // Nothing is left pending: the next checkpoint needs no policy at all.
    let second = Tracee::from_stopped(tracee.checkpoint(StraySignal::Report).unwrap(), true);

    drop((tracee, snapshot, second));
    assert_eq!(children(), Vec::<i32>::new());
}

#[test]
fn a_snapshot_whose_pid_cannot_be_read_is_killed_and_reaped() {
    let _guard = serial();
    let bin = example("hello");
    let mut tracee = Tracee::launch(bin.to_str().unwrap(), &[]).expect("launch");
    let before = program_regs(&tracee);

    chronos_ptrace::checkpoint::fail_next_event_msg();
    let failed = tracee.checkpoint(StraySignal::Discard);
    assert!(failed.is_err(), "the checkpoint must fail, got {failed:?}");
    // The clone ran, so a child existed; it is gone, zombie included.
    assert_eq!(children(), vec![tracee.pid().as_raw()]);
    assert_eq!(program_regs(&tracee), before);

    // The process is still usable.
    let snapshot = Tracee::from_stopped(tracee.checkpoint(StraySignal::Discard).unwrap(), true);
    assert_eq!(program_regs(&snapshot), before);
    drop((tracee, snapshot));
    assert_eq!(children(), Vec::<i32>::new());
}

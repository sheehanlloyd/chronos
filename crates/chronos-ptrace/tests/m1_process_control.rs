//! M1 acceptance: launch a real target, read the full AArch64 register file at the
//! entry stop, assert the PC lies inside an executable mapping, and run to exit.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_arch::{Pid, VirtAddr};
use chronos_ptrace::{Tracee, WaitOutcome};
use std::path::PathBuf;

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

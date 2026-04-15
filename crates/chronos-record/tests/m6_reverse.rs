//! M6 acceptance: reverse execution and replay fidelity against the examples.
//!
//! Recording is bounded to each program's own code (stopping at the final
//! `printf`) so the run does not single-step through libc teardown; all the
//! interesting state — the loop, the use-after-free writes, the timer read — is
//! computed before that point.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_record::Recorder;
use std::path::PathBuf;

fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

#[test]
fn loop_counter_reverse_step_decreases_counter() {
    // Record loop_counter up to the printf, then reverse-step through the loop,
    // reading `counter`. It must be non-increasing going backward and drop well
    // below the final 4950.
    let mut rec = Recorder::record_until(&example("loop_counter"), &[], "loop_counter.c", 10)
        .expect("record");
    assert!(
        rec.total_steps() > 200,
        "recorded {} steps",
        rec.total_steps()
    );

    let mut prev: Option<i64> = None;
    let mut readings = 0;
    let mut min_seen = i64::MAX;
    for _ in 0..100 {
        rec.reverse_step().expect("reverse_step");
        if let Ok(s) = rec.print("counter") {
            if let Ok(v) = s.trim().parse::<i64>() {
                if let Some(p) = prev {
                    assert!(
                        v <= p,
                        "counter must not increase going backward: {v} > {p}"
                    );
                }
                prev = Some(v);
                min_seen = min_seen.min(v);
                readings += 1;
            }
        }
        if rec.current_step() == 0 {
            break;
        }
    }
    assert!(readings > 20, "got {readings} counter readings");
    // 100 reverse-steps walk ~50 loop iterations back; counter falls from 4950 to
    // roughly sum(0..=49) = 1225. Assert it dropped well below the final value.
    assert!(
        min_seen < 2000,
        "counter fell well below final value: min {min_seen}"
    );
}

#[test]
fn use_after_free_reverse_continue_to_corrupting_write() {
    // Record use_after_free up to the printf; the corrupting write `p->value = 1337`
    // is line 22. Reverse-continue from the end lands on it.
    let mut rec = Recorder::record_until(&example("use_after_free"), &[], "use_after_free.c", 25)
        .expect("record");
    rec.add_reverse_breakpoint("use_after_free.c", 22)
        .expect("reverse bp");
    let found = rec.reverse_continue().expect("reverse_continue");
    assert!(found, "reverse-continue found the corrupting write");

    let pc = rec.inferior().pc().expect("pc");
    let row = rec.inferior().source_at(pc).expect("source at landing");
    assert_eq!(row.line, 22, "landed on the corrupting write (line 22)");
}

#[test]
fn counter_read_replays_identical_timer_value() {
    // counter_read does `mrs xN, cntvct_el0`. Record it, read the value at the end,
    // then replay to the end again from a checkpoint: the injected value must match
    // exactly. A live re-read of the hardware counter would differ.
    let mut rec = Recorder::record_until(&example("counter_read"), &[], "counter_read.c", 12)
        .expect("record");
    assert!(
        rec.timer_read_count() >= 1,
        "recorded at least one CNTVCT read; got {}",
        rec.timer_read_count()
    );

    let total = rec.total_steps();
    let v1 = rec.print("val").expect("val at end (original run)");
    // Replay to the end from a checkpoint (re-executes the mrs, then injects).
    rec.seek(0).expect("seek start");
    rec.seek(total).expect("seek end");
    let v2 = rec.print("val").expect("val at end (replayed)");
    assert_eq!(v1, v2, "replayed CNTVCT value matches the recorded one");
    // Sanity: it is a large nonzero counter, not a constant.
    assert!(
        v1.trim().parse::<u128>().map(|n| n > 1000).unwrap_or(false),
        "val = {v1}"
    );
}

#[test]
fn checkpoints_are_reaped_no_process_leak() {
    // After a recording session drops, none of its checkpoint processes survive.
    let pids_before = count_children();
    {
        let _rec = Recorder::record_until(&example("loop_counter"), &[], "loop_counter.c", 10)
            .expect("record");
    }
    // Give the kernel a moment to reap.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let pids_after = count_children();
    assert!(
        pids_after <= pids_before,
        "leaked processes: {pids_before} -> {pids_after}"
    );
}

/// Count this process's direct children via /proc.
fn count_children() -> usize {
    let me = std::process::id();
    let mut n = 0;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
                for line in status.lines() {
                    if let Some(ppid) = line.strip_prefix("PPid:") {
                        if ppid.trim().parse::<u32>() == Ok(me) {
                            n += 1;
                        }
                    }
                }
            }
        }
    }
    n
}

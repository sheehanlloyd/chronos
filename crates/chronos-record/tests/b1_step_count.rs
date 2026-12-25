//! What a step is, checked from outside the engine.
//!
//! The engine contract says step N is the state after exactly N completed
//! instructions, and that a system call instruction is one step. Two things
//! follow, and both are tested here:
//!
//! - no two consecutive recorded points have identical state (an instruction
//!   always changes at least the program counter);
//! - the number of steps, and the program counter at each, do not depend on
//!   how often the engine takes a checkpoint.
//!
//! Both used to fail for any recording that contains a system call. Stepping
//! over an `svc` on arm64 stops twice: the kernel reports the system-call
//! return, and the step trap it leaves pending is taken at the next
//! instruction before that instruction runs. Each stop was counted as a step,
//! so the point after every `svc` was recorded twice; and a checkpoint taken
//! at the first of the two cleared the pending trap, so the recording came out
//! one step shorter. The engine now takes the pending trap as part of the
//! `svc` step.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::example;
use chronos_record::{RecordOptions, Recorder};

/// The line of `/* POINT: end */` in examples/obs_state.c.
fn obs_state_end_line() -> u64 {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop();
    path.pop();
    path.push("examples/obs_state.c");
    let source = std::fs::read_to_string(&path).expect("obs_state.c");
    source
        .lines()
        .position(|l| l.contains("POINT: end "))
        .expect("POINT: end") as u64
        + 1
}

fn record(name: &str, file: &str, line: u64, interval: u64) -> Recorder {
    Recorder::record_until_with(
        &example(name),
        &[],
        file,
        line,
        RecordOptions {
            checkpoint_interval: interval,
            max_checkpoints: 100_000,
            ..RecordOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("record {name} with interval {interval}: {e}"))
}

fn pcs(rec: &Recorder) -> Vec<u64> {
    (0..=rec.total_steps())
        .map(|s| rec.recorded_observation(s).expect("observation").pc)
        .collect()
}

/// Record `name` with the engine's default interval and with each interval
/// in `others`, and require the same step count and the same PC at every
/// step. On a difference, say where it starts and what the instruction is.
fn same_recording_at_every_interval(name: &str, file: &str, line: u64, others: &[u64]) {
    let mut reference = record(name, file, line, 64);
    let want = pcs(&reference);
    let mut problems = Vec::new();
    for &interval in others {
        let rec = record(name, file, line, interval);
        let got = pcs(&rec);
        println!(
            "{name}: checkpoint every {interval}: {} steps ({} with every 64), {} system-call steps",
            rec.total_steps(),
            reference.total_steps(),
            rec.stats().syscall_steps
        );
        if got == want {
            continue;
        }
        let first = want
            .iter()
            .zip(&got)
            .position(|(a, b)| a != b)
            .unwrap_or(want.len().min(got.len())) as u64;
        // What the reference recording executed around that step.
        let mut context = String::new();
        for step in first.saturating_sub(3)..=(first + 1).min(reference.total_steps()) {
            reference.seek(step).expect("seek in the reference");
            let pc = reference.pc().expect("pc");
            let word = reference
                .inferior()
                .expect("live")
                .read_mem_raw(pc, 4)
                .expect("read instruction");
            context.push_str(&format!(
                "\n    step {step}: pc {:#x} insn {:#010x}{}",
                pc.raw(),
                u32::from_le_bytes([word[0], word[1], word[2], word[3]]),
                if step % interval == 0 {
                    "   <- a checkpoint step with this interval"
                } else {
                    ""
                }
            ));
        }
        problems.push(format!(
            "interval {interval}: {} steps instead of {}; first PC difference at step {first}: \
             {:#x} with every 64, {:#x} with every {interval}; reference recording there:{context}",
            got.len() - 1,
            want.len() - 1,
            want.get(first as usize).copied().unwrap_or(0),
            got.get(first as usize).copied().unwrap_or(0),
        ));
    }
    assert!(
        problems.is_empty(),
        "{name}: the recording depends on the checkpoint interval:\n  {}",
        problems.join("\n  ")
    );
}

/// Steps whose recorded state is identical to the step before: points at
/// which nothing was executed.
fn repeated_points(rec: &Recorder) -> Vec<u64> {
    (1..=rec.total_steps())
        .filter(|&s| {
            let before = rec.recorded_observation(s - 1).expect("observation");
            let here = rec.recorded_observation(s).expect("observation");
            (before.regs, before.sp, before.pc, before.nzcv)
                == (here.regs, here.sp, here.pc, here.nzcv)
        })
        .collect()
}

/// `obs_state` makes three system calls before its last named point; none may
/// be followed by a repeated point.
#[test]
fn every_recorded_step_executes_an_instruction() {
    let rec = record("obs_state", "obs_state.c", obs_state_end_line(), 64);
    let repeated = repeated_points(&rec);
    println!(
        "obs_state: {} steps, {} system-call steps, repeated points at steps {repeated:?}",
        rec.total_steps(),
        rec.stats().syscall_steps
    );
    assert!(
        repeated.is_empty(),
        "steps {repeated:?} have exactly the state of the step before them: no instruction was \
         executed between the two points (each follows a system call)"
    );
}

/// With no system call in the recorded region every step is an instruction.
#[test]
fn a_recording_without_system_calls_has_no_repeated_points() {
    let rec = record("loop_counter", "loop_counter.c", 10, 64);
    assert_eq!(rec.stats().syscall_steps, 0);
    assert_eq!(repeated_points(&rec), Vec::<u64>::new());
}

/// With a checkpoint every 5 steps one lands right after the first system
/// call, and with every 7 right after a later one.
#[test]
fn obs_state_records_the_same_at_every_checkpoint_interval() {
    same_recording_at_every_interval("obs_state", "obs_state.c", obs_state_end_line(), &[7, 5]);
}

/// No system call, so nothing for a checkpoint to disturb.
#[test]
fn loop_counter_records_the_same_at_every_checkpoint_interval() {
    same_recording_at_every_interval("loop_counter", "loop_counter.c", 10, &[16, 5, 1]);
}

/// A checkpoint every 2 steps lands right after a system call here too.
#[test]
fn use_after_free_records_the_same_at_every_checkpoint_interval() {
    same_recording_at_every_interval("use_after_free", "use_after_free.c", 25, &[2]);
}

/// The length of the recording, and the PC at every step, across the whole
/// range of intervals (64 is the reference), down to a checkpoint at every
/// step.
#[test]
fn obs_state_records_the_same_at_checkpoint_intervals_from_1_to_64() {
    same_recording_at_every_interval(
        "obs_state",
        "obs_state.c",
        obs_state_end_line(),
        &[1, 2, 5, 7, 16, 64],
    );
}

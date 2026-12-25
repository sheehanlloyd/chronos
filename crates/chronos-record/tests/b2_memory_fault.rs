//! The test-only memory fault (`FaultPlan::CorruptMemoryAt`): it damages a
//! byte of the replayed process for real, the engine still publishes the
//! position (memory is not part of the observed state), and what `print`
//! shows there is wrong. The damage is noticed by the engine only once it
//! reaches a register.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::example;
use chronos_record::{ContinueOutcome, FaultPlan, RecordError, RecordOptions, Recorder};

/// The line of `/* POINT: name */` in examples/obs_state.c.
fn point_line(name: &str) -> u64 {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop();
    path.pop();
    path.push("examples/obs_state.c");
    let source = std::fs::read_to_string(&path).expect("obs_state.c");
    let marker = format!("POINT: {name} ");
    source
        .lines()
        .position(|l| l.contains(&marker))
        .unwrap_or_else(|| panic!("no POINT {name}")) as u64
        + 1
}

fn address(text: &str) -> u64 {
    let at = text
        .rfind("0x")
        .unwrap_or_else(|| panic!("no address in {text:?}"));
    let digits: String = text[at + 2..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    u64::from_str_radix(&digits, 16).expect("hex")
}

fn record(interval: u64) -> Recorder {
    Recorder::record_until_with(
        &example("obs_state"),
        &[],
        "obs_state.c",
        point_line("end"),
        RecordOptions {
            checkpoint_interval: interval,
            ..RecordOptions::default()
        },
    )
    .expect("record obs_state")
}

/// Go to the first arrival at `global_updated`, where `obs_global` is 42.
fn arrival(rec: &mut Recorder) -> u64 {
    let id = rec
        .add_breakpoint("obs_state.c", point_line("global_updated"))
        .expect("breakpoint");
    rec.seek(0).expect("seek 0");
    let ContinueOutcome::Breakpoint { step, .. } = rec.forward_continue().expect("continue") else {
        panic!("global_updated was not reached");
    };
    rec.remove_breakpoint(id).expect("remove");
    step
}

#[test]
fn a_memory_fault_changes_what_print_shows_but_not_the_observed_registers() {
    let mut rec = record(64);
    let step = arrival(&mut rec);
    assert_eq!(rec.print("obs_global").expect("print"), "42");
    let addr = address(&rec.print("&obs_global").expect("address"));

    rec.inject_fault(FaultPlan::CorruptMemoryAt { step, addr, xor: 1 });
    rec.seek(0).expect("seek away");
    // The seek succeeds: the registers at `step` are untouched.
    rec.seek(step).expect("seek to the damaged step");
    assert_eq!(rec.print("obs_global").expect("print"), "43");
    assert_eq!(
        rec.observe().expect("observe"),
        *rec.recorded_observation(step).expect("recorded")
    );

    // A replay that does not reach `step` is undamaged. One instruction
    // earlier the store of 42 has not happened yet, so the value is the
    // initial 7 (a damaged byte would show 6).
    rec.seek(step - 1).expect("seek before");
    assert_eq!(rec.print("obs_global").expect("print"), "7");

    // The program reads the variable again a few lines later. From then
    // on the damage is in a register, and the engine refuses to move
    // there.
    let mut refused = None;
    for later in step + 1..step + 400 {
        match rec.seek(later) {
            Ok(()) => {}
            Err(RecordError::Divergence { step: at, .. }) => {
                refused = Some(at);
                break;
            }
            Err(other) => panic!("unexpected error at step {later}: {other}"),
        }
    }
    let refused = refused.expect("the damage never reached a register");
    assert!(refused > step);
    // A refused move leaves the session at the last good position.
    assert_eq!(rec.current_step(), refused - 1);

    rec.clear_faults();
    rec.seek(0).expect("seek away");
    rec.seek(step).expect("seek back");
    assert_eq!(rec.print("obs_global").expect("print"), "42");
    rec.seek(refused)
        .expect("without the fault the later step is reachable");
}

#[test]
fn a_memory_fault_at_a_checkpoint_step_applies_to_processes_cloned_there() {
    // Find the arrival, then record again with a checkpoint exactly on it.
    let step = arrival(&mut record(64));
    let mut rec = record(step);
    assert!(rec.checkpoint_steps().contains(&step));
    assert_eq!(arrival(&mut rec), step);
    let addr = address(&rec.print("&obs_global").expect("address"));
    rec.inject_fault(FaultPlan::CorruptMemoryAt { step, addr, xor: 1 });
    rec.seek(0).expect("seek away");
    rec.seek(step).expect("seek to the checkpoint step");
    assert_eq!(rec.print("obs_global").expect("print"), "43");
    // The checkpoint itself is not damaged: without the fault it is clean.
    rec.clear_faults();
    rec.seek(0).expect("seek away");
    rec.seek(step).expect("seek back");
    assert_eq!(rec.print("obs_global").expect("print"), "42");
}

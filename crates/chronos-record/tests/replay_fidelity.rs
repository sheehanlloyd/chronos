//! The replay-fidelity harness (SPEC §6): record each example, then replay to a
//! sampling of execution points and assert the reconstructed architectural and
//! memory state matches the original run's exactly. A divergence reports the first
//! differing execution point.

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

fn check(name: &str, file: &str, line: u64) {
    let mut rec = Recorder::record_until(&example(name), &[], file, line)
        .unwrap_or_else(|e| panic!("record {name}: {e}"));
    assert!(
        rec.total_steps() >= 3,
        "{name}: {} steps",
        rec.total_steps()
    );
    // Sample every 7th execution point (7 is coprime with the checkpoint interval,
    // so samples fall both on and between checkpoints).
    match rec.verify_fidelity(7).expect("verify") {
        None => {}
        Some(step) => {
            panic!("{name}: replay diverged from the recorded run at execution point {step}")
        }
    }
}

#[test]
fn fidelity_loop_counter() {
    check("loop_counter", "loop_counter.c", 10);
}

#[test]
fn fidelity_use_after_free() {
    check("use_after_free", "use_after_free.c", 25);
}

#[test]
fn fidelity_counter_read() {
    // The MRS injection path: replay must reproduce the recorded CNTVCT value, so
    // the state digest (which includes the destination register) matches.
    check("counter_read", "counter_read.c", 12);
}

#[test]
fn fidelity_recursion() {
    check("recursion", "recursion.c", 15);
}

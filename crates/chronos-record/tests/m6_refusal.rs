//! Refuse-to-record tests (SPEC §6.4). Chronos must decline to record a target
//! whose nondeterminism it cannot replay faithfully — naming why — rather than
//! silently producing a recording that diverges on replay. The two examples that
//! exercise unhandled nondeterminism (`clock_reader` via the vDSO clock, `file_io`
//! via shared file offsets) are tested here for that refusal, not excluded.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_record::{RecordError, Recorder};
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
fn clock_reader_recording_is_refused_naming_the_clock() {
    // clock_reader calls clock_gettime, served by the vDSO, which reads the kernel
    // timekeeping (vvar) page — not replayable. Recording must be refused.
    match Recorder::record_until(&example("clock_reader"), &[], "clock_reader.c", 8) {
        Err(RecordError::Refused(msg)) => {
            assert!(
                msg.contains("clock_gettime"),
                "message names the cause: {msg}"
            );
            assert!(
                msg.contains("vdso") || msg.contains("vvar"),
                "message explains why: {msg}"
            );
        }
        Ok(_) => panic!("recording clock_reader must be refused, but it succeeded"),
        Err(other) => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn file_io_recording_is_refused_naming_the_read() {
    // file_io reads a file with fgets; the checkpoint fork shares the file offset,
    // so replay diverges. Recording must be refused.
    match Recorder::record_until(&example("file_io"), &[], "file_io.c", 31) {
        Err(RecordError::Refused(msg)) => {
            assert!(msg.contains("fgets"), "message names the cause: {msg}");
            assert!(
                msg.contains("checkpoint") || msg.contains("offset") || msg.contains("input"),
                "message explains why: {msg}"
            );
        }
        Ok(_) => panic!("recording file_io must be refused, but it succeeded"),
        Err(other) => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn supported_examples_are_not_refused() {
    // The examples Chronos does support must still record (no false refusals). This
    // includes counter_read, whose direct inline `mrs cntvct_el0` is handled by
    // record-and-inject and must NOT be confused with the vDSO clock path.
    for (name, file, line) in [
        ("loop_counter", "loop_counter.c", 10u64),
        ("use_after_free", "use_after_free.c", 25),
        ("recursion", "recursion.c", 15),
        ("counter_read", "counter_read.c", 12),
    ] {
        let rec = Recorder::record_until(&example(name), &[], file, line)
            .unwrap_or_else(|e| panic!("{name} must record, got: {e}"));
        assert!(rec.total_steps() >= 1, "{name} recorded no steps");
    }
}

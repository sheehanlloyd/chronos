//! A2: the supported-target contract is enforced, not assumed.
//!
//! While recording, a step either completes one instruction or the recording is
//! rejected with an error naming what happened. A signal delivered to the target
//! and a process created by the target are the two cases shown here. The
//! import-list refusals are covered too, with the claim they actually make.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::{assert_no_descendants, example, serial};
use chronos_record::{RecordError, Recorder, UnsupportedEvent};

#[test]
fn a_signal_raised_during_recording_is_rejected_by_name() {
    let _guard = serial();
    // signal_self.c installs a handler and raises SIGUSR1 before its printf.
    match Recorder::record_until(&example("signal_self"), &[], "signal_self.c", 19) {
        Err(RecordError::Unsupported {
            step,
            event,
            detail,
        }) => {
            assert_eq!(event, UnsupportedEvent::Signal(libc::SIGUSR1));
            assert!(step > 0, "rejected at a real step, got {step}");
            assert!(detail.contains("signal"), "explains why: {detail}");
            let msg = RecordError::Unsupported {
                step,
                event,
                detail,
            }
            .to_string();
            assert!(
                msg.contains(&format!("signal {}", libc::SIGUSR1)) && msg.contains("step"),
                "user-facing message names the signal and the step: {msg}"
            );
        }
        Ok(rec) => panic!(
            "a recording that includes signal delivery must be rejected, got {} steps",
            rec.total_steps()
        ),
        Err(other) => panic!("expected Unsupported(Signal), got {other:?}"),
    }
    assert_no_descendants("after the rejected signal recording");
}

#[test]
fn a_fork_during_recording_is_rejected_by_name() {
    let _guard = serial();
    // fork_child.c forks before its printf.
    match Recorder::record_until(&example("fork_child"), &[], "fork_child.c", 17) {
        Err(RecordError::Unsupported {
            step,
            event,
            detail,
        }) => {
            assert_eq!(event, UnsupportedEvent::ProcessCreation);
            assert!(step > 0);
            assert!(
                detail.contains("single-process"),
                "states the supported scope: {detail}"
            );
        }
        Ok(rec) => panic!(
            "a recording that forks must be rejected, got {} steps",
            rec.total_steps()
        ),
        Err(other) => panic!("expected Unsupported(ProcessCreation), got {other:?}"),
    }
    // Neither the target nor the child it forked is left behind.
    assert_no_descendants("after the rejected fork recording");
}

#[test]
fn import_refusals_say_what_the_check_is() {
    let _guard = serial();
    for (name, file, line, import) in [
        ("clock_reader", "clock_reader.c", 8u64, "clock_gettime"),
        ("file_io", "file_io.c", 31, "fgets"),
    ] {
        match Recorder::record_until(&example(name), &[], file, line) {
            Err(RecordError::Refused(msg)) => {
                assert!(msg.contains(import), "names the import: {msg}");
                assert!(
                    msg.contains("list of named imports") && msg.contains("not a sandbox"),
                    "says it is a list, not a sandbox: {msg}"
                );
            }
            other => panic!(
                "{name} must be refused, got {:?}",
                other.map(|r| r.total_steps())
            ),
        }
    }
    assert_no_descendants("after the refused recordings");
}

#[test]
fn system_calls_inside_the_recording_are_single_steps() {
    let _guard = serial();
    // use_after_free calls malloc and free before its printf; the first malloc
    // asks the kernel for heap, so the recorded region contains system calls.
    let mut rec = Recorder::record_until(&example("use_after_free"), &[], "use_after_free.c", 25)
        .expect("record");
    let stats = rec.stats();
    assert!(
        stats.syscall_steps >= 1,
        "expected at least one system call in the recorded region: {stats:?}"
    );
    // They replay as single steps too: every point still matches the first run.
    let report = rec.verify(Default::default()).expect("verify");
    assert!(report.passed(), "{report:?}");
    drop(rec);
    assert_no_descendants("after dropping the recording");
}

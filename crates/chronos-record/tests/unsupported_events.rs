//! The supported-target rules are enforced while recording.
//!
//! While recording, a step either completes one instruction or the recording is
//! rejected with an error naming what happened. The cases shown here, each with
//! its own fixture: a signal the target raises, a crash, a child process, a
//! second thread and an `exec`. None of these fixtures imports a function on
//! the refusal list, so each is launched and is rejected at the step where the
//! event happens. The import-list refusals are covered too, with the wording
//! of their messages.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod common;

use chronos_record::{RecordError, Recorder, UnsupportedEvent};
use common::{assert_no_descendants, example, serial};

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

/// Record `name` towards `line` of its source and return the step, event and
/// explanation of the rejection it must end in.
fn rejection(name: &str, line: u64) -> (u64, UnsupportedEvent, String) {
    match Recorder::record_until(&example(name), &[], &format!("{name}.c"), line) {
        Err(RecordError::Unsupported {
            step,
            event,
            detail,
        }) => (step, event, detail),
        Ok(rec) => panic!(
            "recording {name} must be rejected, got {} steps",
            rec.total_steps()
        ),
        Err(other) => panic!("expected Unsupported for {name}, got {other:?}"),
    }
}

#[test]
fn a_new_thread_during_recording_is_rejected_by_name() {
    let _guard = serial();
    // thread_create.c starts a thread before its printf.
    let (step, event, detail) = rejection("thread_create", 19);
    assert_eq!(event, UnsupportedEvent::ProcessCreation);
    assert!(step > 0, "rejected at a real step, got {step}");
    assert!(
        detail.contains("single-threaded"),
        "states the supported scope: {detail}"
    );
    // Neither the target nor the thread it started is left behind.
    assert_no_descendants("after the rejected thread recording");
}

#[test]
fn an_exec_during_recording_is_rejected_by_name() {
    let _guard = serial();
    // exec_self.c replaces its image with a second copy of itself.
    let (step, event, detail) = rejection("exec_self", 12);
    assert_eq!(event, UnsupportedEvent::Exec);
    assert!(step > 0, "rejected at a real step, got {step}");
    assert!(
        detail.contains("new program image"),
        "says what cannot be followed: {detail}"
    );
    assert_no_descendants("after the rejected exec recording");
}

#[test]
fn a_crash_during_recording_is_rejected_by_name() {
    let _guard = serial();
    // null_deref.c reads through a null pointer before its printf.
    let (step, event, detail) = rejection("null_deref", 11);
    assert_eq!(event, UnsupportedEvent::Signal(libc::SIGSEGV));
    assert!(step > 0, "rejected at a real step, got {step}");
    assert!(detail.contains("crash"), "explains why: {detail}");
    let message = RecordError::Unsupported {
        step,
        event,
        detail,
    }
    .to_string();
    assert!(
        message.contains(&format!("signal {}", libc::SIGSEGV))
            && message.contains(&format!("step {step}")),
        "user-facing message names the signal and the step: {message}"
    );
    assert_no_descendants("after the rejected crash recording");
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

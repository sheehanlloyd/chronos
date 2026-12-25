//! Signals sent from outside to the processes of a session.
//!
//! A recorded target runs in its own process group, so signals the terminal
//! sends to the foreground group (a resize, Ctrl-C, Ctrl-Z) do not reach it or
//! its checkpoints. A signal that is sent to them anyway is discarded by the
//! engine when it shows up in a checkpoint or a replay process, and seeks and
//! verification carry on. During recording, a signal for the target ends the
//! recording with a typed error, as any signal does.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod common;

use chronos_record::{RecordError, RecordOptions, Recorder, UnsupportedEvent, VerifyOptions};
use common::{assert_no_descendants, descendants, example, serial};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const OUTSIDE_SIGNALS: [i32; 3] = [libc::SIGWINCH, libc::SIGINT, libc::SIGTSTP];

fn loop_counter() -> Recorder {
    Recorder::record_until(&example("loop_counter"), &[], "loop_counter.c", 10).expect("record")
}

fn session_pids(rec: &Recorder) -> Vec<i32> {
    let held = rec.processes();
    let mut pids: Vec<i32> = held
        .checkpoints
        .iter()
        .map(|(_, pid)| pid.as_raw())
        .collect();
    pids.extend(held.live.map(|pid| pid.as_raw()));
    pids
}

fn send(pid: i32, signal: i32) {
    // SAFETY: kill is a plain system call; the pid belongs to this test's session.
    unsafe { libc::kill(pid, signal) };
}

fn pgid_of(pid: i32) -> i32 {
    // SAFETY: getpgid is a plain system call.
    unsafe { libc::getpgid(pid) }
}

#[test]
fn the_target_and_its_checkpoints_are_in_their_own_process_group() {
    let _guard = serial();
    let mut rec = loop_counter();
    rec.seek(100).expect("seek");
    let held = rec.processes();
    let first = held.checkpoints[0].1.as_raw();
    let group = pgid_of(first);
    assert_ne!(group, pgid_of(0), "not the debugger's process group");
    for pid in session_pids(&rec) {
        assert_eq!(pgid_of(pid), group, "pid {pid} is in the target's group");
    }
    drop(rec);
    assert_no_descendants("after dropping the session");
}

#[test]
fn signals_sent_to_every_held_process_do_not_break_seeks() {
    let _guard = serial();
    let mut rec = loop_counter();
    let total = rec.total_steps();
    for signal in OUTSIDE_SIGNALS {
        for pid in session_pids(&rec) {
            send(pid, signal);
        }
        for step in [0, 1, 63, 64, 65, 130, total / 2, total - 1, total] {
            rec.seek(step)
                .unwrap_or_else(|e| panic!("seek {step} after signal {signal}: {e}"));
            assert_eq!(rec.current_step(), step);
            if let Some(recorded) = rec.recorded_observation(step) {
                assert_eq!(rec.observe().unwrap(), *recorded, "state at step {step}");
            }
        }
        // Every checkpoint is cloned from at least once here.
        let report = rec
            .verify(VerifyOptions {
                stride: 16,
                ..VerifyOptions::default()
            })
            .expect("verify");
        assert!(report.passed(), "after signal {signal}: {report:?}");
    }
    // A signal sent to the whole process group is handled the same way.
    let group = pgid_of(session_pids(&rec)[0]);
    assert_ne!(group, pgid_of(0));
    send(-group, libc::SIGWINCH);
    rec.seek(total / 3).expect("seek after a group signal");
    let report = rec.verify(VerifyOptions::default()).expect("verify");
    assert!(report.passed(), "after a group signal: {report:?}");
    drop(rec);
    assert_no_descendants("after dropping the signalled session");
}

#[test]
fn signals_arriving_while_replaying_are_discarded() {
    let _guard = serial();
    let mut rec = loop_counter();
    let done = Arc::new(AtomicBool::new(false));
    let sender = {
        let done = done.clone();
        std::thread::spawn(move || {
            let mut sent = 0u64;
            while !done.load(Ordering::Relaxed) {
                // Every process of the session, replay processes included.
                for d in descendants() {
                    for signal in OUTSIDE_SIGNALS {
                        send(d.pid, signal);
                        sent += 1;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            sent
        })
    };
    let report = rec.verify(VerifyOptions {
        stride: 5,
        ..VerifyOptions::default()
    });
    let seek = rec.seek(rec.total_steps() / 2);
    done.store(true, Ordering::Relaxed);
    let sent = sender.join().unwrap();
    assert!(sent > 0, "signals were sent during the verification");
    let report = report.expect("verify");
    assert!(report.passed(), "{report:?}");
    seek.expect("seek while signals arrive");
    drop(rec);
    assert_no_descendants("after dropping the session");
}

#[test]
fn a_signal_from_outside_during_recording_is_rejected_by_name() {
    let _guard = serial();
    let sender = std::thread::spawn(|| {
        // Wait for the target to exist, let the recording get going, then
        // signal it.
        let start = Instant::now();
        loop {
            if let Some(target) = descendants().into_iter().find(|d| d.comm == "spin") {
                std::thread::sleep(Duration::from_millis(300));
                send(target.pid, libc::SIGUSR1);
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "target never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    // spin.c never reaches line 9; only the signal can end this recording.
    let result = Recorder::record_until_with(
        &example("spin"),
        &[],
        "spin.c",
        9,
        RecordOptions {
            deadline: Some(Duration::from_secs(60)),
            ..RecordOptions::default()
        },
    );
    sender.join().unwrap();
    match result {
        Err(RecordError::Unsupported { step, event, .. }) => {
            assert_eq!(event, UnsupportedEvent::Signal(libc::SIGUSR1));
            assert!(step > 0, "rejected at a real step, got {step}");
        }
        Ok(rec) => panic!("expected a refusal, got {} steps", rec.total_steps()),
        Err(other) => panic!("expected Unsupported(Signal), got {other:?}"),
    }
    assert_no_descendants("after the rejected recording");
}

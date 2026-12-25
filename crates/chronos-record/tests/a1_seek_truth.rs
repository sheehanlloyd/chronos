//! A1: the engine never reports a position it did not reach.
//!
//! Seeks have exact semantics (step 0 is the first recorded point, step N the
//! state after N instructions, `total_steps()` the final point; anything beyond
//! is an error), and a seek that fails for any reason leaves the session exactly
//! where it was.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::example;
use chronos_record::{
    FaultPlan, Position, RecordError, Recorder, RecordingEnd, StepOutcome, UnsupportedEvent,
    VerifyOptions,
};

fn loop_counter() -> Recorder {
    Recorder::record_until(&example("loop_counter"), &[], "loop_counter.c", 10).expect("record")
}

/// The session is at `step`, live, and what it reads there is what the first run
/// recorded there.
fn assert_at(rec: &mut Recorder, step: u64) {
    assert_eq!(rec.current_step(), step);
    assert_eq!(rec.position(), Position::Live { step });
    let seen = rec.observe().expect("observe");
    let recorded = *rec
        .recorded_observation(step)
        .expect("recorded observation");
    assert_eq!(seen, recorded, "state at step {step}");
    assert_eq!(rec.pc().expect("pc").raw(), recorded.pc);
    assert_eq!(seen.digest(), rec.recorded_digest(step).expect("digest"));
}

#[test]
fn seek_reaches_exactly_the_requested_point() {
    let mut rec = loop_counter();
    let total = rec.total_steps();
    assert!(total > 200, "recorded {total} steps");
    assert_eq!(rec.recording_end(), RecordingEnd::StopLocation);
    // A fresh recording sits at its final point.
    assert_at(&mut rec, total);

    let checkpoint = rec.checkpoint_steps()[1];
    assert_eq!(checkpoint, rec.options().checkpoint_interval);
    for step in [0, 1, 37, checkpoint, checkpoint - 1, checkpoint + 1, total] {
        rec.seek(step)
            .unwrap_or_else(|e| panic!("seek {step}: {e}"));
        assert_at(&mut rec, step);
    }

    // Step 0 is where recording began (inside main), the final point is the stop
    // location, and step N is one instruction after step N-1.
    rec.seek(0).unwrap();
    let first = rec.source_row().unwrap().expect("line info at step 0");
    assert!(first.file.ends_with("loop_counter.c"));
    rec.seek(total).unwrap();
    let last = rec.source_row().unwrap().expect("line info at the end");
    assert_eq!(last.line, 10, "the final point is the stop line");
}

#[test]
fn out_of_range_seek_is_an_error_not_a_clamp() {
    let mut rec = loop_counter();
    let total = rec.total_steps();
    rec.seek(5).unwrap();
    for bad in [total + 1, total + 1000, u64::MAX] {
        match rec.seek(bad) {
            Err(RecordError::OutOfRange {
                requested,
                total: t,
            }) => {
                assert_eq!((requested, t), (bad, total));
            }
            other => panic!("seek({bad}) should be out of range, got {other:?}"),
        }
        assert_at(&mut rec, 5);
    }
    assert!(matches!(
        rec.boundary_class(total + 1),
        Err(RecordError::OutOfRange { .. })
    ));
    assert!(matches!(
        rec.recorded_digest(total + 1),
        Err(RecordError::OutOfRange { .. })
    ));
    assert!(rec.recorded_observation(total + 1).is_none());
}

#[test]
fn moves_at_the_ends_report_that_nothing_moved() {
    let mut rec = loop_counter();
    let total = rec.total_steps();
    assert_eq!(rec.stepi().unwrap(), StepOutcome::EndOfRecording);
    assert_at(&mut rec, total);
    assert_eq!(
        rec.reverse_stepi().unwrap(),
        StepOutcome::Moved { step: total - 1 }
    );
    assert_at(&mut rec, total - 1);
    assert_eq!(rec.stepi().unwrap(), StepOutcome::Moved { step: total });

    rec.seek(0).unwrap();
    assert_eq!(rec.reverse_stepi().unwrap(), StepOutcome::StartOfHistory);
    assert_eq!(rec.reverse_step().unwrap(), StepOutcome::StartOfHistory);
    assert_at(&mut rec, 0);
}

#[test]
fn replay_process_dying_early_fails_the_seek_and_keeps_the_position() {
    let mut rec = loop_counter();
    rec.seek(10).unwrap();
    rec.inject_fault(FaultPlan::KillReplayAt { step: 40 });
    match rec.seek(50) {
        Err(RecordError::Divergence { step, .. }) => assert_eq!(step, 40),
        other => panic!("expected a divergence at step 40, got {other:?}"),
    }
    assert_at(&mut rec, 10);
    // A seek that does not pass through the faulty step still works.
    rec.seek(30).unwrap();
    assert_at(&mut rec, 30);
    rec.clear_faults();
    rec.seek(50).unwrap();
    assert_at(&mut rec, 50);
}

#[test]
fn interrupted_replay_step_fails_the_seek_and_keeps_the_position() {
    let mut rec = loop_counter();
    rec.seek(10).unwrap();
    rec.inject_fault(FaultPlan::InterruptReplayAt { step: 40 });
    match rec.seek(50) {
        Err(RecordError::Unsupported { step, event, .. }) => {
            assert_eq!(step, 40);
            assert!(matches!(event, UnsupportedEvent::Signal(_)), "{event:?}");
        }
        other => panic!("expected an unsupported stop at step 40, got {other:?}"),
    }
    assert_at(&mut rec, 10);
    // Stepping and continuing through the faulty step fail the same way.
    rec.seek(39).unwrap();
    assert!(rec.stepi().is_err());
    assert_at(&mut rec, 39);
    rec.clear_faults();
    assert_eq!(rec.stepi().unwrap(), StepOutcome::Moved { step: 40 });
}

#[test]
fn failed_state_read_fails_the_seek_and_keeps_the_position() {
    let mut rec = loop_counter();
    rec.seek(10).unwrap();
    rec.inject_fault(FaultPlan::FailReadAt { step: 50 });
    assert!(matches!(rec.seek(50), Err(RecordError::Injected(_))));
    assert_at(&mut rec, 10);
    // Reading at the current position fails loudly too, instead of returning
    // made-up registers.
    rec.inject_fault(FaultPlan::FailReadAt { step: 10 });
    assert!(matches!(rec.observe(), Err(RecordError::Injected(_))));
    rec.clear_faults();
    rec.seek(50).unwrap();
    assert_at(&mut rec, 50);
}

#[test]
fn wrong_replayed_state_fails_the_seek_and_keeps_the_position() {
    let mut rec = loop_counter();
    rec.seek(10).unwrap();
    rec.inject_fault(FaultPlan::PerturbRegister {
        step: 50,
        reg: 19,
        xor: 0x10,
        attempts: None,
    });
    for _ in 0..3 {
        match rec.seek(50) {
            Err(RecordError::Divergence { step, detail }) => {
                assert_eq!(step, 50);
                assert!(detail.contains("x19"), "names the register: {detail}");
            }
            other => panic!("expected a divergence at step 50, got {other:?}"),
        }
        assert_at(&mut rec, 10);
    }
    rec.clear_faults();

    // An intermittent mismatch fails the attempts it affects and no others.
    rec.inject_fault(FaultPlan::PerturbRegister {
        step: 50,
        reg: 19,
        xor: 0x10,
        attempts: Some(1),
    });
    assert!(matches!(rec.seek(50), Err(RecordError::Divergence { .. })));
    assert_at(&mut rec, 10);
    rec.seek(50).unwrap();
    assert_at(&mut rec, 50);
}

#[test]
fn corrupted_replay_state_is_caught_from_the_step_it_happens() {
    let mut rec = loop_counter();
    rec.seek(10).unwrap();
    // Flip a bit of x28 in the replay process itself after replay step 40. The
    // program never touches x28, so the damage stays put: every point from 40 up
    // to the next checkpoint (64) is wrong, and nothing else is.
    rec.inject_fault(FaultPlan::CorruptReplayAt {
        step: 40,
        reg: 28,
        xor: 0x4,
    });
    match rec.seek(50) {
        Err(RecordError::Divergence { step: 50, detail }) => {
            assert!(detail.contains("x28"), "{detail}")
        }
        other => panic!("expected a divergence at step 50, got {other:?}"),
    }
    assert_at(&mut rec, 10);
    rec.seek(39).unwrap();
    rec.seek(64).unwrap();
    rec.seek(10).unwrap();

    let report = rec.verify(VerifyOptions::default()).unwrap();
    assert!(!report.passed());
    assert_eq!(report.first_failed_step(), Some(40));
    assert_eq!(report.failed_points, (40..64).collect::<Vec<u64>>());
    assert!(report
        .mismatches
        .iter()
        .all(|m| m.field == "x28" && m.actual == m.expected ^ 0x4 && m.attempt == 1));
    assert!(report.acquisition_errors.is_empty());
    assert_at(&mut rec, 10);
}

#[test]
fn reads_at_a_position_cover_registers_globals_and_locals() {
    // global_state.c: shared_total starts at 5 and becomes 7; the file-local
    // file_counter starts at 1 and becomes 4; both before the printf on line 14.
    let mut rec = Recorder::record_until(&example("global_state"), &[], "global_state.c", 14)
        .expect("record");
    assert_eq!(rec.print("shared_total").unwrap().trim(), "7");
    assert_eq!(rec.print("file_counter").unwrap().trim(), "4");
    assert_eq!(rec.print("step").unwrap().trim(), "2");
    rec.seek(0).unwrap();
    assert_eq!(rec.print("shared_total").unwrap().trim(), "5");
    assert_eq!(rec.print("file_counter").unwrap().trim(), "1");
    assert!(rec.print("no_such_variable").is_err());

    // The full register file agrees with the observation and adds PSTATE.
    let regs = rec.registers().unwrap();
    let obs = rec.observe().unwrap();
    assert_eq!((regs.regs, regs.sp, regs.pc), (obs.regs, obs.sp, obs.pc));
    assert_eq!(regs.pstate & 0xF000_0000, obs.nzcv);
}

#[test]
fn verification_does_not_move_the_session() {
    let mut rec = loop_counter();
    rec.seek(23).unwrap();
    let report = rec
        .verify(VerifyOptions {
            stride: 17,
            ..VerifyOptions::default()
        })
        .unwrap();
    assert!(report.passed(), "{report:?}");
    assert_at(&mut rec, 23);
}

#[test]
fn recording_that_ends_in_exit_has_a_terminal_final_point() {
    let mut rec = Recorder::record(&example("exit_code"), &[]).expect("record to exit");
    let total = rec.total_steps();
    assert!(total >= 2, "recorded {total} steps");
    assert_eq!(rec.recording_end(), RecordingEnd::Exited { code: 7 });
    assert_eq!(
        rec.position(),
        Position::Exited {
            step: total,
            code: 7
        }
    );

    // No process exists at the terminal point: every read is a typed error.
    let no_state = |e: RecordError| {
        assert!(
            matches!(e, RecordError::NoLiveState { step, code: 7 } if step == total),
            "{e:?}"
        );
    };
    no_state(rec.observe().unwrap_err());
    no_state(rec.pc().unwrap_err());
    no_state(rec.source_row().unwrap_err());
    no_state(rec.print("code").unwrap_err());
    no_state(
        rec.inferior()
            .err()
            .expect("no inferior at the terminal point"),
    );
    no_state(rec.recorded_digest(total).unwrap_err());
    assert!(rec.recorded_observation(total).is_none());
    assert_eq!(rec.stepi().unwrap(), StepOutcome::EndOfRecording);

    // One step earlier the process is alive and about to exit.
    assert_eq!(
        rec.reverse_stepi().unwrap(),
        StepOutcome::Moved { step: total - 1 }
    );
    assert_at(&mut rec, total - 1);
    rec.seek(0).unwrap();
    assert_at(&mut rec, 0);

    // Seeking to the final point replays into the exit and checks its status.
    rec.seek(total).unwrap();
    assert_eq!(
        rec.position(),
        Position::Exited {
            step: total,
            code: 7
        }
    );
    no_state(rec.observe().unwrap_err());

    // Verification covers the terminal point as well.
    let report = rec.verify(VerifyOptions::default()).unwrap();
    assert!(report.passed(), "{report:?}");
    assert_eq!(report.points_checked, total + 1);

    // A replay that dies before the recorded exit is not accepted as the exit.
    rec.seek(0).unwrap();
    rec.inject_fault(FaultPlan::KillReplayAt { step: total });
    assert!(matches!(
        rec.seek(total),
        Err(RecordError::Divergence { .. })
    ));
    assert_at(&mut rec, 0);
}

//! A3: budgets, cancellation and process lifetime.
//!
//! Every process the engine creates is a descendant of this test process, so
//! "nothing leaked" is checked by walking `/proc` for descendants (zombies
//! included). The tests take a lock so they run one at a time and only ever see
//! their own processes.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod a_common;

use a_common::{assert_no_descendants, descendants, example, serial, zombies};
use chronos_record::{
    FaultPlan, ObservationMode, RecordError, RecordOptions, Recorder, VerifyOptions,
};
use std::time::Duration;

fn loop_counter_with(opts: RecordOptions) -> chronos_record::Result<Recorder> {
    Recorder::record_until_with(&example("loop_counter"), &[], "loop_counter.c", 10, opts)
}

/// While a session is alive its processes are exactly its checkpoints plus the
/// one live process, and none of them is a zombie.
fn assert_only_session_processes(rec: &Recorder, context: &str) {
    let found = descendants();
    assert_eq!(
        found.len(),
        rec.checkpoint_count() + 1,
        "{context}: expected {} checkpoints + 1 live process, found {found:?}",
        rec.checkpoint_count()
    );
    let dead = zombies();
    assert!(dead.is_empty(), "{context}: zombies: {dead:?}");
    // The session's own account of its processes is the same set.
    let held = rec.processes();
    let mut expected: Vec<i32> = held
        .checkpoints
        .iter()
        .map(|(_, pid)| pid.as_raw())
        .collect();
    expected.extend(held.live.map(|pid| pid.as_raw()));
    expected.sort_unstable();
    let mut actual: Vec<i32> = found.iter().map(|d| d.pid).collect();
    actual.sort_unstable();
    assert_eq!(actual, expected, "{context}: processes() matches /proc");
    assert_eq!(
        held.checkpoints.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        rec.checkpoint_steps()
    );
}

#[test]
fn defaults_and_stats_describe_the_recording() {
    let _guard = serial();
    let opts = RecordOptions::default();
    assert_eq!(opts.checkpoint_interval, 64);
    assert_eq!(opts.max_checkpoints, 1024);
    assert_eq!(opts.max_steps, 5_000_000);
    assert!(opts.deadline.is_none());

    let rec = loop_counter_with(opts).expect("record");
    let stats = rec.stats();
    assert_eq!(stats.total_steps, rec.total_steps());
    assert_eq!(stats.checkpoints, rec.checkpoint_count());
    assert_eq!(stats.checkpoints as u64, rec.total_steps() / 64 + 1);
    assert!(!stats.checkpoint_cap_reached);
    assert_eq!(stats.observation_mode, ObservationMode::Full);
    assert_eq!(rec.options().checkpoint_interval, 64);
    assert_only_session_processes(&rec, "after recording");
    drop(rec);
    assert_no_descendants("after normal completion and drop");
}

#[test]
fn step_budget_is_a_clean_error() {
    let _guard = serial();
    let opts = RecordOptions {
        max_steps: 500,
        ..RecordOptions::default()
    };
    // spin.c never reaches line 9 (it loops forever).
    match Recorder::record_until_with(&example("spin"), &[], "spin.c", 9, opts) {
        Err(RecordError::StepBudgetExceeded { max_steps }) => assert_eq!(max_steps, 500),
        other => panic!(
            "expected the step budget to trip, got {:?}",
            other.map(|r| r.total_steps())
        ),
    }
    assert_no_descendants("after the step budget tripped");
}

#[test]
fn deadline_is_a_clean_error() {
    let _guard = serial();
    let opts = RecordOptions {
        deadline: Some(Duration::from_millis(300)),
        ..RecordOptions::default()
    };
    match Recorder::record_until_with(&example("spin"), &[], "spin.c", 9, opts) {
        Err(RecordError::DeadlineExceeded { limit, steps }) => {
            assert_eq!(limit, Duration::from_millis(300));
            assert!(steps > 0);
        }
        other => panic!(
            "expected the deadline to trip, got {:?}",
            other.map(|r| r.total_steps())
        ),
    }
    assert_no_descendants("after the deadline tripped");
}

#[test]
fn cancelling_a_recording_stops_it_cleanly() {
    let _guard = serial();
    let opts = RecordOptions::default();
    let token = opts.cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        token.cancel();
    });
    // spin.c never finishes on its own; only the cancel can end this recording.
    let result = Recorder::record_until_with(&example("spin"), &[], "spin.c", 9, opts);
    canceller.join().unwrap();
    assert!(
        matches!(result, Err(RecordError::Cancelled)),
        "expected Cancelled, got {:?}",
        result.map(|r| r.total_steps())
    );
    assert_no_descendants("after cancelling the recording");
}

#[test]
fn failed_checkpoint_during_recording_is_a_clean_error() {
    let _guard = serial();
    let opts = RecordOptions {
        faults: vec![FaultPlan::FailCheckpointAt { step: 128 }],
        ..RecordOptions::default()
    };
    match loop_counter_with(opts) {
        Err(RecordError::Injected(msg)) => assert!(msg.contains("128"), "{msg}"),
        other => panic!(
            "expected the checkpoint failure, got {:?}",
            other.map(|r| r.total_steps())
        ),
    }
    // The target and the two checkpoints taken before the failure are gone.
    assert_no_descendants("after the failed checkpoint");
}

#[test]
fn invalid_options_are_rejected_before_anything_runs() {
    let _guard = serial();
    for opts in [
        RecordOptions {
            checkpoint_interval: 0,
            ..RecordOptions::default()
        },
        RecordOptions {
            max_checkpoints: 0,
            ..RecordOptions::default()
        },
    ] {
        assert!(matches!(
            loop_counter_with(opts),
            Err(RecordError::Record(_))
        ));
    }
    assert_no_descendants("after rejected options");
}

#[test]
fn checkpoint_cap_stops_checkpointing_and_seeks_still_work() {
    let _guard = serial();
    let opts = RecordOptions {
        checkpoint_interval: 16,
        max_checkpoints: 3,
        ..RecordOptions::default()
    };
    let mut rec = loop_counter_with(opts).expect("record");
    assert_eq!(rec.checkpoint_steps(), vec![0, 16, 32]);
    assert!(rec.checkpoint_cap_reached());
    assert!(rec.stats().checkpoint_cap_reached);
    // Far past the last checkpoint: replayed from step 32, still exact.
    let far = rec.total_steps() - 3;
    rec.seek(far).expect("seek past the last checkpoint");
    assert_eq!(
        rec.observe().unwrap(),
        *rec.recorded_observation(far).unwrap()
    );
    assert_only_session_processes(&rec, "after seeking past the cap");
    drop(rec);
    assert_no_descendants("after dropping the capped recording");
}

#[test]
fn observation_budget_falls_back_to_digests() {
    let _guard = serial();
    let per_step = std::mem::size_of::<chronos_record::Observation>();
    let opts = RecordOptions {
        observation_budget_bytes: 100 * per_step,
        ..RecordOptions::default()
    };
    let mut rec = loop_counter_with(opts).expect("record");
    assert_eq!(
        rec.observation_mode(),
        ObservationMode::Prefix { full_steps: 100 }
    );
    assert!(rec.recorded_observation(99).is_some());
    assert!(rec.recorded_observation(100).is_none());
    assert!(rec.recorded_digest(100).is_ok());
    // Steps past the budget are still checked, by digest.
    rec.seek(150).expect("seek into the digest-only region");
    assert_eq!(
        rec.observe().unwrap().digest(),
        rec.recorded_digest(150).unwrap()
    );
    rec.inject_fault(FaultPlan::PerturbRegister {
        step: 160,
        reg: 2,
        xor: 1,
        attempts: None,
    });
    match rec.seek(160) {
        Err(RecordError::Divergence { step: 160, detail }) => {
            assert!(detail.contains("digest"), "{detail}")
        }
        other => panic!("expected a digest divergence, got {other:?}"),
    }
    assert_eq!(rec.current_step(), 150);
}

#[test]
fn failed_seeks_leave_no_processes_behind() {
    let _guard = serial();
    let mut rec = loop_counter_with(RecordOptions::default()).expect("record");
    rec.seek(10).unwrap();
    let plans = [
        FaultPlan::KillReplayAt { step: 100 },
        FaultPlan::InterruptReplayAt { step: 100 },
        FaultPlan::FailReadAt { step: 110 },
        FaultPlan::PerturbRegister {
            step: 110,
            reg: 0,
            xor: 1,
            attempts: None,
        },
        FaultPlan::FailCheckpointAt { step: 64 },
    ];
    for plan in plans {
        rec.inject_fault(plan.clone());
        for _ in 0..5 {
            assert!(rec.seek(110).is_err(), "{plan:?} must fail the seek");
            assert_eq!(rec.current_step(), 10);
        }
        rec.clear_faults();
        assert_only_session_processes(&rec, &format!("after failed seeks with {plan:?}"));
    }
    drop(rec);
    assert_no_descendants("after dropping the session");
}

#[test]
fn two_hundred_seeks_leave_no_processes_behind() {
    let _guard = serial();
    let mut rec = loop_counter_with(RecordOptions::default()).expect("record");
    let total = rec.total_steps();
    for i in 0..200u64 {
        // A spread of targets: both directions, on and off checkpoints, the ends.
        let step = match i % 5 {
            0 => 0,
            1 => total,
            2 => (i * 37) % total,
            3 => 64 * (1 + i % 3),
            _ => total - 1 - (i % 50),
        };
        rec.seek(step)
            .unwrap_or_else(|e| panic!("seek {step}: {e}"));
        assert_eq!(rec.current_step(), step);
        if i % 20 == 0 {
            assert_only_session_processes(&rec, &format!("after {} seeks", i + 1));
        }
    }
    assert_only_session_processes(&rec, "after 200 seeks");
    drop(rec);
    assert_no_descendants("after 200 seeks and drop");
}

#[test]
fn cancelling_a_seek_or_verification_keeps_the_position() {
    let _guard = serial();
    let mut rec = loop_counter_with(RecordOptions::default()).expect("record");
    rec.seek(10).unwrap();
    let token = rec.cancel_token();

    token.cancel();
    assert!(matches!(rec.seek(60), Err(RecordError::Cancelled)));
    assert_eq!(rec.current_step(), 10);
    // The cancellation was consumed by the operation that reported it.
    assert!(!token.is_cancelled());
    rec.seek(60).expect("the next seek runs normally");
    assert_eq!(rec.current_step(), 60);

    token.cancel();
    assert!(matches!(
        rec.verify(VerifyOptions::default()),
        Err(RecordError::Cancelled)
    ));
    assert_eq!(rec.current_step(), 60);
    assert_only_session_processes(&rec, "after cancelled operations");
    drop(rec);
    assert_no_descendants("after dropping the session");
}

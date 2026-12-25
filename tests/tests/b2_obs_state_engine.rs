//! The debugger-side checks of the `obs_state` observation fixture.
//!
//! These record `examples/build/obs_state` with the attached engine and
//! compare every named point with `tests/fixtures/obs_state.expect.json`.
//! They are ignored until an engine is attached in
//! `chronos_tests::engine::attached_engine`; with the placeholder engine
//! they fail with "engine oracle not wired" instead of passing, which is
//! what `cargo test -p chronos-tests --test b2_obs_state_engine -- --ignored`
//! shows today.

use std::path::PathBuf;

use chronos_tests::engine::{attached_engine, Fault, RecordRequest};
use chronos_tests::fixture_check::{
    check_fixture, prove_mismatches_are_caught, CheckOptions, FixtureReport,
};
use chronos_tests::obs::Expectations;
use chronos_tests::{
    aarch64_linux_only, example_fixture, process_test_guard, workspace_root, LeakCheck,
};

const NEEDS_ENGINE: &str =
    "needs a recording engine attached (chronos_tests::engine::attached_engine)";

struct Subject {
    table: Expectations,
    binary: PathBuf,
    source: String,
}

fn subject() -> Subject {
    let root = workspace_root().expect("workspace root");
    Subject {
        table: Expectations::load(&root.join("tests/fixtures/obs_state.expect.json"))
            .expect("expectation table"),
        binary: example_fixture("obs_state").expect("examples/build/obs_state"),
        source: std::fs::read_to_string(root.join("examples/obs_state.c")).expect("source"),
    }
}

fn check(subject: &Subject, options: &CheckOptions) -> FixtureReport {
    let engine = attached_engine();
    check_fixture(
        engine.as_ref(),
        &subject.table,
        &subject.binary,
        &subject.source,
        options,
    )
    .unwrap_or_else(|e| panic!("{NEEDS_ENGINE}: {e}"))
}

/// Every arrival at every named point and symbol shows the values in the
/// table, by both routes, and strict verification is clean.
#[test]
#[ignore = "needs a recording engine attached (chronos_tests::engine::attached_engine)"]
fn recording_matches_the_table_at_every_named_point() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let leaks = LeakCheck::start().expect("leak check");
    let s = subject();
    let report = check(&s, &CheckOptions::default());
    assert!(
        report.disagreements.is_empty(),
        "{:#?}",
        report.disagreements
    );
    assert!(report.verify.is_clean(), "{:?}", report.verify);
    assert_eq!(report.verify.steps_checked, report.total_steps);
    let expected_arrivals: usize =
        s.table.points.iter().map(|p| p.hits.len()).sum::<usize>() + s.table.symbol_points.len();
    assert_eq!(report.arrivals_checked as usize, expected_arrivals);
    // Several hundred to a few thousand single-steps, as the fixture intends.
    assert!(
        (500..50_000).contains(&report.total_steps),
        "recorded {} steps",
        report.total_steps
    );
    leaks.finish().expect("no process left behind");
}

/// Named points are also observed exactly at, one step before and one
/// step after a checkpoint. The checkpoint interval is chosen from the
/// step of a real arrival so each case is hit on purpose.
#[test]
#[ignore = "needs a recording engine attached (chronos_tests::engine::attached_engine)"]
fn points_at_and_next_to_checkpoint_boundaries_match_the_table() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let baseline = check(&s, &CheckOptions::default());
    // An arrival in the middle of the loop, away from both ends.
    let (_, _, step) = baseline
        .arrival_steps
        .iter()
        .find(|(name, hit, _)| name == "loop_body" && *hit == 24)
        .cloned()
        .expect("24th loop arrival");
    for (interval, what) in [
        (step, "at"),
        (step + 1, "just before"),
        (step - 1, "just after"),
    ] {
        let report = check(
            &s,
            &CheckOptions {
                fault: None,
                checkpoint_interval: Some(interval),
            },
        );
        assert!(
            report.is_clean(),
            "interval {interval}: {:#?}",
            report.disagreements
        );
        let b = report.boundaries;
        let count = match what {
            "at" => b.at,
            "just before" => b.just_before,
            _ => b.just_after,
        };
        assert!(
            count >= 1,
            "no arrival {what} a checkpoint with interval {interval}: {b:?}"
        );
    }
}

/// A deliberate mismatch in each observed field (every variable, every
/// register, every flag) makes the check fail and name that field.
#[test]
#[ignore = "needs a recording engine attached (chronos_tests::engine::attached_engine)"]
fn a_deliberate_mismatch_in_each_observed_field_fails() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let engine = attached_engine();
    let (tried, missed) =
        prove_mismatches_are_caught(engine.as_ref(), &s.table, &s.binary, &s.source)
            .unwrap_or_else(|e| panic!("{NEEDS_ENGINE}: {e}"));
    assert_eq!(tried.len(), 14, "7 variables, 3 registers, 4 flags");
    assert!(missed.is_empty(), "{missed:#?}");
}

/// A disturbed replay fails strict verification at the disturbed step.
#[test]
#[ignore = "needs a recording engine attached (chronos_tests::engine::attached_engine)"]
fn a_disturbed_replay_fails_strict_verification() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let total = check(&s, &CheckOptions::default()).total_steps;
    let step = total / 2;
    let report = check(
        &s,
        &CheckOptions {
            fault: Some(Fault::CorruptReplay { step }),
            checkpoint_interval: None,
        },
    );
    assert!(!report.verify.is_clean());
    assert_eq!(report.verify.first_differing_step, Some(step));
    assert!(!report.verify.mismatches.is_empty());
}

/// Recorded to the end, the program exits with the code in the table.
#[test]
#[ignore = "needs a recording engine attached (chronos_tests::engine::attached_engine)"]
fn recording_to_exit_ends_with_the_known_exit_code() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let engine = attached_engine();
    let session = engine
        .record(&RecordRequest::new(&s.binary))
        .unwrap_or_else(|e| panic!("{NEEDS_ENGINE}: {e}"));
    let stats = session.stats();
    session.close().expect("close");
    assert_eq!(stats.exit_code, Some(s.table.exit_code));
}

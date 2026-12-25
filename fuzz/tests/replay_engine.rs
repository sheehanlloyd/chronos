//! The replay lane against the real recorder, for one pinned seed.
//!
//! The clean run must pass every stage with strict verification of every
//! step. Each engine-backed known-bad mode must fail at the stage that is
//! supposed to catch it, write an artifact directory, and fail in exactly
//! the same way when the seed is run again.
//!
//! The full curated list is run with the `chronos-fuzz` binary
//! (`--lane replay --curated`); this test keeps the lane's self-checks in
//! the ordinary test suite. On hosts other than AArch64 Linux the tests
//! are reported as ignored: nothing is recorded there.

use std::time::Duration;

use chronos_fuzz::replay::{
    run_replay_case, run_replay_lane, KnownBad, LaneResult, ReplayConfig, Stage, Verdict,
};
use chronos_fuzz::replay_gen::{generate_replay_program, CASE_SOURCE_NAME};
use chronos_fuzz::Toolchain;
use chronos_tests::engine::{attached_engine, Boundary};
use chronos_tests::{aarch64_linux_only, process_test_guard, LeakCheck};

/// Small enough to verify in seconds, and it has two intermediate marks.
const PINNED_SEED: u64 = 11;

fn config(dir: &std::path::Path, known_bad: Option<KnownBad>) -> ReplayConfig {
    ReplayConfig {
        toolchain: Toolchain::default(),
        work_dir: dir.join("work"),
        artifacts_dir: dir.join("artifacts"),
        timeout: Duration::from_secs(60),
        compile_only: false,
        standalone_only: false,
        known_bad,
        extra_cflags: Vec::new(),
        verbose: false,
        checkpoint_interval: None,
    }
}

#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn pinned_seed_passes_every_stage_with_every_step_verified() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let leaks = LeakCheck::start().expect("leak check");
    let dir = tempfile::tempdir().unwrap();
    let engine = attached_engine();
    let report = run_replay_case(&config(dir.path(), None), engine.as_ref(), PINNED_SEED);
    assert_eq!(report.verdict, Verdict::Pass, "{:?}", report.failure);
    assert_eq!(
        report.stages_passed,
        [
            Stage::Compile,
            Stage::Standalone,
            Stage::Record,
            Stage::Observe,
            Stage::Verify
        ]
    );
    let e = report.engine.expect("engine stages ran");
    let program = generate_replay_program(PINNED_SEED);
    assert_eq!(e.marks_checked as usize, program.marks.len() + 1);
    assert_eq!(e.verified_points, e.total_steps + 1);
    assert_eq!(e.by_boundary.values().sum::<u64>(), e.total_steps + 1);
    assert_eq!(e.by_boundary[&Boundary::Start], 1);
    assert_eq!(e.by_boundary[&Boundary::Final], 1);
    assert!(e.by_boundary[&Boundary::Checkpoint] >= 1);
    assert_eq!(
        (e.mismatching_fields, e.acquisition_errors, e.retries),
        (0, 0, 0)
    );
    println!(
        "replay seed {PINNED_SEED}: steps={} checkpoint_interval={} marks={} verified_points={} by_class={:?}",
        e.total_steps,
        e.checkpoint_interval,
        e.marks_checked,
        e.verified_points,
        e.by_boundary
            .iter()
            .map(|(b, n)| (b.name(), *n))
            .collect::<Vec<_>>()
    );
    leaks.finish().expect("no process left behind");
}

#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn each_engine_backed_known_bad_mode_fails_and_reproduces_from_the_seed() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let engine = attached_engine();
    for (mode, stage, field) in [
        (KnownBad::ExpectedMark, Stage::Observe, "var:chk"),
        (KnownBad::Observation, Stage::Observe, "var:chk"),
        (KnownBad::Replay, Stage::Verify, "reg:x0"),
    ] {
        let mut runs = Vec::new();
        for _ in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            let cfg = config(dir.path(), Some(mode));
            let summary = run_replay_lane(&cfg, engine.as_ref(), [PINNED_SEED], || true);
            let case = &summary.cases[0];
            assert_eq!(case.verdict, Verdict::Fail, "{mode:?} was not detected");
            let failure = case.failure.clone().expect("failure");
            assert_eq!(failure.stage, stage, "{mode:?}: {}", failure.reason);
            assert!(failure.first_differing_step.is_some(), "{mode:?}");
            assert_eq!(
                failure.mismatches.len(),
                1,
                "{mode:?}: {:?}",
                failure.mismatches
            );
            assert_eq!(failure.mismatches[0].field, field, "{mode:?}");
            // The self-test passes because the defect was caught.
            assert_eq!(summary.result(), LaneResult::Pass, "{mode:?}");

            let artifact = case.artifact_dir.clone().expect("artifact directory");
            assert!(artifact.join(CASE_SOURCE_NAME).is_file());
            assert!(artifact.join("repro.txt").is_file());
            let doc: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(artifact.join("artifact.json")).expect("artifact.json"),
            )
            .expect("json");
            assert_eq!(doc["seed_decimal"], PINNED_SEED);
            assert_eq!(doc["stage"], stage.name());
            assert_eq!(doc["known_bad"], mode.name());
            assert_eq!(doc["engine"], "chronos-record");
            assert_eq!(
                doc["first_differing_step"],
                failure.first_differing_step.unwrap()
            );
            assert_eq!(doc["mismatches"][0]["field"], field);
            assert!(doc["compiler"]["version"]
                .as_str()
                .is_some_and(|v| !v.is_empty()));
            assert!(doc["rustc_version"]
                .as_str()
                .is_some_and(|v| v.starts_with("rustc ")));
            println!(
                "known-bad {}: FAILED at {} stage, step {}, {} expected {} actual {}; artifact written",
                mode.name(),
                failure.stage.name(),
                failure.first_differing_step.unwrap(),
                failure.mismatches[0].field,
                failure.mismatches[0].expected,
                failure.mismatches[0].actual
            );
            runs.push((
                failure.stage,
                failure.first_differing_step,
                failure.mismatches,
            ));
        }
        assert_eq!(runs[0], runs[1], "{mode:?} did not reproduce from the seed");
    }
}

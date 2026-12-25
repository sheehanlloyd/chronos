//! Replay-lane tests that need no debugger.
//!
//! The compile and standalone stages run for real with the host C
//! compiler. The engine stages run against a scripted fake engine, which
//! is enough to check the lane's own logic: that it looks at the right
//! lines, notices wrong values, reports the first differing step, writes
//! artifacts, and never counts a missing engine as a pass.

use std::time::Duration;

use chronos_fuzz::replay::{
    check_with_engine, leftover_case_dirs, repro_command, run_replay_case, run_replay_lane,
    write_artifact, CaseFailure, KnownBad, LaneResult, ReplayCase, ReplayConfig, Stage, Verdict,
};
use chronos_fuzz::replay_gen::{
    generate_replay_program, ReplayProgram, CASE_SOURCE_NAME, CURATED_SEEDS,
};
use chronos_fuzz::Toolchain;
use chronos_tests::engine::fake::{FakeEngine, Timeline};
use chronos_tests::engine::{Fault, Location, UnwiredEngine};
use chronos_tests::obs::FieldMismatch;
use chronos_tests::process_test_guard;

fn config(dir: &std::path::Path) -> ReplayConfig {
    ReplayConfig {
        toolchain: Toolchain::default(),
        work_dir: dir.join("work"),
        artifacts_dir: dir.join("artifacts"),
        timeout: Duration::from_secs(20),
        compile_only: false,
        standalone_only: false,
        known_bad: None,
        extra_cflags: Vec::new(),
        verbose: false,
        checkpoint_interval: None,
    }
}

/// A scripted recording in which every mark is reached once, in order,
/// with the checksum the generator expects.
fn faithful_timeline(program: &ReplayProgram) -> Timeline {
    let marks: Vec<_> = program.all_marks().collect();
    let total = 100 * marks.len() as u64;
    let mut t = Timeline::with_steps(total);
    for (i, m) in marks.iter().enumerate() {
        let step = 100 * (i as u64 + 1);
        t.arrive(
            step,
            Location::line(CASE_SOURCE_NAME, m.line),
            &[("chk", &m.value.to_string())],
        );
    }
    t
}

fn case_without_binary(program: ReplayProgram) -> ReplayCase {
    ReplayCase {
        program,
        dir: "/nonexistent".into(),
        source: "/nonexistent/case.c".into(),
        binary: "/nonexistent/case".into(),
    }
}

#[test]
fn faithful_engine_passes_all_engine_stages_and_is_closed() {
    let program = generate_replay_program(5);
    let engine = FakeEngine::new(faithful_timeline(&program));
    let case = case_without_binary(program.clone());
    let report = check_with_engine(&engine, &case, None, None).expect("faithful recording passes");
    assert_eq!(report.marks_checked as usize, program.marks.len() + 1);
    assert_eq!(report.total_steps, 100 * (program.marks.len() as u64 + 1));
    assert_eq!(report.verified_points, report.total_steps + 1);
    assert_eq!(
        report.by_boundary.values().sum::<u64>(),
        report.verified_points
    );
    // Recorded once with the engine's interval to learn the length, then
    // again with the interval chosen for it; both sessions were closed.
    assert_eq!(report.checkpoint_interval, 16);
    assert_eq!(engine.counters.records.get(), 2);
    assert_eq!(engine.counters.closes.get(), 2);

    // With an explicit interval there is a single recording.
    let engine = FakeEngine::new(faithful_timeline(&program));
    let report = check_with_engine(&engine, &case, None, Some(64)).expect("passes");
    assert_eq!(report.checkpoint_interval, 64);
    assert_eq!(engine.counters.records.get(), 1);
    assert_eq!(engine.counters.closes.get(), 1);
}

#[test]
fn wrong_value_at_a_mark_fails_observe_with_step_and_fields() {
    let program = generate_replay_program(5);
    let mut timeline = faithful_timeline(&program);
    // The engine shows a different checksum from the second mark on.
    let second = &program.marks[1];
    timeline.arrive(
        200,
        Location::line(CASE_SOURCE_NAME, 9_999),
        &[("chk", &second.value.wrapping_add(7).to_string())],
    );
    let engine = FakeEngine::new(timeline);
    let failure = check_with_engine(&engine, &case_without_binary(program.clone()), None, None)
        .expect_err("a wrong value must fail");
    assert_eq!(failure.stage, Stage::Observe);
    assert!(!failure.not_wired);
    assert_eq!(failure.first_differing_step, Some(200));
    assert_eq!(
        failure.mismatches,
        [FieldMismatch {
            field: "var:chk".into(),
            expected: second.value.to_string(),
            actual: second.value.wrapping_add(7).to_string(),
        }]
    );
    assert_eq!(
        engine.counters.closes.get(),
        engine.counters.records.get(),
        "every session closed on failure"
    );
}

#[test]
fn a_mark_that_is_never_reached_fails_observe() {
    let program = generate_replay_program(5);
    let mut timeline = faithful_timeline(&program);
    timeline.steps[100].at.clear();
    let engine = FakeEngine::new(timeline);
    let failure =
        check_with_engine(&engine, &case_without_binary(program), None, None).unwrap_err();
    assert_eq!(failure.stage, Stage::Observe);
    assert!(
        failure.reason.contains("never reached"),
        "{}",
        failure.reason
    );
}

#[test]
fn injected_faults_are_caught_at_their_stage() {
    let program = generate_replay_program(9);
    let engine = FakeEngine::new(faithful_timeline(&program));
    let case = case_without_binary(program);

    let failure = check_with_engine(&engine, &case, Some(KnownBad::Observation), None).unwrap_err();
    assert_eq!(failure.stage, Stage::Observe);
    assert_eq!(failure.first_differing_step, Some(100));
    assert_eq!(failure.mismatches[0].field, "var:chk");

    let failure = check_with_engine(&engine, &case, Some(KnownBad::Replay), None).unwrap_err();
    assert_eq!(failure.stage, Stage::Verify);
    let total = 100 * (case.program.marks.len() as u64 + 1);
    assert_eq!(failure.first_differing_step, Some(total / 2));
    assert!(!failure.mismatches.is_empty());
}

#[test]
fn missing_engine_is_reported_as_not_wired_never_as_a_pass() {
    let program = generate_replay_program(3);
    let failure = check_with_engine(&UnwiredEngine, &case_without_binary(program), None, None)
        .expect_err("no engine, no pass");
    assert!(failure.not_wired);
    assert_eq!(failure.stage, Stage::Record);
    assert!(failure.reason.contains("engine oracle not wired"));
}

#[test]
fn engine_refusal_is_a_failure_not_a_skip() {
    let program = generate_replay_program(3);
    let mut engine = FakeEngine::new(faithful_timeline(&program));
    engine.refuse = Some("target imports `read`".into());
    let failure =
        check_with_engine(&engine, &case_without_binary(program), None, None).unwrap_err();
    assert_eq!(failure.stage, Stage::Record);
    assert!(!failure.not_wired);
    assert!(failure.reason.contains("refused"));
}

#[test]
fn artifact_holds_everything_needed_to_look_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.known_bad = Some(KnownBad::Observation);
    let program = generate_replay_program(0x2a);
    let failure = CaseFailure {
        stage: Stage::Observe,
        not_wired: false,
        reason: "value differs".into(),
        first_differing_step: Some(1234),
        mismatches: vec![FieldMismatch {
            field: "var:chk".into(),
            expected: "1".into(),
            actual: "2".into(),
        }],
    };
    let out = write_artifact(&cfg, "fake", &program, &failure).expect("artifact written");
    assert_eq!(out, cfg.artifacts_dir.join("replay-seed-000000000000002a"));

    // The source is kept byte for byte.
    assert_eq!(
        std::fs::read_to_string(out.join(CASE_SOURCE_NAME)).unwrap(),
        program.source
    );
    let repro = std::fs::read_to_string(out.join("repro.txt")).unwrap();
    assert_eq!(
        repro.trim(),
        "cargo run -p chronos-fuzz -- --lane replay --repro 0x2a --known-bad observation"
    );
    assert_eq!(
        repro.trim(),
        repro_command(0x2a, Some(KnownBad::Observation))
    );

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("artifact.json")).unwrap()).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["lane"], "replay");
    assert_eq!(doc["seed"], "0x000000000000002a");
    assert_eq!(doc["seed_decimal"], 42);
    assert_eq!(doc["engine"], "fake");
    assert_eq!(doc["known_bad"], "observation");
    assert_eq!(doc["stage"], "observe");
    assert_eq!(doc["first_differing_step"], 1234);
    assert_eq!(doc["mismatches"][0]["field"], "var:chk");
    assert_eq!(doc["mismatches"][0]["expected"], "1");
    assert_eq!(doc["mismatches"][0]["actual"], "2");
    assert_eq!(doc["expected"]["exit_code"], program.exit_code);
    assert_eq!(doc["expected"]["stdout"], program.stdout);
    let marks = doc["expected"]["marks"].as_array().unwrap();
    assert_eq!(marks.len(), program.marks.len() + 1);
    assert_eq!(marks.last().unwrap()["name"], "final");
    assert_eq!(marks[0]["value_decimal"], program.marks[0].value);
    assert_eq!(doc["compiler"]["command"], "gcc");
    assert!(doc["compiler"]["version"].as_str().unwrap().len() > 3);
    let flags: Vec<&str> = doc["compiler"]["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(flags.contains(&"-O0") && flags.contains(&"-g"));
    assert!(doc["rustc_version"].as_str().unwrap().starts_with("rustc "));
    assert_eq!(doc["source_file"], CASE_SOURCE_NAME);
    assert_eq!(
        doc["snippet_kinds"].as_array().unwrap().len(),
        program.kinds.len()
    );
}

#[test]
fn real_compile_and_standalone_run_match_the_generator() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.standalone_only = true;
    let summary = run_replay_lane(&cfg, &UnwiredEngine, CURATED_SEEDS, || true);
    assert_eq!(summary.cases.len(), CURATED_SEEDS.len());
    for case in &summary.cases {
        assert_eq!(
            case.verdict,
            Verdict::Pass,
            "seed {}: {:?}",
            case.seed,
            case.failure
        );
        assert_eq!(case.stages_passed, [Stage::Compile, Stage::Standalone]);
    }
    assert_eq!(summary.result(), LaneResult::Pass);
    let text = summary.render();
    assert!(text.contains("REPLAY NOT EXERCISED"), "{text}");
    assert!(text.contains("replay not exercised"), "{text}");
    assert!(
        leftover_case_dirs(&cfg.work_dir).is_empty(),
        "passing cases leave nothing"
    );
    assert!(
        !cfg.artifacts_dir.exists(),
        "no artifacts for passing cases"
    );
}

#[test]
fn without_an_engine_the_lane_is_incomplete_with_exit_code_two() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let summary = run_replay_lane(&cfg, &UnwiredEngine, [1, 2], || true);
    for case in &summary.cases {
        assert_eq!(case.verdict, Verdict::NotWired);
        assert_eq!(case.stages_passed, [Stage::Compile, Stage::Standalone]);
    }
    assert_eq!(summary.result(), LaneResult::Incomplete);
    assert_eq!(summary.result().exit_code(), 2);
    let text = summary.render();
    assert!(text.contains("INCOMPLETE"), "{text}");
    assert!(text.contains("engine oracle not wired"), "{text}");
    assert!(!text.contains("result    : PASS"), "{text}");
}

#[test]
fn known_bad_standalone_fails_every_case_and_leaves_artifacts() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.standalone_only = true;
    cfg.known_bad = Some(KnownBad::Standalone);
    let summary = run_replay_lane(&cfg, &UnwiredEngine, [1, 2, 3], || true);
    for case in &summary.cases {
        assert_eq!(case.verdict, Verdict::Fail);
        let failure = case.failure.as_ref().unwrap();
        assert_eq!(failure.stage, Stage::Standalone);
        let fields: Vec<&str> = failure
            .mismatches
            .iter()
            .map(|m| m.field.as_str())
            .collect();
        assert!(fields.contains(&"stdout"), "{fields:?}");
        let artifact = case.artifact_dir.as_ref().unwrap();
        assert!(artifact.join("artifact.json").is_file());
        assert!(artifact.join(CASE_SOURCE_NAME).is_file());
    }
    // Every deliberate defect was caught, so the self-test passes.
    assert_eq!(summary.result(), LaneResult::Pass);
    assert!(summary.render().contains("CAUGHT"));

    // The same seeds without the defect pass: the failure came from the
    // defect and reproduces from the seed alone.
    cfg.known_bad = None;
    let clean = run_replay_lane(&cfg, &UnwiredEngine, [1, 2, 3], || true);
    assert_eq!(clean.result(), LaneResult::Pass);
}

#[test]
fn full_lane_with_a_scripted_engine_passes_and_catches_each_known_bad_mode() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let seed = 6;
    let engine = FakeEngine::new(faithful_timeline(&generate_replay_program(seed)));

    let cfg = config(dir.path());
    let report = run_replay_case(&cfg, &engine, seed);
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
    assert!(report.total_steps.is_some());

    for (mode, stage) in [
        (KnownBad::ExpectedMark, Stage::Observe),
        (KnownBad::Observation, Stage::Observe),
        (KnownBad::Replay, Stage::Verify),
    ] {
        let mut cfg = config(dir.path());
        cfg.known_bad = Some(mode);
        let summary = run_replay_lane(&cfg, &engine, [seed], || true);
        let case = &summary.cases[0];
        assert_eq!(case.verdict, Verdict::Fail, "{mode:?}");
        let failure = case.failure.as_ref().unwrap();
        assert_eq!(failure.stage, stage, "{mode:?}");
        assert!(failure.first_differing_step.is_some(), "{mode:?}");
        assert!(case
            .artifact_dir
            .as_ref()
            .unwrap()
            .join("artifact.json")
            .is_file());
        assert_eq!(summary.result(), LaneResult::Pass, "{mode:?} self-test");
    }
}

#[test]
fn a_known_bad_run_that_is_not_caught_fails_the_self_test() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let seed = 6;
    // An engine that ignores faults cannot be told apart from a broken
    // check; the self-test has to fail. The fake always honours faults,
    // so model the miss with a standalone-only run of an engine-level mode.
    let engine = FakeEngine::new(faithful_timeline(&generate_replay_program(seed)));
    let mut cfg = config(dir.path());
    cfg.known_bad = Some(KnownBad::Observation);
    cfg.standalone_only = true;
    let summary = run_replay_lane(&cfg, &engine, [seed], || true);
    assert_eq!(summary.cases[0].verdict, Verdict::Pass);
    assert_eq!(summary.result(), LaneResult::Fail);
    assert!(summary.render().contains("MISSED"));
}

#[test]
fn a_buggy_engine_fails_the_normal_lane() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let seed = 4;
    let mut engine = FakeEngine::new(faithful_timeline(&generate_replay_program(seed)));
    engine.built_in_fault = Some(Fault::CorruptReplay { step: 150 });
    let cfg = config(dir.path());
    let summary = run_replay_lane(&cfg, &engine, [seed], || true);
    let case = &summary.cases[0];
    assert_eq!(case.verdict, Verdict::Fail);
    assert_eq!(case.failure.as_ref().unwrap().stage, Stage::Verify);
    assert_eq!(
        case.failure.as_ref().unwrap().first_differing_step,
        Some(150)
    );
    assert_eq!(summary.result(), LaneResult::Fail);
    assert_eq!(summary.result().exit_code(), 1);
    let text = summary.render();
    assert!(text.contains("FAIL seed"), "{text}");
    assert!(text.contains("--repro 0x4"), "{text}");
}

#[test]
fn time_budget_stops_the_lane_but_one_case_always_runs() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.standalone_only = true;
    let summary = run_replay_lane(&cfg, &UnwiredEngine, 0..1000, || false);
    assert_eq!(summary.cases.len(), 1);
    let empty = run_replay_lane(&cfg, &UnwiredEngine, [], || true);
    assert_eq!(empty.result(), LaneResult::Fail, "no cases is not a pass");
}

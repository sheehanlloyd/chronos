//! The measurement loop and the report files, driven by a scripted
//! engine. No debugger is involved; what is checked is that the right
//! samples are taken, counted and written, and that a missing engine or
//! a leftover process is reported for what it is.

use std::cell::RefCell;

use chronos_bench::fixture::{Fixture, BENCH_SHORT};
use chronos_bench::meta;
use chronos_bench::plan::{seek_targets, Budgets, Mode};
use chronos_bench::report::{
    metric, standard_notes, summarize_samples, write_report, CleanupDoc, FixtureDoc, Report,
    Status, CSV_HEADER,
};
use chronos_bench::runner::{run, BenchError};
use chronos_tests::engine::fake::{FakeEngine, Timeline};
use chronos_tests::engine::{Engine, EngineError, RecordRequest, Session, UnwiredEngine};
use chronos_tests::process_test_guard;

fn fixture() -> Fixture {
    Fixture::resolve(&chronos_tests::workspace_root().unwrap(), BENCH_SHORT).unwrap()
}

fn budgets() -> Budgets {
    Budgets {
        seed: 9,
        iterations: 3,
        seek_samples: 10,
        reverse_samples: 6,
        checkpoint_interval: None,
        mode: Mode::Clean,
        concurrency: 1,
    }
}

/// A scripted recording shaped like bench_short: 16 arrivals at the
/// dense line, then one at the sparse line.
fn timeline(f: &Fixture) -> Timeline {
    let mut t = Timeline::with_steps(400);
    for i in 0..f.spec.dense_hits {
        t.arrive(20 + i * 14, f.dense(), &[]);
    }
    t.arrive(300, f.sparse(), &[]);
    t
}

fn count(samples: &[chronos_bench::report::Sample], name: &str) -> usize {
    samples.iter().filter(|s| s.metric == name).count()
}

#[test]
fn every_planned_sample_is_taken_in_every_iteration() {
    let _guard = process_test_guard();
    let f = fixture();
    let b = budgets();
    let engine = FakeEngine::new(timeline(&f));
    let out = run(&engine, &f, &b).expect("run");

    let iters = b.iterations as usize;
    assert_eq!(engine.counters.records.get(), u64::from(b.iterations));
    assert_eq!(engine.counters.closes.get(), u64::from(b.iterations));
    assert_eq!(out.cleanup.len(), iters);
    assert!(out.clean());

    for name in [
        metric::RECORD_WALL,
        metric::RECORD_THROUGHPUT,
        metric::TOTAL_STEPS,
        metric::CHECKPOINTS_RETAINED,
        metric::CHECKPOINT_RSS_SUM,
        metric::DEBUGGER_PEAK_RSS,
    ] {
        assert_eq!(count(&out.samples, name), iters, "{name}");
    }
    assert_eq!(
        count(&out.samples, metric::SEEK),
        iters * b.seek_samples as usize
    );
    // One sparse arrival, then the walk runs out.
    assert_eq!(count(&out.samples, metric::REVERSE_SPARSE), iters);
    assert_eq!(count(&out.samples, metric::REVERSE_SPARSE_NO_HIT), iters);
    // Sixteen dense arrivals, capped by the budget of six.
    assert_eq!(count(&out.samples, metric::REVERSE_DENSE), iters * 6);
    assert_eq!(count(&out.samples, metric::REVERSE_DENSE_NO_HIT), 0);

    // Seeks go to the seeded targets, in order.
    let targets: Vec<String> = seek_targets(b.seed, 400, b.seek_samples)
        .iter()
        .map(u64::to_string)
        .collect();
    let seen: Vec<&str> = out
        .samples
        .iter()
        .filter(|s| s.metric == metric::SEEK && s.iteration == 1)
        .map(|s| s.target.as_str())
        .collect();
    assert_eq!(seen, targets);

    // Reverse-continue lands on the scripted steps, latest first.
    let dense: Vec<&str> = out
        .samples
        .iter()
        .filter(|s| s.metric == metric::REVERSE_DENSE && s.iteration == 0)
        .map(|s| s.target.as_str())
        .collect();
    assert_eq!(dense, ["230", "216", "202", "188", "174", "160"]);
    let total = out
        .samples
        .iter()
        .find(|s| s.metric == metric::TOTAL_STEPS)
        .unwrap();
    assert_eq!((total.value, total.unit), (400, "steps"));
    assert!(out
        .samples
        .iter()
        .filter(|s| s.metric == metric::DEBUGGER_PEAK_RSS)
        .all(|s| s.value > 0 && s.unit == "kB"));
}

#[test]
fn a_recording_that_does_not_match_the_fixture_is_rejected() {
    let _guard = process_test_guard();
    let f = fixture();
    let mut t = timeline(&f);
    t.arrive(310, f.sparse(), &[]);
    let err = run(&FakeEngine::new(t), &f, &budgets()).unwrap_err();
    match err {
        BenchError::Sanity(msg) => assert!(msg.contains("sparse line was reached 2"), "{msg}"),
        other => panic!("expected a sanity error, got {other:?}"),
    }

    // With a budget large enough to walk every dense arrival, a wrong
    // dense count is noticed as well.
    let mut t = timeline(&f);
    t.steps[20].at.clear();
    let mut b = budgets();
    b.reverse_samples = 100;
    let err = run(&FakeEngine::new(t), &f, &b).unwrap_err();
    assert!(matches!(err, BenchError::Sanity(ref m) if m.contains("dense line was reached 15")));
}

#[test]
fn without_an_engine_nothing_is_measured() {
    let _guard = process_test_guard();
    let err = run(&UnwiredEngine, &fixture(), &budgets()).unwrap_err();
    assert_eq!(err, BenchError::NotWired);
    assert!(err.to_string().contains("not wired"));
}

/// An engine whose sessions leave a process behind when closed.
struct LeakyEngine {
    inner: FakeEngine,
    leaked: RefCell<Vec<std::process::Child>>,
}

impl Engine for LeakyEngine {
    fn name(&self) -> &str {
        "leaky"
    }

    fn record(&self, request: &RecordRequest) -> Result<Box<dyn Session>, EngineError> {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .map_err(|e| EngineError::Failed(e.to_string()))?;
        self.leaked.borrow_mut().push(child);
        self.inner.record(request)
    }
}

#[test]
fn a_process_left_behind_after_close_is_reported() {
    let _guard = process_test_guard();
    let f = fixture();
    let engine = LeakyEngine {
        inner: FakeEngine::new(timeline(&f)),
        leaked: RefCell::new(Vec::new()),
    };
    let mut b = budgets();
    b.iterations = 1;
    let out = run(&engine, &f, &b).expect("the run itself succeeds");
    let mut leaked = engine.leaked.borrow_mut();
    let pid = leaked[0].id() as i32;
    for child in leaked.iter_mut() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(!out.clean());
    assert_eq!(out.cleanup[0].leftover_pids, [pid]);
}

#[test]
fn report_files_carry_samples_budgets_and_host_description() {
    let _guard = process_test_guard();
    let f = fixture();
    let b = budgets();
    let out = run(&FakeEngine::new(timeline(&f)), &f, &b).unwrap();
    let host = meta::collect(None);
    let report = Report {
        schema: 1,
        tool: "chronos-bench",
        tool_version: "test",
        status: Status::Complete,
        error: None,
        engine: "fake".into(),
        command_line: vec!["chronos-bench".into(), "--fixture".into(), "short".into()],
        started_unix_s: 1,
        notes: standard_notes(&b, &host),
        budgets: b.clone(),
        fixture: FixtureDoc::from(&f),
        host,
        samples_file: "samples.csv",
        sample_count: out.samples.len(),
        metrics: summarize_samples(&out.samples),
        cleanup: CleanupDoc::from_iterations(&out.cleanup),
    };
    let dir = tempfile::tempdir().unwrap();
    write_report(dir.path(), &report, &out.samples).unwrap();

    let csv = std::fs::read_to_string(dir.path().join("samples.csv")).unwrap();
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some(CSV_HEADER));
    assert_eq!(lines.count(), out.samples.len());
    for line in csv.lines().skip(1) {
        assert_eq!(line.split(',').count(), 6, "{line}");
    }

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(json["schema"], 1);
    assert_eq!(json["status"], "complete");
    assert_eq!(json["command_line"][1], "--fixture");
    assert_eq!(json["budgets"]["mode"], "clean");
    assert_eq!(json["budgets"]["concurrency"], 1);
    assert_eq!(json["budgets"]["seed"], 9);
    assert_eq!(json["budgets"]["iterations"], 3);
    assert_eq!(json["budgets"]["seek_samples"], 10);
    assert_eq!(json["fixture"]["name"], "bench_short");
    assert_eq!(json["fixture"]["dense_hits"], 16);
    assert_eq!(json["sample_count"], out.samples.len());
    assert_eq!(json["cleanup"]["clean"], true);
    assert_eq!(json["metrics"]["seek"]["count"], 30);
    assert_eq!(json["metrics"]["seek"]["unit"], "ns");
    for key in ["min", "p50", "p95", "max", "mean"] {
        assert!(json["metrics"]["seek"][key].is_number(), "{key}");
    }
    assert_eq!(json["metrics"]["total_steps"]["p50"], 400);
    for key in [
        "uname_machine",
        "uname_release",
        "cpu_model",
        "cores",
        "glibc_version",
        "gcc_version",
        "rustc_version",
        "virtualization",
        "git_commit",
    ] {
        assert!(
            !json["host"][key].is_null() || key == "git_commit",
            "host.{key}"
        );
    }
    assert!(CleanupDoc::from_iterations(&[]).clean.is_none());
    let notes = json["notes"].as_array().unwrap();
    assert!(notes[0]
        .as_str()
        .unwrap()
        .contains("not a performance claim"));
    assert!(notes.iter().any(|n| n.as_str().unwrap().contains("clean")));
}

#[test]
fn stress_mode_is_recorded_in_the_report() {
    let _guard = process_test_guard();
    let b = Budgets {
        mode: Mode::Stress,
        concurrency: 4,
        ..budgets()
    };
    assert!(b.validate().is_ok());
    let json = serde_json::to_value(&b).unwrap();
    assert_eq!(json["mode"], "stress");
    assert_eq!(json["concurrency"], 4);
    let notes = standard_notes(&b, &meta::collect(None));
    assert!(notes
        .iter()
        .any(|n| n.contains("stress with 4 recorder(s)")));
}

//! The strict replay lane. This file is the required check of replay
//! fidelity.
//!
//! Every fixture below is recorded and then verified at **every** execution
//! point: stride 1, with the start, the end and every checkpoint boundary
//! included, one reconstruction per point. Any mismatching field or any
//! failure to acquire a point's state fails the test. Nothing is retried.
//! The number of points in each boundary class is computed here from the
//! checkpoint steps and the engine's report must equal it.
//!
//! The four `*_fails_strict*` tests prove the lane can fail: a persistently wrong
//! observation, a replay process whose register was really changed, an
//! unavailable state and an intermittent mismatch each fail it, and the
//! unavailable state is reported as an acquisition error rather than as a
//! mismatch or as zeroes.
//!
//! Repeated attempts exist only in `diagnostic_retry_report`, which is
//! ignored by default, never asserts a pass, and prints how many retries were
//! needed, and in the diagnostic half of the intermittent-mismatch test, which asserts that a pass
//! reached by retrying is not a strict pass. The repeated strict measurement
//! lives in `replay_soak.rs` (`soak`).
//!
//! With `CHRONOS_EVIDENCE_DIR` set, each fixture's counts are written to
//! `<dir>/strict/<fixture>.json` and each fault test's to `<dir>/strict/<test name>.json`.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod common;

use chronos_record::{
    BoundaryClass, FaultPlan, FidelityReport, Recorder, RecordingEnd, VerifyMode, VerifyOptions,
};
use common::example;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Where a recording stops.
#[derive(Clone, Copy)]
enum Until {
    /// `file:line`.
    Line(&'static str, u64),
    /// The line of `/* POINT: end */` in examples/obs_state.c.
    ObsStateEnd,
    /// The target's exit: the final point is a terminal point.
    Exit,
}

/// Every fixture that is supposed to record. The first five are the named
/// fixtures; the rest are the other examples the engine tests record.
const FIXTURES: [(&str, Until); 9] = [
    ("loop_counter", Until::Line("loop_counter.c", 10)),
    ("recursion", Until::Line("recursion.c", 15)),
    ("counter_read", Until::Line("counter_read.c", 12)),
    ("use_after_free", Until::Line("use_after_free.c", 25)),
    ("obs_state", Until::ObsStateEnd),
    ("global_state", Until::Line("global_state.c", 14)),
    ("cross_file", Until::Line("cross_file_a.c", 8)),
    ("same_name", Until::Line("main.c", 11)),
    ("exit_code", Until::Exit),
];

const CLASSES: [(BoundaryClass, &str); 6] = [
    (BoundaryClass::Start, "start"),
    (BoundaryClass::Checkpoint, "checkpoint"),
    (BoundaryClass::BeforeCheckpoint, "before_checkpoint"),
    (BoundaryClass::AfterCheckpoint, "after_checkpoint"),
    (BoundaryClass::Interior, "interior"),
    (BoundaryClass::Final, "final"),
];

const STRICT: VerifyOptions = VerifyOptions {
    stride: 1,
    mode: VerifyMode::Strict,
    include_boundaries: true,
};

fn obs_state_end_line() -> u64 {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop();
    path.pop();
    path.push("examples/obs_state.c");
    let source = std::fs::read_to_string(&path).expect("obs_state.c");
    source
        .lines()
        .position(|l| l.contains("POINT: end "))
        .expect("POINT: end") as u64
        + 1
}

fn record(name: &str) -> Recorder {
    let (_, until) = FIXTURES
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("unknown fixture {name}"));
    let program = example(name);
    match *until {
        Until::Line(file, line) => Recorder::record_until(&program, &[], file, line),
        Until::ObsStateEnd => {
            Recorder::record_until(&program, &[], "obs_state.c", obs_state_end_line())
        }
        Until::Exit => Recorder::record(&program, &[]),
    }
    .unwrap_or_else(|e| panic!("record {name}: {e}"))
}

/// How many points of a recording fall in each boundary class, computed here
/// from the checkpoint steps alone (precedence: start, final, checkpoint,
/// before, after, interior) so the engine's counts are checked against an
/// independent statement of the rule.
fn census(total: u64, checkpoints: &[u64]) -> BTreeMap<BoundaryClass, u64> {
    let is_cp = |s: u64| checkpoints.contains(&s);
    let mut out = BTreeMap::new();
    for step in 0..=total {
        let class = if step == 0 {
            BoundaryClass::Start
        } else if step == total {
            BoundaryClass::Final
        } else if is_cp(step) {
            BoundaryClass::Checkpoint
        } else if is_cp(step + 1) {
            BoundaryClass::BeforeCheckpoint
        } else if is_cp(step - 1) {
            BoundaryClass::AfterCheckpoint
        } else {
            BoundaryClass::Interior
        };
        *out.entry(class).or_insert(0) += 1;
    }
    out
}

fn counts(by: &BTreeMap<BoundaryClass, u64>) -> String {
    CLASSES
        .iter()
        .map(|(c, name)| format!("{name}={}", by.get(c).copied().unwrap_or(0)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The only outcome that passes the strict lane: a strict-mode pass in which
/// every point matched on its single attempt.
fn passes_strict_lane(report: &FidelityReport) -> bool {
    report.mode == VerifyMode::Strict
        && report.passed()
        && report.first_attempt_clean()
        && report.retries == 0
}

/// What a report is called in the logs. A diagnostic run is never called a
/// pass, whatever it found.
fn describe(report: &FidelityReport) -> String {
    let mut troubled: Vec<u64> = report
        .mismatches
        .iter()
        .map(|m| m.step)
        .chain(report.acquisition_errors.iter().map(|(s, _)| *s))
        .collect();
    troubled.sort_unstable();
    troubled.dedup();
    let recovered = troubled
        .iter()
        .filter(|s| !report.failed_points.contains(s))
        .count();
    match report.mode {
        VerifyMode::Strict if passes_strict_lane(report) => "STRICT PASS".to_string(),
        VerifyMode::Strict => format!(
            "STRICT FAIL ({} point(s) failed: {} mismatching field(s), {} acquisition error(s))",
            report.failed_points.len(),
            report.mismatches.len(),
            report.acquisition_errors.len()
        ),
        VerifyMode::Diagnostic { max_attempts } => format!(
            "DIAGNOSTIC (up to {max_attempts} attempts; not a strict-lane result): \
             {recovered} point(s) matched after {} retries, {} point(s) never matched",
            report.retries,
            report.failed_points.len()
        ),
    }
}

/// JSON members describing where the test ran: kernel release, platform
/// vendor, and whether the CPU is QEMU's software model (implementer 0x00).
fn environment_json() -> String {
    let read = |p: &str| {
        std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let cpuinfo = read("/proc/cpuinfo");
    let emulated = cpuinfo
        .lines()
        .any(|l| l.starts_with("CPU implementer") && l.trim_end().ends_with("0x00"));
    format!(
        "  \"environment\": {{\n    \"arch\": \"{}\",\n    \"kernel\": \"{}\",\n    \
         \"platform_vendor\": \"{}\",\n    \"software_emulated_cpu\": {emulated},\n    \
         \"real_arm64_hardware\": \"{}\"\n  }},\n",
        std::env::consts::ARCH,
        read("/proc/sys/kernel/osrelease"),
        read("/sys/class/dmi/id/sys_vendor"),
        if emulated { "no" } else { "not determined" }
    )
}

/// Record what a fault test saw: the deliberate fault and how the lane
/// reported it.
fn write_fault_evidence(name: &str, fault: &str, reports: &[&FidelityReport]) {
    let Some(dir) = std::env::var_os("CHRONOS_EVIDENCE_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir).join("strict");
    std::fs::create_dir_all(&dir).expect("evidence dir");
    let mut json = String::from("{\n");
    let _ = writeln!(json, "  \"test\": \"replay_fidelity::{name}\",");
    json.push_str(&environment_json());
    let _ = writeln!(json, "  \"fixture\": \"loop_counter\",");
    let _ = writeln!(json, "  \"deliberate_fault\": \"{fault}\",");
    let _ = writeln!(json, "  \"runs\": [");
    for (i, report) in reports.iter().enumerate() {
        let comma = if i + 1 < reports.len() { "," } else { "" };
        let _ = writeln!(
            json,
            "    {{ \"mode\": \"{}\", \"points_checked\": {}, \"failed_points\": {}, \
             \"mismatching_fields\": {}, \"acquisition_errors\": {}, \"retries\": {}, \
             \"passes_strict_lane\": {}, \"reported_as\": \"{}\" }}{comma}",
            match report.mode {
                VerifyMode::Strict => "strict".to_string(),
                VerifyMode::Diagnostic { max_attempts } =>
                    format!("diagnostic (up to {max_attempts} attempts)"),
            },
            report.points_checked,
            report.failed_points.len(),
            report.mismatches.len(),
            report.acquisition_errors.len(),
            report.retries,
            passes_strict_lane(report),
            describe(report)
        );
    }
    let _ = writeln!(json, "  ]");
    json.push_str("}\n");
    std::fs::write(dir.join(format!("{name}.json")), json).expect("write evidence");
}

fn write_evidence(name: &str, rec: &Recorder, report: &FidelityReport) {
    let Some(dir) = std::env::var_os("CHRONOS_EVIDENCE_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir).join("strict");
    std::fs::create_dir_all(&dir).expect("evidence dir");
    let stats = rec.stats();
    let mut json = String::from("{\n");
    let _ = writeln!(
        json,
        "  \"test\": \"replay_fidelity::strict_every_point_{name}\","
    );
    json.push_str(&environment_json());
    let _ = writeln!(json, "  \"fixture\": \"{name}\",");
    let _ = writeln!(json, "  \"mode\": \"strict\",");
    let _ = writeln!(json, "  \"stride\": 1,");
    let _ = writeln!(json, "  \"boundaries_included\": true,");
    let _ = writeln!(json, "  \"attempts_per_point\": 1,");
    let _ = writeln!(json, "  \"total_steps\": {},", stats.total_steps);
    let _ = writeln!(
        json,
        "  \"final_point\": \"{}\",",
        match rec.recording_end() {
            RecordingEnd::StopLocation => "live (stop location)".to_string(),
            RecordingEnd::Exited { code } => format!("terminal (exit status {code})"),
        }
    );
    let _ = writeln!(json, "  \"checkpoints\": {},", stats.checkpoints);
    let _ = writeln!(
        json,
        "  \"checkpoint_interval\": {},",
        rec.options().checkpoint_interval
    );
    let _ = writeln!(json, "  \"timer_reads\": {},", stats.timer_reads);
    let _ = writeln!(json, "  \"syscall_steps\": {},", stats.syscall_steps);
    let _ = writeln!(json, "  \"points_checked\": {},", report.points_checked);
    let _ = writeln!(json, "  \"points_by_boundary\": {{");
    for (i, (class, label)) in CLASSES.iter().enumerate() {
        let comma = if i + 1 < CLASSES.len() { "," } else { "" };
        let _ = writeln!(
            json,
            "    \"{label}\": {}{comma}",
            report.by_boundary.get(class).copied().unwrap_or(0)
        );
    }
    let _ = writeln!(json, "  }},");
    let _ = writeln!(
        json,
        "  \"mismatching_fields\": {},",
        report.mismatches.len()
    );
    let _ = writeln!(
        json,
        "  \"acquisition_errors\": {},",
        report.acquisition_errors.len()
    );
    let _ = writeln!(json, "  \"failed_points\": {},", report.failed_points.len());
    let _ = writeln!(json, "  \"retries\": {},", report.retries);
    let _ = writeln!(json, "  \"strict_pass\": {}", passes_strict_lane(report));
    json.push_str("}\n");
    std::fs::write(dir.join(format!("{name}.json")), json).expect("write evidence");
}

/// Record `name`, verify it strictly at every point and require a clean
/// result with the expected number of points in every boundary class.
fn strict_pass(name: &str) {
    let mut rec = record(name);
    let total = rec.total_steps();
    let checkpoints = rec.checkpoint_steps();
    let report = rec
        .verify(STRICT)
        .unwrap_or_else(|e| panic!("verify {name}: {e}"));
    println!(
        "strict {name}: steps={total} checkpoints={} points={} [{}] mismatching_fields={} \
         acquisition_errors={} retries={} final={:?} -> {}",
        checkpoints.len(),
        report.points_checked,
        counts(&report.by_boundary),
        report.mismatches.len(),
        report.acquisition_errors.len(),
        report.retries,
        rec.recording_end(),
        describe(&report)
    );
    write_evidence(name, &rec, &report);

    assert_eq!(
        report.points_checked,
        total + 1,
        "{name}: every point checked"
    );
    assert_eq!(
        report.by_boundary,
        census(total, &checkpoints),
        "{name}: points per boundary class"
    );
    assert_eq!(report.by_boundary.values().sum::<u64>(), total + 1);
    assert_eq!(report.retries, 0, "{name}: strict never retries");
    assert!(
        passes_strict_lane(&report),
        "{name}: strict replay verification failed: {} mismatching fields, {} acquisition errors, \
         first: {:?} {:?}",
        report.mismatches.len(),
        report.acquisition_errors.len(),
        report.mismatches.first(),
        report.acquisition_errors.first()
    );
    // Exactly one start and one final point, and one checkpoint-class point
    // per checkpoint other than those at step 0 and at the final step.
    assert_eq!(report.by_boundary[&BoundaryClass::Start], 1);
    assert_eq!(report.by_boundary[&BoundaryClass::Final], 1);
    let inner_checkpoints = checkpoints
        .iter()
        .filter(|c| **c != 0 && **c != total)
        .count() as u64;
    assert_eq!(
        report
            .by_boundary
            .get(&BoundaryClass::Checkpoint)
            .copied()
            .unwrap_or(0),
        inner_checkpoints
    );
    // A recording that spans several checkpoints exercises every class, so
    // the pass is not vacuous at checkpoint boundaries.
    if total > 200 {
        for (class, label) in CLASSES {
            assert!(
                report.by_boundary.get(&class).copied().unwrap_or(0) >= 1,
                "{name}: no {label} point was checked"
            );
        }
    }
    // Verification does not move the session.
    assert_eq!(rec.current_step(), total);
}

#[test]
fn strict_every_point_loop_counter() {
    strict_pass("loop_counter");
}

#[test]
fn strict_every_point_recursion() {
    strict_pass("recursion");
}

#[test]
fn strict_every_point_counter_read() {
    // The timer-read path: replay must re-inject the recorded counter values.
    let rec = record("counter_read");
    assert!(rec.timer_read_count() >= 1, "no timer read was recorded");
    drop(rec);
    strict_pass("counter_read");
}

#[test]
fn strict_every_point_use_after_free() {
    strict_pass("use_after_free");
}

#[test]
fn strict_every_point_obs_state() {
    strict_pass("obs_state");
}

#[test]
fn strict_every_point_global_state() {
    strict_pass("global_state");
}

#[test]
fn strict_every_point_cross_file() {
    strict_pass("cross_file");
}

#[test]
fn strict_every_point_same_name() {
    strict_pass("same_name");
}

#[test]
fn strict_every_point_exit_code() {
    // Recorded to exit: the final point is terminal and is checked by
    // requiring replay to exit there with the recorded status.
    let rec = record("exit_code");
    assert_eq!(rec.recording_end(), RecordingEnd::Exited { code: 7 });
    drop(rec);
    strict_pass("exit_code");
}

// ---- the lane can fail ------------------------------------------------------

/// A step in the middle of `loop_counter` that replay executes to arrive at
/// (not step 0 and not a checkpoint step), and the first checkpoint after it.
fn replayed_step(rec: &Recorder) -> (u64, u64) {
    let total = rec.total_steps();
    let checkpoints = rec.checkpoint_steps();
    let step = (total / 2..total)
        .find(|s| !checkpoints.contains(s))
        .expect("a replayed step");
    let next = checkpoints
        .iter()
        .copied()
        .find(|c| *c > step)
        .unwrap_or(total + 1);
    (step, next)
}

/// (a) A state that is wrong on every read fails strict, as a mismatch.
#[test]
fn persistently_wrong_observation_fails_strict() {
    let mut rec = record("loop_counter");
    let total = rec.total_steps();
    let (step, _) = replayed_step(&rec);
    rec.inject_fault(FaultPlan::PerturbRegister {
        step,
        reg: 5,
        xor: 0x10,
        attempts: None,
    });
    let report = rec.verify(STRICT).expect("verify");
    let strict_report = report.clone();
    println!(
        "wrong observation (x5 misread at step {step} on every read): {}",
        describe(&report)
    );
    assert!(!passes_strict_lane(&report));
    assert!(!report.passed());
    assert_eq!(report.points_checked, total + 1);
    assert_eq!(report.failed_points, [step]);
    assert_eq!(report.first_failed_step(), Some(step));
    assert_eq!(report.mismatches.len(), 1);
    let m = &report.mismatches[0];
    assert_eq!((m.step, m.field.as_str(), m.attempt), (step, "x5", 1));
    assert_eq!(m.expected ^ m.actual, 0x10);
    assert!(report.acquisition_errors.is_empty());
    assert_eq!(report.retries, 0);

    // More attempts do not help a persistently wrong state.
    let report = rec
        .verify(VerifyOptions {
            mode: VerifyMode::Diagnostic { max_attempts: 3 },
            ..STRICT
        })
        .expect("verify");
    println!("wrong observation, diagnostic: {}", describe(&report));
    assert_eq!(report.failed_points, [step]);
    assert_eq!(report.mismatches.len(), 3);
    assert_eq!(report.retries, 2);
    assert!(!passes_strict_lane(&report));
    write_fault_evidence(
        "persistently_wrong_observation_fails_strict",
        &format!("x5 misread at step {step} on every state read"),
        &[&strict_report, &report],
    );
}

/// (a) Real damage to the replayed process fails strict at the damaged step
/// and at the steps after it that replay reaches with the damage, and
/// nowhere before it or after the next checkpoint.
#[test]
fn corrupted_replay_fails_strict() {
    let mut rec = record("loop_counter");
    let (step, next_checkpoint) = replayed_step(&rec);
    // x27 is callee-saved and not used by this code, so the flipped bit
    // stays visible instead of being overwritten.
    rec.inject_fault(FaultPlan::CorruptReplayAt {
        step,
        reg: 27,
        xor: 1,
    });
    let report = rec.verify(STRICT).expect("verify");
    println!(
        "damaged replay (x27 damaged in the replay process at step {step}, next checkpoint {next_checkpoint}): {}; failed points {:?}",
        describe(&report),
        report.failed_points
    );
    write_fault_evidence(
        "corrupted_replay_fails_strict",
        &format!("low bit of x27 flipped in the replay process after replay step {step}"),
        &[&report],
    );
    assert!(!passes_strict_lane(&report));
    assert_eq!(report.first_failed_step(), Some(step));
    assert!(report
        .mismatches
        .iter()
        .any(|m| m.step == step && m.field == "x27" && m.expected ^ m.actual == 1));
    assert!(
        report
            .failed_points
            .iter()
            .all(|s| (step..next_checkpoint).contains(s)),
        "{:?}",
        report.failed_points
    );
    assert_eq!(report.retries, 0);
}

/// (b) A state that cannot be read fails strict as an acquisition error. It
/// is not a mismatch and it is not compared as zeroes.
#[test]
fn unavailable_state_fails_strict_as_an_acquisition_error() {
    let mut rec = record("loop_counter");
    let total = rec.total_steps();
    let (step, _) = replayed_step(&rec);
    rec.inject_fault(FaultPlan::FailReadAt { step });
    let report = rec.verify(STRICT).expect("verify");
    println!(
        "unavailable state (state read at step {step} fails): {}",
        describe(&report)
    );
    write_fault_evidence(
        "unavailable_state_fails_strict_as_an_acquisition_error",
        &format!("every state read at step {step} fails"),
        &[&report],
    );
    assert!(!passes_strict_lane(&report));
    assert!(!report.passed());
    assert_eq!(report.points_checked, total + 1);
    assert_eq!(report.failed_points, [step]);
    assert_eq!(report.acquisition_errors.len(), 1);
    let (at, message) = &report.acquisition_errors[0];
    assert_eq!(*at, step);
    assert!(message.contains("state read"), "{message}");
    assert!(
        report.mismatches.is_empty(),
        "an unavailable state must not be compared: {:?}",
        report.mismatches
    );
    assert!(!report.first_attempt_clean());
    assert_eq!(report.retries, 0);
}

/// (c) A mismatch that happens only on the first read fails strict every
/// time, although a second attempt would match. The diagnostic run of the
/// same fault says "matched after 1 retries" and is not a strict pass.
#[test]
fn intermittent_mismatch_fails_strict_and_diagnostic_only_reports_it() {
    let fault = |step| FaultPlan::PerturbRegister {
        step,
        reg: 5,
        xor: 0x10,
        attempts: Some(1),
    };
    let mut seen = Vec::new();
    let mut strict_reports = Vec::new();
    for _ in 0..3 {
        let mut rec = record("loop_counter");
        let (step, _) = replayed_step(&rec);
        rec.inject_fault(fault(step));
        let report = rec.verify(STRICT).expect("verify");
        println!(
            "intermittent mismatch (x5 misread at step {step}, first read only): {}",
            describe(&report)
        );
        assert!(!passes_strict_lane(&report));
        assert!(!report.passed());
        assert_eq!(report.failed_points, [step]);
        assert_eq!(report.mismatches.len(), 1);
        assert_eq!(report.retries, 0);
        assert!(report.acquisition_errors.is_empty());
        let m = &report.mismatches[0];
        // Register contents differ from one recording to the next: this
        // code never writes x5, so it holds whatever process start-up left
        // there, and that was a different 64-bit value in every run. The
        // runs are therefore compared by what went wrong, not by the
        // absolute values.
        seen.push((m.step, m.field.clone(), m.expected ^ m.actual, m.attempt));
        strict_reports.push(report);
    }
    assert_eq!(seen[0], (seen[0].0, "x5".to_string(), 0x10, 1));
    assert!(
        seen.windows(2).all(|w| w[0] == w[1]),
        "not deterministic: {seen:?}"
    );

    // The same fault under the diagnostic mode: the second attempt matches.
    let mut rec = record("loop_counter");
    let (step, _) = replayed_step(&rec);
    rec.inject_fault(fault(step));
    let report = rec
        .verify(VerifyOptions {
            mode: VerifyMode::Diagnostic { max_attempts: 3 },
            ..STRICT
        })
        .expect("verify");
    let text = describe(&report);
    println!("intermittent mismatch, diagnostic: {text}");
    assert!(report.failed_points.is_empty());
    assert_eq!(report.retries, 1);
    assert_eq!(report.mismatches.len(), 1);
    assert_eq!(
        (report.mismatches[0].step, report.mismatches[0].attempt),
        (step, 1)
    );
    assert!(!report.first_attempt_clean());
    assert!(
        text.contains("1 point(s) matched after 1 retries"),
        "{text}"
    );
    assert!(text.starts_with("DIAGNOSTIC"), "{text}");
    let mut all: Vec<&FidelityReport> = strict_reports.iter().collect();
    all.push(&report);
    write_fault_evidence(
        "intermittent_mismatch_fails_strict_and_diagnostic_only_reports_it",
        &format!("x5 misread at step {step} on the first state read only"),
        &all,
    );
    assert!(
        !passes_strict_lane(&report),
        "a match after a retry is not a strict pass"
    );
}

// ---- diagnostic, not a pass/fail check ---------------------------------------------------

/// Diagnostic only: verify every fixture allowing several attempts per point
/// and print how many retries were needed. It asserts nothing about the
/// outcome and is never part of a required lane. Run it with
/// `CHRONOS_DIAG_ATTEMPTS=<n> cargo test -p chronos-record --test replay_fidelity
/// diagnostic_retry_report -- --ignored --nocapture`.
#[test]
#[ignore = "diagnostic: allows retries and reports them; not a pass/fail check"]
fn diagnostic_retry_report() {
    let max_attempts = std::env::var("CHRONOS_DIAG_ATTEMPTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let only = std::env::var("CHRONOS_DIAG_FIXTURES").ok();
    for (name, _) in FIXTURES {
        if only
            .as_ref()
            .is_some_and(|list| !list.split(',').any(|n| n == name))
        {
            continue;
        }
        let mut rec = record(name);
        let report = rec
            .verify(VerifyOptions {
                mode: VerifyMode::Diagnostic { max_attempts },
                ..STRICT
            })
            .expect("verify");
        println!(
            "diagnostic {name}: steps={} points={} [{}] retries={} -> {}",
            rec.total_steps(),
            report.points_checked,
            counts(&report.by_boundary),
            report.retries,
            describe(&report)
        );
    }
}

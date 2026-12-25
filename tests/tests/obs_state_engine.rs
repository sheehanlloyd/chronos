//! The debugger-side checks of the `obs_state` observation fixture.
//!
//! These record `examples/build/obs_state` with the real engine and
//! compare what the debugger shows (printed variables, registers, flags)
//! with `tests/fixtures/obs_state.expect.json`. The table holds values
//! known in advance from the program text; it does not come from the
//! replay routine, so agreement here is not replay agreeing with itself.
//!
//! On hosts other than AArch64 Linux every test here is reported as
//! ignored, with the reason "not run on this architecture"; nothing is
//! recorded there and nothing is counted as passed.
//!
//! Set `CHRONOS_EVIDENCE_DIR` to have the observed counts written as
//! JSON (see `evidence/` in the repository).

use std::collections::BTreeMap;
use std::path::PathBuf;

use chronos_tests::engine::{
    attached_engine, goto_hit, observe, replayed_step_near, Boundary, EngineError, Fault, Location,
    RecordRequest,
};
use chronos_tests::fixture_check::{
    check_fixture, mutations_for, prove_engine_faults_are_caught, CaughtBy, CheckOptions,
    FixtureReport,
};
use chronos_tests::obs::{compare, obs_state_flag_damage, scan_points, Expectations, Mutation};
use chronos_tests::{
    aarch64_linux_only, environment_note, example_fixture, process_test_guard, workspace_root,
    write_evidence, LeakCheck,
};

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
    .unwrap_or_else(|e| panic!("checking obs_state: {e}"))
}

fn point(subject: &Subject, name: &str) -> Location {
    let line = scan_points(&subject.source)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, l)| l)
        .unwrap_or_else(|| panic!("no POINT marker {name}"));
    Location::line("obs_state.c", line)
}

fn by_name<V: Copy>(map: &BTreeMap<Boundary, V>) -> BTreeMap<&'static str, V> {
    map.iter().map(|(b, n)| (b.name(), *n)).collect()
}

/// Every arrival at every named point and symbol shows the values in the
/// table, by both routes (breakpoint + continue from the start, and a
/// seek from the end), and strict verification of the same recording is
/// clean.
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn recording_matches_the_table_at_every_named_point() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let leaks = LeakCheck::start().expect("leak check");
    let s = subject();
    let report = check(&s, &CheckOptions::default());

    println!(
        "obs_state: {} steps, {} arrivals observed by 2 routes, {} field comparisons, {} disagreements",
        report.total_steps,
        report.arrivals_checked,
        report.comparisons(),
        report.disagreements.len()
    );
    println!(
        "obs_state: comparisons by field: {:?}",
        report.comparisons_by_field
    );
    println!(
        "obs_state: arrivals by boundary class: {:?}",
        by_name(&report.arrivals_by_boundary)
    );
    println!("obs_state: strict verify: {}", report.verify.summary_line());

    assert!(
        report.disagreements.is_empty(),
        "{:#?}",
        report.disagreements
    );
    assert!(report.verify.strict_pass(), "{:?}", report.verify);
    assert_eq!(report.verify.points_checked, report.total_steps + 1);
    assert_eq!(report.verify.retries, 0);
    let expected_arrivals: usize =
        s.table.points.iter().map(|p| p.hits.len()).sum::<usize>() + s.table.symbol_points.len();
    assert_eq!(expected_arrivals, 62, "9 single + 48 loop + 5 probe labels");
    assert_eq!(report.arrivals_checked as usize, expected_arrivals);
    // 7 variables, 3 registers and 4 flags are compared, and how often
    // follows from the table: each arrival twice.
    let c = &report.comparisons_by_field;
    assert_eq!(c.len(), 14);
    assert_eq!(c["var:obs_global"], 2 * 57);
    assert_eq!(c["var:obs_local"], 2 * 57);
    assert_eq!(c["var:obs_marker"], 2 * 57);
    assert_eq!(c["var:node->id"], 2 * 56);
    assert_eq!(c["var:node->delta"], 2 * 56);
    assert_eq!(c["var:node->acc"], 2 * 56);
    assert_eq!(c["var:i"], 2 * 48);
    assert_eq!(c["reg:x9"], 2 * 5);
    assert_eq!(c["reg:x10"], 2 * 5);
    assert_eq!(c["reg:x11"], 2);
    for flag in ["flag:n", "flag:z", "flag:c", "flag:v"] {
        assert_eq!(c[flag], 2 * 5);
    }
    assert_eq!(
        report.arrivals_by_boundary.get(&Boundary::Final).copied(),
        Some(1),
        "the last named point is the end of the recording"
    );
    // Several hundred to a few thousand single-steps, as the fixture intends.
    assert!(
        (500..50_000).contains(&report.total_steps),
        "recorded {} steps",
        report.total_steps
    );
    leaks.finish().expect("no process left behind");

    write_evidence(
        "obs_state/obs_state_table.json",
        &serde_json::json!({
            "test": "obs_state_engine::recording_matches_the_table_at_every_named_point",
            "environment": environment_note(),
            "total_steps": report.total_steps,
            "arrivals_observed": report.arrivals_checked,
            "routes_per_arrival": 2,
            "field_comparisons": report.comparisons(),
            "comparisons_by_field": report.comparisons_by_field,
            "arrivals_by_boundary": by_name(&report.arrivals_by_boundary),
            "disagreements": report.disagreements.len(),
            "strict_verify": report.verify,
        }),
    )
    .expect("evidence");
}

/// Step 0, the first recorded point, shows the program's initial values.
/// (The table's first named point is a few instructions later; at step 0
/// only the two globals have a defined value.)
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn step_zero_shows_the_initial_globals() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let engine = attached_engine();
    let mut session = engine
        .record(&RecordRequest::new(&s.binary).until(point(&s, "end")))
        .expect("record");
    session.seek(0).expect("seek to step 0");
    assert_eq!(session.current_step(), 0);
    assert_eq!(session.print("obs_global").expect("print").trim(), "7");
    assert_eq!(session.print("obs_marker").expect("print").trim(), "0");
    let stats = session.stats();
    assert_eq!(
        Boundary::classify(0, stats.total_steps, &stats.checkpoint_steps),
        Boundary::Start
    );
    assert_eq!(stats.checkpoint_steps.first(), Some(&0));
    session.close().expect("close");
}

/// Named points are also observed exactly at, one step before and one
/// step after a checkpoint. The checkpoint interval is chosen from the
/// step of a real arrival so each case is hit on purpose.
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn points_at_and_next_to_checkpoint_boundaries_match_the_table() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let baseline = check(
        &s,
        &CheckOptions {
            skip_verify: true,
            ..CheckOptions::default()
        },
    );
    assert!(baseline.disagreements.is_empty());
    // For each case, candidates are a loop arrival and a checkpoint
    // interval between 16 and 256 that would put a checkpoint exactly at,
    // one step after, or one step before the arrival's step in the
    // baseline recording. A recording made with another interval can be a
    // step or two shorter (see step_count.rs in chronos-record), so the
    // arrival's class is read from the new recording, and the next
    // candidate is tried if the arrival did not land where intended. Every
    // recording made on the way must agree with the table.
    let candidates = |offset: i64| -> Vec<(u32, u64)> {
        baseline
            .arrival_steps
            .iter()
            .filter(|(name, hit, _)| name == "loop_body" && (8..=40).contains(hit))
            .filter_map(|(_, hit, step)| {
                let checkpoint = step.checked_add_signed(offset)?;
                (16..=256u64)
                    .find(|d| checkpoint % d == 0)
                    .map(|d| (*hit, d))
            })
            .take(6)
            .collect()
    };
    let mut evidence = Vec::new();
    for (offset, what, class) in [
        (0, "at", Boundary::Checkpoint),
        (1, "just before", Boundary::BeforeCheckpoint),
        (-1, "just after", Boundary::AfterCheckpoint),
    ] {
        let mut found = None;
        for (hit, interval) in candidates(offset) {
            let report = check(
                &s,
                &CheckOptions {
                    fault: None,
                    checkpoint_interval: Some(interval),
                    skip_verify: true,
                },
            );
            assert!(
                report.disagreements.is_empty(),
                "interval {interval}: {:#?}",
                report.disagreements
            );
            assert_eq!(report.arrivals_checked, 62);
            let step = report
                .arrival_steps
                .iter()
                .find(|(name, h, _)| name == "loop_body" && *h == hit)
                .map(|(_, _, step)| *step)
                .expect("the arrival exists in this recording");
            let checkpoints: Vec<u64> = (0..=report.total_steps)
                .step_by(interval as usize)
                .collect();
            if Boundary::classify(step, report.total_steps, &checkpoints) == class {
                found = Some((hit, step, interval, report));
                break;
            }
            println!(
                "obs_state, checkpoint every {interval} steps: loop_body#{hit} is at step {step}, \
                 not {what} a checkpoint in this recording; trying the next candidate"
            );
        }
        let (hit, step, interval, report) =
            found.unwrap_or_else(|| panic!("no recording puts a loop arrival {what} a checkpoint"));
        println!(
            "obs_state, checkpoint every {interval} steps: loop_body#{hit} at step {step} is {what} a checkpoint; \
             arrivals by class {:?}; {} comparisons, {} disagreements",
            by_name(&report.arrivals_by_boundary),
            report.comparisons(),
            report.disagreements.len(),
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
        assert!(
            report
                .arrivals_by_boundary
                .get(&class)
                .copied()
                .unwrap_or(0)
                >= 1,
            "{:?}",
            report.arrivals_by_boundary
        );
        evidence.push(serde_json::json!({
            "checkpoint_interval": interval,
            "arrival": format!("loop_body#{hit}"),
            "arrival_step": step,
            "position": what,
            "arrivals_observed": report.arrivals_checked,
            "arrivals_by_boundary": by_name(&report.arrivals_by_boundary),
            "field_comparisons": report.comparisons(),
            "disagreements": report.disagreements.len(),
            "strict_verify": "not run in this test; see the strict lane",
        }));
    }
    write_evidence(
        "obs_state/obs_state_checkpoint_boundaries.json",
        &serde_json::json!({
            "test": "obs_state_engine::points_at_and_next_to_checkpoint_boundaries_match_the_table",
            "environment": environment_note(),
            "runs": evidence,
        }),
    )
    .expect("evidence");
}

/// Real damage to the replayed process, one observed field at a time,
/// makes the check fail and name that field. Seven variables are damaged
/// in memory and caught by the table comparison; three registers and
/// four flags are damaged in the replayed registers, which the engine
/// itself refuses to show, with strict verification naming the field.
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn real_damage_to_each_observed_field_is_caught() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let engine = attached_engine();
    let prove = |interval: Option<u64>| {
        prove_engine_faults_are_caught(
            engine.as_ref(),
            &s.table,
            &s.binary,
            &s.source,
            interval,
            &obs_state_flag_damage,
        )
    };
    // A register can only be damaged at a step replay executes. If a
    // probe label happens to sit on a checkpoint with the default
    // interval, record with another one; this picks a recording in which
    // the fault can be applied, it does not repeat a comparison.
    let rows = match prove(None) {
        Err(EngineError::Unsupported(why)) => {
            println!("default checkpoint interval not usable ({why}); using 61");
            prove(Some(61))
        }
        other => other,
    }
    .unwrap_or_else(|e| panic!("mutation matrix: {e}"));
    for r in &rows {
        println!(
            "mutation {:<16} at {}#{} step {} ({}): {} -> caught by {:?}; {}",
            r.field,
            r.place,
            r.hit,
            r.step,
            r.boundary.name(),
            r.damage,
            r.caught_by,
            r.evidence
        );
    }
    assert_eq!(rows.len(), 14, "7 variables, 3 registers, 4 flags");
    let missed: Vec<_> = rows.iter().filter(|r| r.caught_by.is_none()).collect();
    assert!(missed.is_empty(), "{missed:#?}");
    let by_table = rows
        .iter()
        .filter(|r| r.caught_by == Some(CaughtBy::TableComparison))
        .count();
    let by_engine = rows
        .iter()
        .filter(|r| r.caught_by == Some(CaughtBy::EnginePublishCheck))
        .count();
    assert_eq!((by_table, by_engine), (7, 7));
    for r in &rows {
        let is_var = r.field.starts_with("var:");
        assert_eq!(
            r.caught_by == Some(CaughtBy::TableComparison),
            is_var,
            "{r:?}"
        );
    }
    write_evidence(
        "obs_state/obs_state_mutations.json",
        &serde_json::json!({
            "test": "obs_state_engine::real_damage_to_each_observed_field_is_caught",
            "environment": environment_note(),
            "kind": "engine fault (real damage to the replayed process)",
            "mutations": rows.len(),
            "caught_by_table_comparison": by_table,
            "caught_by_engine_publish_check": by_engine,
            "not_caught": 0,
            "rows": rows,
        }),
    )
    .expect("evidence");
}

/// Comparator self-test, not an engine fault: the state the real engine
/// shows at a real arrival is changed in one field after it was read,
/// and the table comparison must report exactly that field. This is the
/// only way a wrong register or flag can reach the comparison at all,
/// because the engine does not show a position whose registers differ
/// from the recording.
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn comparator_self_test_reports_exactly_the_changed_field() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let engine = attached_engine();
    let mut session = engine
        .record(&RecordRequest::new(&s.binary).until(point(&s, "end")))
        .expect("record");

    let loop_hit = &s.table.point("loop_body").expect("loop_body").hits[1];
    let probe_v = s
        .table
        .symbol_points
        .iter()
        .find(|p| p.symbol == "obs_probe_v")
        .expect("obs_probe_v");
    let mut tried = Vec::new();
    for (at, hit, expected) in [
        (point(&s, "loop_body"), 2, &loop_hit.observation),
        (
            Location::Symbol("obs_probe_v".into()),
            1,
            &probe_v.observation,
        ),
    ] {
        goto_hit(session.as_mut(), &at, hit)
            .expect("go to arrival")
            .expect("arrival exists");
        let actual = observe(session.as_mut(), expected).expect("observe");
        assert!(compare(expected, &actual).is_empty());
        for m in Mutation::all_for(expected) {
            let mut changed = actual.clone();
            assert!(m.apply(&mut changed));
            let diff = compare(expected, &changed);
            assert_eq!(diff.len(), 1, "{m:?}: {diff:?}");
            assert_eq!(diff[0].field, m.field());
            tried.push(m.field());
        }
    }
    session.close().expect("close");
    tried.sort();
    let mut all: Vec<String> = mutations_for(&s.table)
        .iter()
        .map(Mutation::field)
        .collect();
    all.sort();
    assert_eq!(tried, all, "every observed field was changed once");
    println!(
        "comparator self-test (not an engine fault): {} fields changed after the read, each reported alone: {tried:?}",
        tried.len()
    );
    write_evidence(
        "obs_state/obs_state_comparator_self_test.json",
        &serde_json::json!({
            "test": "obs_state_engine::comparator_self_test_reports_exactly_the_changed_field",
            "environment": environment_note(),
            "kind": "comparator self-test, not engine fault",
            "fields_changed": tried,
            "each_reported_alone": true,
        }),
    )
    .expect("evidence");
}

/// A disturbed replay fails strict verification at the disturbed step.
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn a_disturbed_replay_fails_strict_verification() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let s = subject();
    let engine = attached_engine();
    let mut session = engine
        .record(&RecordRequest::new(&s.binary).until(point(&s, "end")))
        .expect("record");
    let stats = session.stats();
    let step = replayed_step_near(&stats, stats.total_steps / 2).expect("a replayed step");
    session
        .inject_fault(&Fault::CorruptReplay { step })
        .expect("inject");
    let report = session.verify_strict().expect("verify");
    session.close().expect("close");
    println!(
        "obs_state with x0 damaged at step {step}: {}",
        report.summary_line()
    );
    assert!(!report.strict_pass());
    assert_eq!(report.first_differing_step(), Some(step));
    assert!(report
        .mismatches
        .iter()
        .any(|m| m.step == step && m.field == "x0"));
    assert_eq!(report.retries, 0);
}

/// Recorded to the end, the program exits with the code in the table,
/// and the terminal point has no state to read: every read there is the
/// typed "no live state" error, never zeroes. One step earlier the final
/// values are still readable.
#[test]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_os = "linux")),
    ignore = "not run on this architecture: the recording engine exists only on aarch64-linux"
)]
fn recording_to_exit_ends_at_a_terminal_point_with_the_known_exit_code() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let leaks = LeakCheck::start().expect("leak check");
    let s = subject();
    let engine = attached_engine();
    let mut session = engine
        .record(&RecordRequest::new(&s.binary))
        .expect("record to exit");
    let stats = session.stats();
    let total = stats.total_steps;
    assert_eq!(stats.exit_code, Some(s.table.exit_code));
    assert_eq!(stats.live_pid, None, "no process at the terminal point");
    assert_eq!(session.current_step(), total);

    let terminal = EngineError::NoLiveState {
        step: total,
        code: s.table.exit_code,
    };
    assert_eq!(session.print("obs_global").unwrap_err(), terminal);
    assert_eq!(session.registers().unwrap_err(), terminal);

    // The last live point: the program's final values (the ones it
    // checks itself before printing).
    session.seek(total - 1).expect("seek to the last live step");
    assert_eq!(
        session.print("obs_global").expect("print").trim(),
        "1756462706745837610"
    );
    assert!(session.registers().is_ok());
    assert!(session.stats().live_pid.is_some());

    // Back at the terminal point the reads are refused again.
    session.seek(total).expect("seek to the terminal point");
    assert_eq!(session.print("obs_marker").unwrap_err(), terminal);
    assert_eq!(session.stats().live_pid, None);

    println!(
        "obs_state recorded to exit: {total} steps, exit code {:?}, {} system-call steps, reads at step {total}: {terminal}",
        stats.exit_code, stats.syscall_steps
    );
    session.close().expect("close");
    leaks.finish().expect("no process left behind");
    write_evidence(
        "obs_state/obs_state_terminal.json",
        &serde_json::json!({
            "test": "obs_state_engine::recording_to_exit_ends_at_a_terminal_point_with_the_known_exit_code",
            "environment": environment_note(),
            "total_steps": total,
            "exit_code": stats.exit_code,
            "syscall_steps": stats.syscall_steps,
            "read_at_terminal_point": terminal.to_string(),
            "last_live_step": total - 1,
        }),
    )
    .expect("evidence");
}

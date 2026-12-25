//! Checks on the `obs_state` observation fixture that need no debugger:
//! the committed expectation table, the source markers and a real run of
//! the program must all tell the same story.
//!
//! The debugger-side half (record the fixture, stop at each point and
//! compare) builds on the same table once the engine API is available.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use chronos_tests::obs::{
    compare, obs_state_model, parse_obs_trace, scan_points, Expectations, Mutation, Observation,
    OBS_STATE_POINTS,
};
use chronos_tests::{process_test_guard, workspace_root, Watchdog};

fn source_path() -> PathBuf {
    workspace_root()
        .expect("workspace root")
        .join("examples/obs_state.c")
}

fn table_path() -> PathBuf {
    workspace_root()
        .expect("workspace root")
        .join("tests/fixtures/obs_state.expect.json")
}

fn committed_table() -> Expectations {
    Expectations::load(&table_path()).expect("load obs_state.expect.json")
}

/// The C compiler to use, with the flags examples/Makefile uses.
fn cc_command() -> Command {
    let mut cmd = Command::new(std::env::var("CC").unwrap_or_else(|_| "gcc".to_string()));
    cmd.args(["-g", "-O0", "-fno-omit-frame-pointer", "-Wall"]);
    if cfg!(target_arch = "aarch64") {
        cmd.arg("-mbranch-protection=none");
    }
    cmd
}

fn build(extra: &[&str], out: &std::path::Path) {
    let mut cmd = cc_command();
    cmd.args(extra).arg("-o").arg(out).arg(source_path());
    let res = Watchdog::new(Duration::from_secs(120))
        .run_command(cmd)
        .expect("run the C compiler");
    assert!(
        res.status.success(),
        "obs_state.c failed to compile: {}",
        String::from_utf8_lossy(&res.stderr)
    );
}

/// The committed JSON is exactly what the model produces. Regenerate
/// with `CHRONOS_BLESS=1 cargo test -p chronos-tests --test b2_obs_state`.
#[test]
fn committed_table_matches_the_model() {
    let model = obs_state_model();
    if std::env::var_os("CHRONOS_BLESS").is_some() {
        std::fs::write(table_path(), model.to_json()).expect("write table");
    }
    let committed = std::fs::read_to_string(table_path()).expect("read table");
    assert_eq!(
        committed,
        model.to_json(),
        "tests/fixtures/obs_state.expect.json is stale; rerun with CHRONOS_BLESS=1"
    );
}

/// Every point in the table is marked in the source exactly once, in the
/// same order, and the source has no markers the table does not know.
#[test]
fn source_markers_and_table_agree() {
    let src = std::fs::read_to_string(source_path()).expect("read obs_state.c");
    let found = scan_points(&src);
    let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, OBS_STATE_POINTS);

    let table = committed_table();
    let table_names: Vec<&str> = table.points.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(table_names, names);
    assert!(table.point(&table.record_until).is_some());

    // Markers sit on distinct, increasing lines.
    for pair in found.windows(2) {
        assert!(pair[0].1 < pair[1].1, "{pair:?}");
    }
    // Every symbol point is defined as a global label in the source.
    for sp in &table.symbol_points {
        assert!(
            src.contains(&format!(".global {}\\n", sp.symbol))
                && src.contains(&format!("\"{}:\\n\"", sp.symbol)),
            "symbol point {} is not a global label in obs_state.c",
            sp.symbol
        );
    }
}

/// A plain build runs clean: the program's own checks pass and it prints
/// and exits as the table says.
#[test]
fn fixture_self_check_passes_when_run() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("obs_state");
    build(&[], &bin);
    let out = Watchdog::new(Duration::from_secs(30))
        .run_command(Command::new(&bin))
        .expect("run obs_state");
    let table = committed_table();
    assert_eq!(out.status.code(), Some(table.exit_code));
    assert_eq!(String::from_utf8_lossy(&out.stdout), table.stdout);
}

/// A trace build prints the state at every arrival at every point; that
/// output must match the table field for field.
#[test]
fn traced_run_matches_the_table() {
    let _guard = process_test_guard();
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("obs_state_trace");
    build(&["-DOBS_TRACE"], &bin);
    let out = Watchdog::new(Duration::from_secs(30))
        .run_command(Command::new(&bin))
        .expect("run obs_state trace build");
    assert_eq!(out.status.code(), Some(0));

    let table = committed_table();
    let records = parse_obs_trace(&String::from_utf8_lossy(&out.stdout));
    let expected_total: usize = table.points.iter().map(|p| p.hits.len()).sum();
    assert_eq!(records.len(), expected_total, "number of traced arrivals");

    let mut seen: BTreeMap<u32, usize> = BTreeMap::new();
    for (id, fields) in records {
        let point = &table.points[id as usize - 1];
        let hit_index = *seen.entry(id).and_modify(|n| *n += 1).or_insert(0);
        let expected = &point.hits[hit_index];
        assert_eq!(expected.hit as usize, hit_index + 1);
        let actual = Observation {
            vars: fields,
            ..Observation::default()
        };
        let diff = compare(&expected.observation, &actual);
        assert!(
            diff.is_empty(),
            "point {} hit {}: {diff:?}",
            point.name,
            expected.hit
        );
        // The trace reports nothing the table leaves out, either.
        assert_eq!(
            actual.vars.len(),
            expected.observation.vars.len(),
            "point {} hit {}: field sets differ",
            point.name,
            expected.hit
        );
    }
}

/// For every observation in the table, breaking any single field is
/// detected and blamed on that field. This is the property the engine
/// tests rely on when they inject a deliberate mismatch.
#[test]
fn a_deliberate_mismatch_in_any_field_is_caught() {
    let table = committed_table();
    let observations = table
        .points
        .iter()
        .flat_map(|p| p.hits.iter().map(|h| &h.observation))
        .chain(table.symbol_points.iter().map(|s| &s.observation));
    let mut checked = 0;
    for expected in observations {
        for m in Mutation::all_for(expected) {
            let mut actual = expected.clone();
            assert!(m.apply(&mut actual));
            let diff = compare(expected, &actual);
            assert_eq!(diff.len(), 1, "{m:?}: {diff:?}");
            assert_eq!(diff[0].field, m.field());
            checked += 1;
        }
    }
    // "start" has 3 fields (no heap object yet), the 8 other single-hit
    // points have 6,
    // the 48 loop arrivals have 7, and the 5 symbol points have their
    // registers plus 4 flags.
    assert_eq!(checked, 3 + 8 * 6 + 48 * 7 + (2 + 2 + 2 + 3 + 2) + 5 * 4);
}

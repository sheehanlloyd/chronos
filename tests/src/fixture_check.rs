//! Check a recording of an observation fixture against its table.
//!
//! [`check_fixture`] is the whole debugger-side test of a fixture such
//! as `obs_state`, written against the engine seam: record, visit every
//! arrival at every named point, compare what the engine reports with
//! the table, then run strict verification. Each arrival is looked at
//! twice, once after running forward to it from the start and once after
//! seeking straight to its step from the end of the recording, so both
//! ways of getting there have to agree with the table.
//!
//! [`prove_mismatches_are_caught`] turns the check around: for every
//! observed field it arms a fault that makes the engine misreport that
//! field and requires the check to fail and to blame that field.

use std::collections::BTreeSet;
use std::path::Path;

use crate::engine::{
    goto_hit, observe, Engine, EngineError, Fault, Location, RecordRequest, Session, VerifyReport,
};
use crate::obs::{compare, scan_points, Expectations, FieldMismatch, Mutation, Observation};

/// How an arrival was reached before it was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Forward from the start of the recording, stopping at breakpoints.
    ForwardFromStart,
    /// A direct seek to the step from the end of the recording.
    SeekFromEnd,
}

/// A place where the recording disagrees with the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    /// Point or symbol name.
    pub place: String,
    /// Arrival number, from 1.
    pub hit: u32,
    /// Step of the arrival, when it was found.
    pub step: Option<u64>,
    /// How the arrival was reached.
    pub route: Route,
    /// The differing fields; empty when the arrival itself is missing.
    pub mismatches: Vec<FieldMismatch>,
}

/// Where the observed arrivals fall relative to checkpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoundaryCoverage {
    /// Arrivals exactly at a checkpoint step.
    pub at: u32,
    /// Arrivals one step before a checkpoint step.
    pub just_before: u32,
    /// Arrivals one step after a checkpoint step.
    pub just_after: u32,
    /// All other arrivals.
    pub elsewhere: u32,
}

/// The outcome of checking one recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureReport {
    /// Steps in the recording.
    pub total_steps: u64,
    /// Arrivals that were observed (each one by both routes).
    pub arrivals_checked: u32,
    /// Step of every observed arrival, in table order.
    pub arrival_steps: Vec<(String, u32, u64)>,
    /// Everything that disagreed with the table.
    pub disagreements: Vec<Disagreement>,
    /// Arrivals by distance to the nearest checkpoint.
    pub boundaries: BoundaryCoverage,
    /// Result of strict verification.
    pub verify: VerifyReport,
}

impl FixtureReport {
    /// True when nothing disagreed and strict verification was clean.
    pub fn is_clean(&self) -> bool {
        self.disagreements.is_empty() && self.verify.is_clean()
    }

    /// Every field name that was reported as differing.
    pub fn blamed_fields(&self) -> BTreeSet<String> {
        self.disagreements
            .iter()
            .flat_map(|d| d.mismatches.iter().map(|m| m.field.clone()))
            .collect()
    }
}

/// Settings for [`check_fixture`].
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    /// A defect to arm right after recording.
    pub fault: Option<Fault>,
    /// Steps between checkpoints; `None` keeps the engine default.
    pub checkpoint_interval: Option<u64>,
}

fn base_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.to_string(), |n| n.to_string_lossy().to_string())
}

/// Record `binary` and compare it with `table`. `source` is the text of
/// the fixture's C file, used to find the lines of the named points.
pub fn check_fixture(
    engine: &dyn Engine,
    table: &Expectations,
    binary: &Path,
    source: &str,
    options: &CheckOptions,
) -> Result<FixtureReport, EngineError> {
    let file = base_name(&table.source);
    let lines = scan_points(source);
    let line_of = |name: &str| -> Result<u64, EngineError> {
        lines
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, l)| *l)
            .ok_or_else(|| EngineError::Failed(format!("no POINT marker `{name}` in {file}")))
    };

    let mut request =
        RecordRequest::new(binary).until(Location::line(&file, line_of(&table.record_until)?));
    request.checkpoint_interval = options.checkpoint_interval;
    let mut session = engine.record(&request)?;
    let result = check_session(session.as_mut(), table, &file, &line_of, options);
    let closed = session.close();
    let report = result?;
    closed?;
    Ok(report)
}

fn check_session(
    session: &mut dyn Session,
    table: &Expectations,
    file: &str,
    line_of: &dyn Fn(&str) -> Result<u64, EngineError>,
    options: &CheckOptions,
) -> Result<FixtureReport, EngineError> {
    let total_steps = session.total_steps();
    if let Some(fault) = &options.fault {
        session.inject_fault(fault)?;
    }

    // Every (place, arrival number, where, what to expect).
    let mut wanted: Vec<(String, u32, Location, &Observation)> = Vec::new();
    for point in &table.points {
        let at = Location::line(file, line_of(&point.name)?);
        for hit in &point.hits {
            wanted.push((point.name.clone(), hit.hit, at.clone(), &hit.observation));
        }
    }
    for sym in &table.symbol_points {
        wanted.push((
            sym.symbol.clone(),
            1,
            Location::Symbol(sym.symbol.clone()),
            &sym.observation,
        ));
    }

    let mut report = FixtureReport {
        total_steps,
        arrivals_checked: 0,
        arrival_steps: Vec::new(),
        disagreements: Vec::new(),
        boundaries: BoundaryCoverage::default(),
        verify: VerifyReport::default(),
    };
    let checkpoints: BTreeSet<u64> = session.stats().checkpoint_steps.into_iter().collect();

    for (place, hit, at, expected) in wanted {
        let mut step = goto_hit(session, &at, hit)?;
        if step.is_none() && place == table.record_until && hit == 1 {
            // The recording stops on arrival here, so it is the last step.
            session.seek(total_steps)?;
            step = Some(total_steps);
        }
        let Some(step) = step else {
            report.disagreements.push(Disagreement {
                place,
                hit,
                step: None,
                route: Route::ForwardFromStart,
                mismatches: Vec::new(),
            });
            continue;
        };
        report.arrivals_checked += 1;
        report.arrival_steps.push((place.clone(), hit, step));
        if checkpoints.contains(&step) {
            report.boundaries.at += 1;
        } else if checkpoints.contains(&(step + 1)) {
            report.boundaries.just_before += 1;
        } else if step > 0 && checkpoints.contains(&(step - 1)) {
            report.boundaries.just_after += 1;
        } else {
            report.boundaries.elsewhere += 1;
        }

        for route in [Route::ForwardFromStart, Route::SeekFromEnd] {
            if route == Route::SeekFromEnd {
                session.seek(total_steps)?;
                session.seek(step)?;
            }
            let mismatches = compare(expected, &observe(session, expected)?);
            if !mismatches.is_empty() {
                report.disagreements.push(Disagreement {
                    place: place.clone(),
                    hit,
                    step: Some(step),
                    route,
                    mismatches,
                });
            }
        }
    }

    report.verify = session.verify_strict()?;
    Ok(report)
}

/// One mutation for every distinct field the table observes anywhere.
pub fn mutations_for(table: &Expectations) -> Vec<Mutation> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let observations = table
        .points
        .iter()
        .flat_map(|p| p.hits.iter().map(|h| &h.observation))
        .chain(table.symbol_points.iter().map(|s| &s.observation));
    for obs in observations {
        for m in Mutation::all_for(obs) {
            if seen.insert(m.field()) {
                out.push(m);
            }
        }
    }
    out
}

/// A deliberate mismatch that went unnoticed or was blamed on nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissedMutation {
    /// The field that was misreported.
    pub field: String,
    /// Why the outcome does not count as caught.
    pub why: String,
}

/// For every observed field, record the fixture with a fault that makes
/// the engine misreport that field and require [`check_fixture`] to
/// fail and to name the field. Returns the mutations that were tried
/// and those that were not caught (empty when the check does its job).
pub fn prove_mismatches_are_caught(
    engine: &dyn Engine,
    table: &Expectations,
    binary: &Path,
    source: &str,
) -> Result<(Vec<Mutation>, Vec<MissedMutation>), EngineError> {
    let mutations = mutations_for(table);
    let mut missed = Vec::new();
    for m in &mutations {
        let options = CheckOptions {
            fault: Some(Fault::Misreport(m.clone())),
            checkpoint_interval: None,
        };
        let report = check_fixture(engine, table, binary, source, &options)?;
        if report.disagreements.is_empty() {
            missed.push(MissedMutation {
                field: m.field(),
                why: "the check passed although the field was misreported".to_string(),
            });
        } else if !report.blamed_fields().contains(&m.field()) {
            missed.push(MissedMutation {
                field: m.field(),
                why: format!(
                    "the check failed but blamed {:?} instead",
                    report.blamed_fields()
                ),
            });
        }
    }
    Ok((mutations, missed))
}

/// A scripted recording that agrees with `table`: arrivals are laid out
/// `stride` steps apart starting at `first_step`, symbol points follow
/// the last source point but one. For testing the checker itself.
pub fn faithful_timeline(
    table: &Expectations,
    source: &str,
    first_step: u64,
    stride: u64,
) -> crate::engine::fake::Timeline {
    use crate::engine::fake::Timeline;
    let file = base_name(&table.source);
    let lines = scan_points(source);
    let arrivals: u64 = table
        .points
        .iter()
        .map(|p| p.hits.len() as u64)
        .sum::<u64>()
        + table.symbol_points.len() as u64;
    let last = first_step + stride * (arrivals - 1);
    let mut timeline = Timeline::with_steps(last);
    let mut step = first_step;
    let end_index = table.points.len() - 1;
    for (index, point) in table.points.iter().enumerate() {
        if index == end_index {
            // Symbol points sit between the last two source points.
            for sym in &table.symbol_points {
                timeline.arrive(step, Location::Symbol(sym.symbol.clone()), &[]);
                let regs = &mut timeline.steps[step as usize].regs;
                for (name, value) in &sym.observation.regs {
                    if let Some(i) = name.strip_prefix('x').and_then(|n| n.parse::<usize>().ok()) {
                        regs.x[i] = *value;
                    }
                }
                if let Some(f) = sym.observation.nzcv {
                    regs.pstate = (u64::from(f.n) << 31)
                        | (u64::from(f.z) << 30)
                        | (u64::from(f.c) << 29)
                        | (u64::from(f.v) << 28);
                }
                step += stride;
            }
        }
        let line = lines
            .iter()
            .find(|(n, _)| *n == point.name)
            .map_or(0, |(_, l)| *l);
        for hit in &point.hits {
            let vars: Vec<(&str, &str)> = hit
                .observation
                .vars
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            timeline.arrive(step, Location::line(&file, line), &vars);
            step += stride;
        }
    }
    timeline
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fake::FakeEngine;
    use crate::engine::UnwiredEngine;
    use crate::obs::obs_state_model;

    fn source() -> String {
        let root = crate::workspace_root().unwrap();
        std::fs::read_to_string(root.join("examples/obs_state.c")).unwrap()
    }

    fn check(engine: &dyn Engine, options: &CheckOptions) -> FixtureReport {
        check_fixture(
            engine,
            &obs_state_model(),
            Path::new("/nonexistent/obs_state"),
            &source(),
            options,
        )
        .unwrap()
    }

    #[test]
    fn a_faithful_recording_is_clean_and_every_arrival_is_checked() {
        let table = obs_state_model();
        let engine = FakeEngine::new(faithful_timeline(&table, &source(), 10, 47));
        let report = check(&engine, &CheckOptions::default());
        assert!(report.is_clean(), "{:?}", report.disagreements);
        // 9 single arrivals + 48 loop arrivals + 5 symbol points.
        assert_eq!(report.arrivals_checked, 9 + 48 + 5);
        assert_eq!(report.total_steps, 10 + 47 * 61);
        assert_eq!(report.verify.steps_checked, report.total_steps);
        assert_eq!(engine.counters.closes.get(), 1);
        // The last arrival is the end of the recording.
        assert_eq!(
            report.arrival_steps.iter().map(|a| a.2).max(),
            Some(report.total_steps)
        );
    }

    #[test]
    fn arrivals_are_classified_by_distance_to_checkpoints() {
        let table = obs_state_model();
        // Stride 47 from step 10 visits many residues modulo 64.
        let engine = FakeEngine::new(faithful_timeline(&table, &source(), 10, 47));
        let b = check(&engine, &CheckOptions::default()).boundaries;
        assert_eq!(b.at + b.just_before + b.just_after + b.elsewhere, 62);
        assert!(
            b.at >= 1 && b.just_before >= 1 && b.just_after >= 1,
            "{b:?}"
        );
        // Stride 64 from step 64 puts every arrival on a checkpoint.
        let engine = FakeEngine::new(faithful_timeline(&table, &source(), 64, 64));
        let b = check(&engine, &CheckOptions::default()).boundaries;
        assert_eq!((b.at, b.elsewhere), (62, 0));
    }

    #[test]
    fn a_wrong_value_is_reported_with_place_step_and_both_routes() {
        let table = obs_state_model();
        let mut timeline = faithful_timeline(&table, &source(), 10, 47);
        // Break obs_local at the third arrival (global_updated) only.
        let step = 10 + 47 * 2;
        timeline.steps[step as usize]
            .vars
            .insert("obs_local".into(), "999".into());
        let report = check(&FakeEngine::new(timeline), &CheckOptions::default());
        assert!(!report.is_clean());
        assert_eq!(report.disagreements.len(), 2);
        for (d, route) in report
            .disagreements
            .iter()
            .zip([Route::ForwardFromStart, Route::SeekFromEnd])
        {
            assert_eq!(
                (d.place.as_str(), d.hit, d.step),
                ("global_updated", 1, Some(step))
            );
            assert_eq!(d.route, route);
            assert_eq!(d.mismatches.len(), 1);
            assert_eq!(d.mismatches[0].field, "var:obs_local");
            assert_eq!(d.mismatches[0].expected, "3");
            assert_eq!(d.mismatches[0].actual, "999");
        }
    }

    #[test]
    fn a_missing_arrival_is_a_disagreement() {
        let table = obs_state_model();
        let mut timeline = faithful_timeline(&table, &source(), 10, 47);
        timeline.steps[10 + 47].at.clear();
        let report = check(&FakeEngine::new(timeline), &CheckOptions::default());
        assert_eq!(report.disagreements.len(), 1);
        assert_eq!(report.disagreements[0].place, "heap_ready");
        assert_eq!(report.disagreements[0].step, None);
    }

    #[test]
    fn a_corrupt_replay_fails_verification_even_when_observations_agree() {
        let table = obs_state_model();
        let engine = FakeEngine::new(faithful_timeline(&table, &source(), 10, 47));
        let options = CheckOptions {
            fault: Some(Fault::CorruptReplay { step: 1000 }),
            checkpoint_interval: None,
        };
        let report = check(&engine, &options);
        assert!(report.disagreements.is_empty());
        assert!(!report.is_clean());
        assert_eq!(report.verify.first_differing_step, Some(1000));
    }

    #[test]
    fn every_observed_field_has_a_mutation_and_each_one_is_caught() {
        let table = obs_state_model();
        let fields: Vec<String> = mutations_for(&table).iter().map(Mutation::field).collect();
        assert_eq!(
            fields,
            [
                "var:obs_global",
                "var:obs_local",
                "var:obs_marker",
                "var:node->acc",
                "var:node->delta",
                "var:node->id",
                "var:i",
                "reg:x10",
                "reg:x9",
                "flag:n",
                "flag:z",
                "flag:c",
                "flag:v",
                "reg:x11",
            ]
        );
        let engine = FakeEngine::new(faithful_timeline(&table, &source(), 10, 47));
        let (tried, missed) = prove_mismatches_are_caught(
            &engine,
            &table,
            Path::new("/nonexistent/obs_state"),
            &source(),
        )
        .unwrap();
        assert_eq!(tried.len(), 14);
        assert!(missed.is_empty(), "{missed:?}");
    }

    #[test]
    fn an_engine_that_ignores_faults_is_found_out() {
        /// Wraps the fake engine and drops every injected fault.
        struct Deaf(FakeEngine);
        struct DeafSession(Box<dyn Session>);
        impl Engine for Deaf {
            fn name(&self) -> &str {
                "deaf"
            }
            fn record(&self, request: &RecordRequest) -> Result<Box<dyn Session>, EngineError> {
                Ok(Box::new(DeafSession(self.0.record(request)?)))
            }
        }
        impl Session for DeafSession {
            fn total_steps(&self) -> u64 {
                self.0.total_steps()
            }
            fn current_step(&self) -> u64 {
                self.0.current_step()
            }
            fn seek(&mut self, step: u64) -> Result<(), EngineError> {
                self.0.seek(step)
            }
            fn add_breakpoint(&mut self, at: &Location) -> Result<(), EngineError> {
                self.0.add_breakpoint(at)
            }
            fn clear_breakpoints(&mut self) -> Result<(), EngineError> {
                self.0.clear_breakpoints()
            }
            fn continue_forward(&mut self) -> Result<crate::engine::StopOutcome, EngineError> {
                self.0.continue_forward()
            }
            fn reverse_continue(&mut self) -> Result<crate::engine::StopOutcome, EngineError> {
                self.0.reverse_continue()
            }
            fn print(&mut self, expr: &str) -> Result<String, EngineError> {
                self.0.print(expr)
            }
            fn registers(&mut self) -> Result<crate::engine::Registers, EngineError> {
                self.0.registers()
            }
            fn verify_strict(&mut self) -> Result<VerifyReport, EngineError> {
                self.0.verify_strict()
            }
            fn inject_fault(&mut self, _fault: &Fault) -> Result<(), EngineError> {
                Ok(())
            }
            fn stats(&self) -> crate::engine::SessionStats {
                self.0.stats()
            }
            fn close(self: Box<Self>) -> Result<(), EngineError> {
                self.0.close()
            }
        }

        let table = obs_state_model();
        let engine = Deaf(FakeEngine::new(faithful_timeline(
            &table,
            &source(),
            10,
            47,
        )));
        let (tried, missed) = prove_mismatches_are_caught(
            &engine,
            &table,
            Path::new("/nonexistent/obs_state"),
            &source(),
        )
        .unwrap();
        assert_eq!(
            missed.len(),
            tried.len(),
            "every ignored fault must be noticed"
        );
    }

    #[test]
    fn without_an_engine_the_check_reports_not_wired() {
        let err = check_fixture(
            &UnwiredEngine,
            &obs_state_model(),
            Path::new("/nonexistent/obs_state"),
            &source(),
            &CheckOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, EngineError::NotWired);
    }
}

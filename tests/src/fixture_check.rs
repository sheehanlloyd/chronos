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

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use crate::engine::{
    goto_hit, observe, Boundary, Engine, EngineError, Fault, Location, RecordRequest, Session,
    StopOutcome, VerifyReport,
};
use crate::obs::{compare, scan_points, Expectations, FieldMismatch, Mutation, Observation};

/// How an arrival was reached before it was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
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
    /// The differing fields; empty when the arrival itself is missing or
    /// the engine would not go there.
    pub mismatches: Vec<FieldMismatch>,
    /// Set when the engine refused to move to the arrival (for example
    /// because replay diverged) or could not read state there.
    pub refused: Option<String>,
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
    /// Observed arrivals per boundary class of their step.
    pub arrivals_by_boundary: BTreeMap<Boundary, u32>,
    /// Field comparisons made, per field name, over both routes.
    pub comparisons_by_field: BTreeMap<String, u32>,
    /// Result of strict verification.
    pub verify: VerifyReport,
}

impl FixtureReport {
    /// True when nothing disagreed and strict verification was clean.
    pub fn is_clean(&self) -> bool {
        self.disagreements.is_empty()
            && self.verify.strict_pass()
            && self.verify.points_checked == self.total_steps + 1
    }

    /// Every field name the table comparison reported as differing.
    pub fn blamed_fields(&self) -> BTreeSet<String> {
        self.disagreements
            .iter()
            .flat_map(|d| d.mismatches.iter().map(|m| m.field.clone()))
            .collect()
    }

    /// Total field comparisons made.
    pub fn comparisons(&self) -> u32 {
        self.comparisons_by_field.values().sum()
    }
}

/// Settings for [`check_fixture`].
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    /// A defect to arm right after recording.
    pub fault: Option<Fault>,
    /// Steps between checkpoints; `None` keeps the engine default.
    pub checkpoint_interval: Option<u64>,
    /// Leave out strict verification of the whole recording (the report
    /// then says zero points were verified). For runs whose subject is
    /// the observations at particular steps.
    pub skip_verify: bool,
}

fn base_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.to_string(), |n| n.to_string_lossy().to_string())
}

/// The source lines of the named points and the file they are in.
struct Places {
    file: String,
    lines: Vec<(String, u64)>,
}

impl Places {
    fn new(table: &Expectations, source: &str) -> Self {
        Self {
            file: base_name(&table.source),
            lines: scan_points(source),
        }
    }

    fn line_of(&self, name: &str) -> Result<u64, EngineError> {
        self.lines
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, l)| *l)
            .ok_or_else(|| {
                EngineError::Failed(format!("no POINT marker `{name}` in {}", self.file))
            })
    }

    fn point(&self, name: &str) -> Result<Location, EngineError> {
        Ok(Location::line(&self.file, self.line_of(name)?))
    }
}

fn open_session(
    engine: &dyn Engine,
    table: &Expectations,
    binary: &Path,
    places: &Places,
    checkpoint_interval: Option<u64>,
) -> Result<Box<dyn Session>, EngineError> {
    let mut request = RecordRequest::new(binary).until(places.point(&table.record_until)?);
    request.checkpoint_interval = checkpoint_interval;
    engine.record(&request)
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
    let places = Places::new(table, source);
    let mut session = open_session(engine, table, binary, &places, options.checkpoint_interval)?;
    let result = (|| {
        if let Some(fault) = &options.fault {
            session.inject_fault(fault)?;
        }
        check_session(session.as_mut(), table, &places, !options.skip_verify)
    })();
    let closed = session.close();
    let report = result?;
    closed?;
    Ok(report)
}

/// A place, where it is, and what is expected at each of its arrivals.
type Wanted<'a> = (String, Location, Vec<(u32, &'a Observation)>);

/// An engine answer that means "the check found something", as opposed
/// to "the check could not run".
fn is_finding(e: &EngineError) -> bool {
    matches!(
        e,
        EngineError::Diverged { .. } | EngineError::Failed(_) | EngineError::NoLiveState { .. }
    )
}

/// Compare every arrival in `table` with what `session` shows, by both
/// routes, then verify strictly. A move the engine refuses is a
/// disagreement at that arrival, not a reason to stop.
fn check_session(
    session: &mut dyn Session,
    table: &Expectations,
    places: &Places,
    verify: bool,
) -> Result<FixtureReport, EngineError> {
    let total_steps = session.total_steps();

    // Every place with the expectations of its arrivals, in table order.
    let mut wanted: Vec<Wanted<'_>> = Vec::new();
    for point in &table.points {
        wanted.push((
            point.name.clone(),
            places.point(&point.name)?,
            point.hits.iter().map(|h| (h.hit, &h.observation)).collect(),
        ));
    }
    for sym in &table.symbol_points {
        wanted.push((
            sym.symbol.clone(),
            Location::Symbol(sym.symbol.clone()),
            vec![(1, &sym.observation)],
        ));
    }

    let mut report = FixtureReport {
        total_steps,
        arrivals_checked: 0,
        arrival_steps: Vec::new(),
        disagreements: Vec::new(),
        boundaries: BoundaryCoverage::default(),
        arrivals_by_boundary: BTreeMap::new(),
        comparisons_by_field: BTreeMap::new(),
        verify: VerifyReport::default(),
    };
    let checkpoints = session.stats().checkpoint_steps;

    let look = |session: &mut dyn Session,
                report: &mut FixtureReport,
                place: &str,
                hit: u32,
                step: u64,
                route: Route,
                expected: &Observation|
     -> Result<(), EngineError> {
        match observe(session, expected) {
            Ok(actual) => {
                for field in expected.field_names() {
                    *report.comparisons_by_field.entry(field).or_insert(0) += 1;
                }
                let mismatches = compare(expected, &actual);
                if !mismatches.is_empty() {
                    report.disagreements.push(Disagreement {
                        place: place.to_string(),
                        hit,
                        step: Some(step),
                        route,
                        mismatches,
                        refused: None,
                    });
                }
                Ok(())
            }
            Err(e) if is_finding(&e) => {
                report.disagreements.push(Disagreement {
                    place: place.to_string(),
                    hit,
                    step: Some(step),
                    route,
                    mismatches: Vec::new(),
                    refused: Some(e.to_string()),
                });
                Ok(())
            }
            Err(e) => Err(e),
        }
    };

    for (place, at, hits) in &wanted {
        // Route 1: from the start, one forward continue per arrival.
        session.clear_breakpoints()?;
        let mut found: Vec<(u32, u64, &Observation)> = Vec::new();
        let mut blocked: Option<String> = None;
        match session.seek(0) {
            Ok(()) => {}
            Err(e) if is_finding(&e) => blocked = Some(e.to_string()),
            Err(e) => return Err(e),
        }
        session.add_breakpoint(at)?;
        for (hit, expected) in hits {
            if blocked.is_some() {
                break;
            }
            // Arrival number `hit` is the `hit`-th stop; the table lists
            // arrivals in order starting from 1.
            let outcome = match session.continue_forward() {
                Ok(o) => o,
                Err(e) if is_finding(&e) => {
                    blocked = Some(e.to_string());
                    break;
                }
                Err(e) => return Err(e),
            };
            let step = match outcome {
                StopOutcome::Hit { step } => step,
                // The recording stops on arrival at `record_until`, so
                // that arrival is the last step.
                StopOutcome::NoHit if *place == table.record_until && *hit == 1 => total_steps,
                StopOutcome::NoHit => break,
            };
            look(
                session,
                &mut report,
                place,
                *hit,
                step,
                Route::ForwardFromStart,
                expected,
            )?;
            found.push((*hit, step, expected));
        }
        session.clear_breakpoints()?;
        for (hit, _) in hits
            .iter()
            .filter(|(h, _)| !found.iter().any(|f| f.0 == *h))
        {
            report.disagreements.push(Disagreement {
                place: place.clone(),
                hit: *hit,
                step: None,
                route: Route::ForwardFromStart,
                mismatches: Vec::new(),
                refused: blocked.clone(),
            });
        }

        // Route 2: straight to the step from the end of the recording.
        for (hit, step, expected) in found {
            report.arrivals_checked += 1;
            report.arrival_steps.push((place.clone(), hit, step));
            let class = Boundary::classify(step, total_steps, &checkpoints);
            *report.arrivals_by_boundary.entry(class).or_insert(0) += 1;
            if checkpoints.contains(&step) {
                report.boundaries.at += 1;
            } else if checkpoints.contains(&(step + 1)) {
                report.boundaries.just_before += 1;
            } else if step > 0 && checkpoints.contains(&(step - 1)) {
                report.boundaries.just_after += 1;
            } else {
                report.boundaries.elsewhere += 1;
            }
            let moved = session.seek(total_steps).and_then(|()| session.seek(step));
            match moved {
                Ok(()) => look(
                    session,
                    &mut report,
                    place,
                    hit,
                    step,
                    Route::SeekFromEnd,
                    expected,
                )?,
                Err(e) if is_finding(&e) => report.disagreements.push(Disagreement {
                    place: place.clone(),
                    hit,
                    step: Some(step),
                    route: Route::SeekFromEnd,
                    mismatches: Vec::new(),
                    refused: Some(e.to_string()),
                }),
                Err(e) => return Err(e),
            }
        }
    }

    if verify {
        report.verify = session.verify_strict()?;
    }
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

/// Self-test of the comparison layer: for every observed field, record
/// the fixture with a fault that makes the engine misreport that field
/// ([`Fault::Misreport`]) and require [`check_fixture`] to fail and to
/// name the field. Returns the mutations that were tried and those that
/// were not caught (empty when the check does its job).
///
/// Only the scripted fake supports `Misreport`. Against the real engine
/// use [`prove_engine_faults_are_caught`], which damages the replayed
/// process instead.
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
            skip_verify: true,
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

/// What noticed a deliberate engine fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaughtBy {
    /// The engine moved to the arrival and the value it showed differs
    /// from the table: the table comparison named the field (and only
    /// that field), by both routes.
    TableComparison,
    /// The engine refused to move to the arrival because the replayed
    /// registers differ from the recording there, and its refusal names
    /// the field. The table comparison never got a state to look at.
    EnginePublishCheck,
}

/// One row of the mutation matrix: a field, the real damage done for it
/// and what caught it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FaultRow {
    /// The observed field (`var:obs_global`, `reg:x9`, `flag:n`).
    pub field: String,
    /// The place and arrival whose step was damaged.
    pub place: String,
    /// Arrival number at that place.
    pub hit: u32,
    /// Step of that arrival.
    pub step: u64,
    /// Boundary class of that step.
    pub boundary: Boundary,
    /// The damage, in words.
    pub damage: String,
    /// What caught it, or `None` if nothing did.
    pub caught_by: Option<CaughtBy>,
    /// What the check reported (expected and actual, or the refusal).
    pub evidence: String,
}

/// How to make one condition flag really come out wrong at a probe
/// label: which label, which operand register of the flag-setting
/// instruction to change beforehand, and which registers to put back
/// afterwards so that the flags are the only thing left different.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagDamage {
    /// The probe label right after the flag-setting instruction.
    pub symbol: String,
    /// The operand register whose low bit is flipped one step earlier
    /// and flipped back on arrival.
    pub operand: usize,
    /// `(register, xor)` applied on arrival to undo the instruction's
    /// wrong result in other registers.
    pub result_fixups: Vec<(usize, u64)>,
}

fn flag_bit(flag: char) -> u64 {
    match flag {
        'n' => 1 << 31,
        'z' => 1 << 30,
        'c' => 1 << 29,
        _ => 1 << 28,
    }
}

/// For every observed field, do real damage to the replayed process and
/// require the check to fail and to name that field. One recording is
/// used; each fault is armed, checked and disarmed in turn.
///
/// - A variable: the stored value is changed in the replayed process's
///   memory at an arrival ([`Fault::CorruptVariable`]). The engine
///   compares registers only, so it still moves there. The table
///   comparison must then report that variable and nothing else, by both
///   routes. The damaged arrival is the second one in the table that
///   observes the variable (the first when there is only one).
/// - A register: the register is changed in the replayed process as it
///   arrives at its probe label ([`Fault::CorruptRegister`]). The engine
///   must refuse to move there and name the register.
/// - A flag: an operand of the flag-setting instruction is changed one
///   step before the probe label and changed back on arrival
///   (`flag_damage` says which), so the instruction really computes
///   different flags and nothing else is left different. The engine must
///   refuse to move to the label and name `nzcv`, with that flag's bit
///   differing.
///
/// After each fault is disarmed the same arrival must read clean again.
pub fn prove_engine_faults_are_caught(
    engine: &dyn Engine,
    table: &Expectations,
    binary: &Path,
    source: &str,
    checkpoint_interval: Option<u64>,
    flag_damage: &dyn Fn(char) -> FlagDamage,
) -> Result<Vec<FaultRow>, EngineError> {
    let places = Places::new(table, source);
    let mut session = open_session(engine, table, binary, &places, checkpoint_interval)?;
    let result = (|| {
        let mut rows = Vec::new();
        for mutation in mutations_for(table) {
            rows.push(prove_one(
                session.as_mut(),
                table,
                &places,
                &mutation,
                flag_damage,
            )?);
        }
        Ok(rows)
    })();
    let closed = session.close();
    let rows = result?;
    closed?;
    Ok(rows)
}

fn prove_one(
    session: &mut dyn Session,
    table: &Expectations,
    places: &Places,
    mutation: &Mutation,
    flag_damage: &dyn Fn(char) -> FlagDamage,
) -> Result<FaultRow, EngineError> {
    let field = mutation.field();
    let stats = session.stats();
    let total = stats.total_steps;
    let class = |step| Boundary::classify(step, total, &stats.checkpoint_steps);
    let missing = |what: String| EngineError::Failed(what);

    // Which arrival to damage, and what the table expects there.
    let (place, hit, at, expected): (String, u32, Location, &Observation) = match mutation {
        Mutation::Var(name) => {
            let arrivals: Vec<(&str, u32, &Observation)> = table
                .points
                .iter()
                .flat_map(|p| {
                    p.hits
                        .iter()
                        .filter(|h| h.observation.vars.contains_key(name))
                        .map(|h| (p.name.as_str(), h.hit, &h.observation))
                })
                .collect();
            let (place, hit, obs) = *arrivals
                .get(1)
                .or(arrivals.first())
                .ok_or_else(|| missing(format!("no arrival observes {name}")))?;
            (place.to_string(), hit, places.point(place)?, obs)
        }
        Mutation::Reg(name) => {
            let sym = table
                .symbol_points
                .iter()
                .find(|s| s.observation.regs.contains_key(name))
                .ok_or_else(|| missing(format!("no probe label observes {name}")))?;
            (
                sym.symbol.clone(),
                1,
                Location::Symbol(sym.symbol.clone()),
                &sym.observation,
            )
        }
        Mutation::Flag(flag) => {
            let wanted = flag_damage(*flag).symbol;
            let sym = table
                .symbol_points
                .iter()
                .find(|s| s.symbol == wanted)
                .ok_or_else(|| missing(format!("no probe label {wanted}")))?;
            (
                sym.symbol.clone(),
                1,
                Location::Symbol(sym.symbol.clone()),
                &sym.observation,
            )
        }
    };
    let step = goto_hit(session, &at, hit)?
        .ok_or_else(|| missing(format!("arrival {place}#{hit} was not found")))?;
    // Undamaged, the arrival agrees with the table.
    let before = compare(expected, &observe(session, expected)?);
    if !before.is_empty() {
        return Err(missing(format!(
            "{place}#{hit} disagrees with the table before any fault: {before:?}"
        )));
    }

    let mut row = FaultRow {
        field: field.clone(),
        place: place.clone(),
        hit,
        step,
        boundary: class(step),
        damage: String::new(),
        caught_by: None,
        evidence: String::new(),
    };

    match mutation {
        Mutation::Var(name) => {
            row.damage = format!(
                "low bit of the first byte of `{name}` flipped in the replayed process's \
                 memory at step {step}"
            );
            session.inject_fault(&Fault::CorruptVariable {
                step,
                expr: name.clone(),
            })?;
            let mut seen = Vec::new();
            for from in [0, total] {
                session.seek(from)?;
                session.seek(step)?;
                seen.push(compare(expected, &observe(session, expected)?));
            }
            let only_this = |diff: &Vec<FieldMismatch>| diff.len() == 1 && diff[0].field == field;
            if seen.iter().all(only_this) {
                row.caught_by = Some(CaughtBy::TableComparison);
                row.evidence = format!(
                    "engine moved to step {step}; table {} / shown {} (both routes, no other \
                     field differs)",
                    seen[0][0].expected, seen[0][0].actual
                );
            } else {
                row.evidence = format!("table comparison reported {seen:?}");
            }
        }
        Mutation::Reg(_) | Mutation::Flag(_) => {
            let (faults, verify_field, bit) = match mutation {
                Mutation::Reg(name) => {
                    let reg: usize = name[1..]
                        .parse()
                        .map_err(|_| missing(format!("not a general register: {name}")))?;
                    row.damage = format!(
                        "low bit of {name} flipped in the replayed process as it arrives at \
                         step {step}"
                    );
                    (
                        vec![Fault::CorruptRegister { step, reg, xor: 1 }],
                        name.clone(),
                        1u64,
                    )
                }
                Mutation::Flag(flag) => {
                    let recipe = flag_damage(*flag);
                    row.damage = format!(
                        "low bit of x{} (an operand of the flag-setting instruction that ends \
                         at `{place}`) flipped in the replayed process at step {}, and \
                         restored at step {step}, so only the flags it computed are wrong",
                        recipe.operand,
                        step - 1
                    );
                    let mut faults = vec![
                        Fault::CorruptRegister {
                            step: step - 1,
                            reg: recipe.operand,
                            xor: 1,
                        },
                        Fault::CorruptRegister {
                            step,
                            reg: recipe.operand,
                            xor: 1,
                        },
                    ];
                    faults.extend(recipe.result_fixups.iter().map(|(reg, xor)| {
                        Fault::CorruptRegister {
                            step,
                            reg: *reg,
                            xor: *xor,
                        }
                    }));
                    (faults, "nzcv".to_string(), flag_bit(*flag))
                }
                Mutation::Var(_) => unreachable!("handled above"),
            };
            for fault in &faults {
                session.inject_fault(fault)?;
            }
            session.seek(0)?;
            match session.seek(step) {
                Err(EngineError::Diverged { step: at, detail }) => {
                    let named = crate::engine::parse_divergence(&detail);
                    let right = matches!(
                        &named,
                        Some((f, expected, actual))
                            if at == step && *f == verify_field && (expected ^ actual) & bit != 0
                    );
                    if right && session.current_step() == 0 {
                        row.caught_by = Some(CaughtBy::EnginePublishCheck);
                    }
                    row.evidence = format!(
                        "move to step {step} refused: replay diverged at step {at}: {detail}"
                    );
                }
                Ok(()) => {
                    row.evidence = format!(
                        "the engine moved to the damaged step; table comparison there: {:?}",
                        compare(expected, &observe(session, expected)?)
                    );
                }
                Err(other) => row.evidence = format!("unexpected engine answer: {other}"),
            }
        }
    }

    // Disarmed, the same arrival is clean again.
    session.clear_faults()?;
    session.seek(0)?;
    session.seek(step)?;
    let after = compare(expected, &observe(session, expected)?);
    if !after.is_empty() {
        return Err(missing(format!(
            "{place}#{hit} still disagrees after the fault was disarmed: {after:?}"
        )));
    }
    Ok(row)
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
        assert_eq!(report.verify.points_checked, report.total_steps + 1);
        assert_eq!(report.arrivals_by_boundary.values().sum::<u32>(), 62);
        // Every field of every arrival is compared once per route.
        assert_eq!(report.comparisons_by_field["var:obs_global"], 2 * 57);
        assert_eq!(report.comparisons_by_field["var:i"], 2 * 48);
        assert_eq!(report.comparisons_by_field["reg:x11"], 2);
        assert_eq!(report.comparisons_by_field["flag:n"], 2 * 5);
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
            skip_verify: false,
        };
        let report = check(&engine, &options);
        assert!(report.disagreements.is_empty());
        assert!(!report.is_clean());
        assert_eq!(report.verify.first_differing_step(), Some(1000));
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
            fn verify(
                &mut self,
                mode: crate::engine::VerifyMode,
            ) -> Result<VerifyReport, EngineError> {
                self.0.verify(mode)
            }
            fn inject_fault(&mut self, _fault: &Fault) -> Result<(), EngineError> {
                Ok(())
            }
            fn clear_faults(&mut self) -> Result<(), EngineError> {
                self.0.clear_faults()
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

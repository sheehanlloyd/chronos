//! Observation tables: what a debugger must report at known places in a
//! fixture, and how to tell when it reports something else.
//!
//! Three pieces live here, all independent of the engine:
//!
//! - [`Observation`] is a bag of observed fields (printed variables,
//!   registers, the four condition flags). [`compare`] lists every field
//!   whose actual value differs from the expected one.
//! - [`Mutation`] deliberately breaks one field of an observation. A test
//!   that never fails proves nothing, so every observed field has a
//!   mutation and [`compare`] must catch each of them.
//! - [`Expectations`] is the on-disk table for one fixture
//!   (`tests/fixtures/<name>.expect.json`); [`obs_state_model`] rebuilds
//!   the table for `examples/obs_state.c` from the program's logic so the
//!   committed file cannot drift from the source unnoticed.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The four AArch64 condition flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nzcv {
    /// Negative.
    pub n: bool,
    /// Zero.
    pub z: bool,
    /// Carry (set when a subtraction did not borrow).
    pub c: bool,
    /// Signed overflow.
    pub v: bool,
}

impl Nzcv {
    /// Decode the flags from a PSTATE/`NZCV` value (bits 31..28).
    pub fn from_pstate(pstate: u64) -> Self {
        Self {
            n: pstate & (1 << 31) != 0,
            z: pstate & (1 << 30) != 0,
            c: pstate & (1 << 29) != 0,
            v: pstate & (1 << 28) != 0,
        }
    }

    fn get(&self, flag: char) -> bool {
        match flag {
            'n' => self.n,
            'z' => self.z,
            'c' => self.c,
            _ => self.v,
        }
    }

    fn toggle(&mut self, flag: char) {
        match flag {
            'n' => self.n = !self.n,
            'z' => self.z = !self.z,
            'c' => self.c = !self.c,
            _ => self.v = !self.v,
        }
    }
}

/// One set of observed fields.
///
/// Variables are kept as the decimal text a `print` of the expression
/// yields (`"-5"`, `"4096"`), keyed by the expression (`"node->acc"`).
/// Registers are keyed by lower-case name (`"x9"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// Printed variable values, keyed by expression.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    /// Register values, keyed by register name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub regs: BTreeMap<String, u64>,
    /// Condition flags, when they are part of the observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nzcv: Option<Nzcv>,
}

impl Observation {
    /// The name of every field in this observation, as [`compare`]
    /// reports them: `var:<expr>`, `reg:<name>`, `flag:<n|z|c|v>`.
    pub fn field_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self.vars.keys().map(|k| format!("var:{k}")).collect();
        out.extend(self.regs.keys().map(|k| format!("reg:{k}")));
        if self.nzcv.is_some() {
            out.extend(['n', 'z', 'c', 'v'].map(|f| format!("flag:{f}")));
        }
        out
    }
}

/// A field whose observed value is not the expected one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldMismatch {
    /// Field name: `var:<expr>`, `reg:<name>` or `flag:<n|z|c|v>`.
    pub field: String,
    /// What the table says.
    pub expected: String,
    /// What was observed (`<missing>` when the field was not reported).
    pub actual: String,
}

/// Compare an observation against the expected one.
///
/// Every field present in `expected` must be present and equal in
/// `actual`; extra fields in `actual` are ignored. Variable text is
/// compared after trimming whitespace. The result is empty exactly when
/// everything expected was observed.
pub fn compare(expected: &Observation, actual: &Observation) -> Vec<FieldMismatch> {
    let mut out = Vec::new();
    for (name, want) in &expected.vars {
        let got = actual.vars.get(name).map(|s| s.trim().to_string());
        if got.as_deref() != Some(want.trim()) {
            out.push(FieldMismatch {
                field: format!("var:{name}"),
                expected: want.trim().to_string(),
                actual: got.unwrap_or_else(|| "<missing>".to_string()),
            });
        }
    }
    for (name, want) in &expected.regs {
        let got = actual.regs.get(name).copied();
        if got != Some(*want) {
            out.push(FieldMismatch {
                field: format!("reg:{name}"),
                expected: format!("{want:#x}"),
                actual: got.map_or_else(|| "<missing>".to_string(), |v| format!("{v:#x}")),
            });
        }
    }
    if let Some(want) = &expected.nzcv {
        for flag in ['n', 'z', 'c', 'v'] {
            let got = actual.nzcv.as_ref().map(|f| f.get(flag));
            if got != Some(want.get(flag)) {
                out.push(FieldMismatch {
                    field: format!("flag:{flag}"),
                    expected: u8::from(want.get(flag)).to_string(),
                    actual: got
                        .map_or_else(|| "<missing>".to_string(), |b| u8::from(b).to_string()),
                });
            }
        }
    }
    out
}

/// A deliberate change to exactly one observed field.
///
/// Applied to an otherwise correct observation it must make [`compare`]
/// report that field and nothing else. The engine-level version of the
/// same idea is fault injection: the debugger is told to misreport the
/// field, and the test must fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    /// Replace a printed variable with a different number.
    Var(String),
    /// Flip the low bit of a register.
    Reg(String),
    /// Invert one condition flag (`'n'`, `'z'`, `'c'` or `'v'`).
    Flag(char),
}

impl Mutation {
    /// The name [`compare`] reports for the field this mutation breaks.
    pub fn field(&self) -> String {
        match self {
            Mutation::Var(name) => format!("var:{name}"),
            Mutation::Reg(name) => format!("reg:{name}"),
            Mutation::Flag(flag) => format!("flag:{flag}"),
        }
    }

    /// One mutation for every field present in `obs`.
    pub fn all_for(obs: &Observation) -> Vec<Mutation> {
        let mut out: Vec<Mutation> = obs.vars.keys().cloned().map(Mutation::Var).collect();
        out.extend(obs.regs.keys().cloned().map(Mutation::Reg));
        if obs.nzcv.is_some() {
            out.extend(['n', 'z', 'c', 'v'].map(Mutation::Flag));
        }
        out
    }

    /// Break the field in `obs`. Returns false when `obs` has no such
    /// field (nothing was changed).
    pub fn apply(&self, obs: &mut Observation) -> bool {
        match self {
            Mutation::Var(name) => match obs.vars.get_mut(name) {
                Some(text) => {
                    *text = mutate_number_text(text);
                    true
                }
                None => false,
            },
            Mutation::Reg(name) => match obs.regs.get_mut(name) {
                Some(v) => {
                    *v ^= 1;
                    true
                }
                None => false,
            },
            Mutation::Flag(flag) => match obs.nzcv.as_mut() {
                Some(f) => {
                    f.toggle(*flag);
                    true
                }
                None => false,
            },
        }
    }
}

/// A different number than the one in `text`, in the same decimal style.
/// Text that is not a number gets a marker appended instead.
fn mutate_number_text(text: &str) -> String {
    match text.trim().parse::<i128>() {
        Ok(v) => (v + 1).to_string(),
        Err(_) => format!("{text}!"),
    }
}

/// What is expected on one arrival at a named source line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitExpectation {
    /// Which arrival this is, counting from 1.
    pub hit: u32,
    /// The fields to observe.
    #[serde(flatten)]
    pub observation: Observation,
}

/// A named source line (`/* POINT: <name> */`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePoint {
    /// The name in the `POINT:` comment.
    pub name: String,
    /// Expected fields for each arrival, in order.
    pub hits: Vec<HitExpectation>,
}

/// A named code address (a global symbol inside hand-written assembly).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolPoint {
    /// ELF symbol; the observation holds when the PC equals its address.
    pub symbol: String,
    /// Registers and flags to observe there.
    #[serde(flatten)]
    pub observation: Observation,
}

/// The expectation table of one fixture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expectations {
    /// Fixture name (the binary under `examples/build/`).
    pub fixture: String,
    /// Source file, relative to the workspace root.
    pub source: String,
    /// How to read the table.
    pub semantics: String,
    /// Exit code of a clean standalone run.
    pub exit_code: i32,
    /// Exact stdout of a clean standalone run.
    pub stdout: String,
    /// The named point at which recordings are expected to stop.
    pub record_until: String,
    /// Named source lines.
    pub points: Vec<SourcePoint>,
    /// Named code addresses (AArch64 builds only).
    pub symbol_points: Vec<SymbolPoint>,
    /// State this table does not cover.
    pub not_observed: Vec<String>,
}

impl Expectations {
    /// Load a table from a JSON file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))
    }

    /// The table as pretty JSON with a trailing newline (the committed form).
    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).unwrap_or_default();
        s.push('\n');
        s
    }

    /// The named source point called `name`.
    pub fn point(&self, name: &str) -> Option<&SourcePoint> {
        self.points.iter().find(|p| p.name == name)
    }
}

/// Find the `POINT: <name>` markers in C source text.
///
/// Returns `(name, 1-based line number)` in source order. Only lines that
/// hold a statement count: a marker has to follow a `;` on its line, so
/// prose that merely mentions the convention is not picked up.
pub fn scan_points(source: &str) -> Vec<(String, u64)> {
    scan_markers(source, "POINT")
}

/// Find `/* <tag>: <name> */` markers that follow a statement on their
/// line. [`scan_points`] is this with the tag `POINT`; the benchmark
/// fixtures use `BENCH` and generated programs use `MARK`.
pub fn scan_markers(source: &str, tag: &str) -> Vec<(String, u64)> {
    let open = format!("/* {tag}:");
    let mut out = Vec::new();
    for (idx, line) in source.lines().enumerate() {
        let Some(pos) = line.find(&open) else {
            continue;
        };
        if !line[..pos].contains(';') {
            continue;
        }
        let rest = &line[pos + open.len()..];
        let name = rest.split("*/").next().unwrap_or("").trim();
        if !name.is_empty() {
            out.push((name.to_string(), idx as u64 + 1));
        }
    }
    out
}

/// Parse the output of an `-DOBS_TRACE` build of `obs_state.c` into
/// `(point id, fields)` records, one per printed line.
pub fn parse_obs_trace(stdout: &str) -> Vec<(u32, BTreeMap<String, String>)> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("POINT") {
            continue;
        }
        let Some(id) = words.next().and_then(|w| w.parse::<u32>().ok()) else {
            continue;
        };
        let fields = words
            .filter_map(|w| w.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        out.push((id, fields));
    }
    out
}

/// Names of the `obs_state.c` points in id order (id = index + 1).
pub const OBS_STATE_POINTS: [&str; 10] = [
    "start",
    "heap_ready",
    "global_updated",
    "local_updated",
    "heap_updated",
    "loop_body",
    "loop_done",
    "overflow_checked",
    "probe_done",
    "end",
];

/// Loop count of `obs_state.c` (`OBS_LOOP_ITERS`).
pub const OBS_STATE_LOOP_ITERS: u32 = 48;

/// Program state of `obs_state.c` as the model tracks it.
#[derive(Clone)]
struct ObsModelState {
    marker: u32,
    global: u64,
    local: u32,
    node: Option<(u32, i32, u64)>,
}

impl ObsModelState {
    fn observe(&self, i: Option<u32>) -> Observation {
        let mut vars = BTreeMap::new();
        vars.insert("obs_marker".to_string(), self.marker.to_string());
        vars.insert("obs_global".to_string(), self.global.to_string());
        vars.insert("obs_local".to_string(), self.local.to_string());
        if let Some((id, delta, acc)) = self.node {
            vars.insert("node->id".to_string(), id.to_string());
            vars.insert("node->delta".to_string(), delta.to_string());
            vars.insert("node->acc".to_string(), acc.to_string());
        }
        if let Some(i) = i {
            vars.insert("i".to_string(), i.to_string());
        }
        Observation {
            vars,
            regs: BTreeMap::new(),
            nzcv: None,
        }
    }
}

/// Rebuild the expectation table of `examples/obs_state.c` from the
/// program's logic, statement by statement.
///
/// This is a second, independent statement of what the C program does;
/// the tests require it to agree with the committed JSON and with the
/// How to make each condition flag of `obs_state`'s probe come out wrong
/// for real (see `fixture_check::FlagDamage`).
///
/// - N, Z, C: `obs_probe_z` follows `cmp x9, x10` with both 5. Flipping
///   the low bit of x9 makes it 4 - 5: N set, Z clear, C clear, the
///   opposite of the table in all three. `cmp` writes no register.
/// - V: `obs_probe_v` follows `adds x11, x9, x10` with INT64_MAX and 1.
///   Flipping the low bit of x10 makes it INT64_MAX + 0: no overflow, so
///   V (and N) come out clear. The sum in x11 is then 0x7fff...f instead
///   of 0x8000...0, which the fix-up puts right.
pub fn obs_state_flag_damage(flag: char) -> crate::fixture_check::FlagDamage {
    use crate::fixture_check::FlagDamage;
    match flag {
        'v' => FlagDamage {
            symbol: "obs_probe_v".to_string(),
            operand: 10,
            result_fixups: vec![(11, u64::MAX)],
        },
        _ => FlagDamage {
            symbol: "obs_probe_z".to_string(),
            operand: 9,
            result_fixups: Vec::new(),
        },
    }
}

/// trace printed by a real run of the program.
pub fn obs_state_model() -> Expectations {
    let mut points: Vec<SourcePoint> = OBS_STATE_POINTS
        .iter()
        .map(|name| SourcePoint {
            name: (*name).to_string(),
            hits: Vec::new(),
        })
        .collect();
    let mut st = ObsModelState {
        marker: 0,
        global: 7,
        local: 3,
        node: None,
    };
    // Arrive at point `id`, note what is visible, then let the line run.
    let mut arrive = |st: &mut ObsModelState, id: u32, i: Option<u32>| {
        let point = &mut points[id as usize - 1];
        let hit = point.hits.len() as u32 + 1;
        point.hits.push(HitExpectation {
            hit,
            observation: st.observe(i),
        });
        st.marker = id;
    };

    arrive(&mut st, 1, None);
    st.node = Some((1, -5, 0x1000));
    arrive(&mut st, 2, None);
    st.global = st.global.wrapping_add(35);
    arrive(&mut st, 3, None);
    st.local = st.local.wrapping_mul(9).wrapping_add(1);
    arrive(&mut st, 4, None);
    if let Some((id, delta, acc)) = st.node.as_mut() {
        *id += 1;
        *delta -= 2;
        *acc ^= 0xff;
    }
    arrive(&mut st, 5, None);
    for i in 0..OBS_STATE_LOOP_ITERS {
        arrive(&mut st, 6, Some(i));
        st.global = st
            .global
            .wrapping_mul(6364136223846793005)
            .wrapping_add(u64::from(i));
        st.local = (st.local ^ (st.global >> 33) as u32).wrapping_add(i);
        if let Some((id, delta, acc)) = st.node.as_mut() {
            *id = i + 10;
            *delta = i as i32 - 20;
            *acc = acc.wrapping_add(u64::from(st.local));
        }
    }
    arrive(&mut st, 7, None);
    // INT64_MAX + node->id overflows; the builtin stores the wrapped sum.
    let node_id = st.node.map_or(0, |n| n.0);
    let checked = i64::MAX.wrapping_add(i64::from(node_id));
    st.global ^= checked as u64;
    arrive(&mut st, 8, None);
    // obs_probe() returns 0xc0ffee9286; its low byte goes into obs_local.
    st.local = st.local.wrapping_add(0x86);
    arrive(&mut st, 9, None);
    arrive(&mut st, 10, None);

    let flags = |n, z, c, v| Some(Nzcv { n, z, c, v });
    let regs = |pairs: &[(&str, u64)]| -> BTreeMap<String, u64> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
    };
    let symbol_points = vec![
        SymbolPoint {
            symbol: "obs_probe_z".to_string(),
            observation: Observation {
                vars: BTreeMap::new(),
                regs: regs(&[("x9", 5), ("x10", 5)]),
                nzcv: flags(false, true, true, false),
            },
        },
        SymbolPoint {
            symbol: "obs_probe_n".to_string(),
            observation: Observation {
                vars: BTreeMap::new(),
                regs: regs(&[("x9", 3), ("x10", 5)]),
                nzcv: flags(true, false, false, false),
            },
        },
        SymbolPoint {
            symbol: "obs_probe_c".to_string(),
            observation: Observation {
                vars: BTreeMap::new(),
                regs: regs(&[("x9", 7), ("x10", 5)]),
                nzcv: flags(false, false, true, false),
            },
        },
        SymbolPoint {
            symbol: "obs_probe_v".to_string(),
            observation: Observation {
                vars: BTreeMap::new(),
                regs: regs(&[
                    ("x9", 0x7fff_ffff_ffff_ffff),
                    ("x10", 1),
                    ("x11", 0x8000_0000_0000_0000),
                ]),
                nzcv: flags(true, false, false, true),
            },
        },
        SymbolPoint {
            symbol: "obs_probe_const".to_string(),
            observation: Observation {
                vars: BTreeMap::new(),
                regs: regs(&[("x9", 0x1122_3344_5566_7788), ("x10", 0x00c0_ffee)]),
                nzcv: flags(true, false, false, true),
            },
        },
    ];

    Expectations {
        fixture: "obs_state".to_string(),
        source: "examples/obs_state.c".to_string(),
        semantics: "Values hold when execution arrives at the marked line (or at the symbol's \
                    address), before the instruction there runs. Variables are the decimal text \
                    of the C value; registers are 64-bit values."
            .to_string(),
        exit_code: 0,
        stdout: "obs_state ok\n".to_string(),
        record_until: "end".to_string(),
        points,
        symbol_points,
        not_observed: [
            "floating-point and SIMD registers (V0-V31, FPCR, FPSR)",
            "thread-local storage and system registers (TPIDR_EL0 and others)",
            "memory outside the named variables (the rest of the stack, heap and data)",
            "general registers other than those listed per symbol point",
            "kernel-side state: file descriptor offsets, signal state, memory mappings",
        ]
        .map(String::from)
        .to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Observation {
        let mut obs = Observation::default();
        obs.vars.insert("a".into(), "41".into());
        obs.vars.insert("p->d".into(), "-5".into());
        obs.regs.insert("x9".into(), 5);
        obs.nzcv = Some(Nzcv {
            n: false,
            z: true,
            c: true,
            v: false,
        });
        obs
    }

    #[test]
    fn equal_observations_have_no_mismatch() {
        assert!(compare(&sample(), &sample()).is_empty());
    }

    #[test]
    fn whitespace_around_printed_values_is_ignored() {
        let mut actual = sample();
        actual.vars.insert("a".into(), " 41\n".into());
        assert!(compare(&sample(), &actual).is_empty());
    }

    #[test]
    fn extra_actual_fields_are_ignored_but_missing_ones_are_not() {
        let mut actual = sample();
        actual.vars.insert("extra".into(), "1".into());
        assert!(compare(&sample(), &actual).is_empty());

        actual.vars.remove("a");
        actual.regs.clear();
        actual.nzcv = None;
        let fields: Vec<String> = compare(&sample(), &actual)
            .into_iter()
            .map(|m| {
                assert_eq!(m.actual, "<missing>");
                m.field
            })
            .collect();
        assert_eq!(
            fields,
            ["var:a", "reg:x9", "flag:n", "flag:z", "flag:c", "flag:v"]
        );
    }

    #[test]
    fn every_mutation_is_caught_and_names_only_its_field() {
        let expected = sample();
        let mutations = Mutation::all_for(&expected);
        assert_eq!(mutations.len(), 2 + 1 + 4);
        for m in mutations {
            let mut actual = expected.clone();
            assert!(m.apply(&mut actual), "{m:?} did not apply");
            let diff = compare(&expected, &actual);
            assert_eq!(diff.len(), 1, "{m:?} produced {diff:?}");
            assert_eq!(diff[0].field, m.field());
            assert_ne!(diff[0].expected, diff[0].actual);
        }
    }

    #[test]
    fn mutation_of_absent_field_reports_not_applied() {
        let mut obs = Observation::default();
        assert!(!Mutation::Var("nope".into()).apply(&mut obs));
        assert!(!Mutation::Reg("x1".into()).apply(&mut obs));
        assert!(!Mutation::Flag('z').apply(&mut obs));
    }

    #[test]
    fn nzcv_decodes_pstate_bits() {
        let f = Nzcv::from_pstate(0x6000_0000);
        assert_eq!((f.n, f.z, f.c, f.v), (false, true, true, false));
        let f = Nzcv::from_pstate(0x9000_0000);
        assert_eq!((f.n, f.z, f.c, f.v), (true, false, false, true));
    }

    #[test]
    fn scan_points_needs_a_statement_on_the_line() {
        let src = " * mention of POINT: name in prose\n\
                   \x20   x = 1; /* POINT: first */\n\
                   /* POINT: comment_only */\n\
                   \x20   y = 2; /* POINT: second */\n";
        assert_eq!(
            scan_points(src),
            [("first".to_string(), 2), ("second".to_string(), 4)]
        );
    }

    #[test]
    fn scan_markers_uses_the_given_tag() {
        let src = "a = 1; /* BENCH: dense */\nb = 2; /* POINT: other */\n";
        assert_eq!(scan_markers(src, "BENCH"), [("dense".to_string(), 1)]);
        assert_eq!(scan_markers(src, "POINT"), [("other".to_string(), 2)]);
    }

    #[test]
    fn trace_lines_parse_into_fields() {
        let out = "noise\nPOINT 6 obs_marker=5 node->delta=-7 i=0\nPOINT x bad\n";
        let recs = parse_obs_trace(out);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].0, 6);
        assert_eq!(recs[0].1["node->delta"], "-7");
        assert_eq!(recs[0].1["i"], "0");
    }

    #[test]
    fn model_has_every_point_and_the_known_final_state() {
        let exp = obs_state_model();
        assert_eq!(exp.points.len(), OBS_STATE_POINTS.len());
        for p in &exp.points {
            let want = if p.name == "loop_body" {
                OBS_STATE_LOOP_ITERS as usize
            } else {
                1
            };
            assert_eq!(p.hits.len(), want, "{}", p.name);
        }
        let end = &exp.point("end").unwrap().hits[0].observation.vars;
        assert_eq!(end["obs_global"], "1756462706745837610");
        assert_eq!(end["obs_local"], "704391384");
        assert_eq!(end["node->id"], "57");
        assert_eq!(end["node->delta"], "27");
        assert_eq!(end["node->acc"], "50967660832");
        assert_eq!(end["obs_marker"], "9");
    }

    #[test]
    fn table_survives_a_json_round_trip() {
        let exp = obs_state_model();
        let back: Expectations = serde_json::from_str(&exp.to_json()).unwrap();
        assert_eq!(back, exp);
    }
}

//! The replay lane: judge replay-class programs stage by stage.
//!
//! For one seed the lane does, in order:
//!
//! 1. **compile** the generated source with the flags `examples/` uses;
//! 2. **standalone**: run the binary and require the exit code and output
//!    the generator predicted (the program also checks itself);
//! 3. **record** it with the engine, stopping at the final mark;
//! 4. **observe**: go to every marked line and compare the printed
//!    checksum with the generator's value;
//! 5. **verify**: have the engine replay the whole recording strictly.
//!
//! Stages 1 and 2 need only a C compiler. Stages 3 to 5 go through
//! [`chronos_tests::engine::Engine`]; with no engine attached they end in
//! a "not wired" verdict, which is reported as incomplete and never as a
//! pass. Any failure leaves an artifact directory behind with everything
//! needed to look at the case again (see [`write_artifact`]).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use chronos_tests::engine::{
    goto_hit, observe, Engine, EngineError, Fault, Location, RecordRequest,
};
use chronos_tests::obs::{compare, FieldMismatch, Mutation, Observation};
use chronos_tests::Watchdog;
use serde::Serialize;

use crate::replay_gen::{
    coverage, generate_replay_program, Mark, ReplayProgram, SnippetKind, CASE_SOURCE_NAME,
};
use crate::{tail, Toolchain};

/// The stages of the replay lane, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Build the generated source.
    Compile,
    /// Run the binary on its own.
    Standalone,
    /// Record it with the engine.
    Record,
    /// Compare values at the marked lines.
    Observe,
    /// Strict replay verification.
    Verify,
}

impl Stage {
    /// Lower-case name for reports.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Compile => "compile",
            Stage::Standalone => "standalone",
            Stage::Record => "record",
            Stage::Observe => "observe",
            Stage::Verify => "verify",
        }
    }
}

/// A deliberately broken run, used to show the lane can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum KnownBad {
    /// Expect the wrong output and exit code. Caught by the standalone stage.
    Standalone,
    /// Expect the wrong value at the first mark. Caught by the observe stage.
    ExpectedMark,
    /// Make the engine misreport the checksum. Caught by the observe stage.
    Observation,
    /// Disturb the replay. Caught by the verify stage.
    Replay,
}

impl KnownBad {
    /// The stage that has to catch this defect.
    pub fn caught_by(self) -> Stage {
        match self {
            KnownBad::Standalone => Stage::Standalone,
            KnownBad::ExpectedMark | KnownBad::Observation => Stage::Observe,
            KnownBad::Replay => Stage::Verify,
        }
    }

    /// Name as used on the command line.
    pub fn name(self) -> &'static str {
        match self {
            KnownBad::Standalone => "standalone",
            KnownBad::ExpectedMark => "expected-mark",
            KnownBad::Observation => "observation",
            KnownBad::Replay => "replay",
        }
    }
}

/// Why a case did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseFailure {
    /// The stage that failed.
    pub stage: Stage,
    /// True when the stage could not run because no engine is attached.
    pub not_wired: bool,
    /// Human-readable description.
    pub reason: String,
    /// First step at which expected and actual state differ, when known.
    pub first_differing_step: Option<u64>,
    /// The differing fields.
    pub mismatches: Vec<FieldMismatch>,
}

impl CaseFailure {
    fn at(stage: Stage, reason: impl Into<String>) -> Self {
        Self {
            stage,
            not_wired: false,
            reason: reason.into(),
            first_differing_step: None,
            mismatches: Vec::new(),
        }
    }

    fn from_engine(stage: Stage, what: &str, err: EngineError) -> Self {
        Self {
            stage,
            not_wired: err == EngineError::NotWired,
            reason: format!("{what}: {err}"),
            first_differing_step: None,
            mismatches: Vec::new(),
        }
    }
}

/// How a case ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every requested stage ran and agreed with the expectations.
    Pass,
    /// A stage disagreed or broke.
    Fail,
    /// The engine stages could not run because no engine is attached.
    NotWired,
}

/// The record of one case.
#[derive(Debug, Clone)]
pub struct CaseReport {
    /// The seed.
    pub seed: u64,
    /// How it ended.
    pub verdict: Verdict,
    /// The stages that ran to completion.
    pub stages_passed: Vec<Stage>,
    /// The failure, unless the case passed.
    pub failure: Option<CaseFailure>,
    /// Where the artifact was written, for failed cases.
    pub artifact_dir: Option<PathBuf>,
    /// Snippet kinds in the program.
    pub kinds: Vec<SnippetKind>,
    /// Steps recorded by the engine, when it got that far.
    pub total_steps: Option<u64>,
}

/// Settings of a replay-lane run.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    /// Compiler and how to run its output.
    pub toolchain: Toolchain,
    /// Scratch directory; a passing case leaves nothing here.
    pub work_dir: PathBuf,
    /// Where failure artifacts go.
    pub artifacts_dir: PathBuf,
    /// Time limit for one run of a generated program.
    pub timeout: Duration,
    /// Stop after compiling (for cross-compile checks).
    pub compile_only: bool,
    /// Stop after the standalone stage; replay is then not exercised.
    pub standalone_only: bool,
    /// Break the run on purpose.
    pub known_bad: Option<KnownBad>,
    /// Extra compiler flags (for example sanitizers on the host).
    pub extra_cflags: Vec<String>,
    /// Print a line per case.
    pub verbose: bool,
}

/// A generated program on disk.
#[derive(Debug, Clone)]
pub struct ReplayCase {
    /// The program and its expected outcome.
    pub program: ReplayProgram,
    /// Private directory of the case.
    pub dir: PathBuf,
    /// Path of `case.c`.
    pub source: PathBuf,
    /// Path of the compiled binary.
    pub binary: PathBuf,
}

/// What the engine stages found for a passing case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineReport {
    /// Steps in the recording.
    pub total_steps: u64,
    /// Marks whose value was compared (including the final one).
    pub marks_checked: u32,
    /// Steps covered by strict verification.
    pub verified_steps: u64,
}

/// Write the source and compile it (stage 1).
pub fn build_case(
    config: &ReplayConfig,
    program: ReplayProgram,
) -> Result<ReplayCase, CaseFailure> {
    let dir = config
        .work_dir
        .join(format!("replay_{:016x}", program.seed));
    std::fs::create_dir_all(&dir).map_err(|e| {
        CaseFailure::at(
            Stage::Compile,
            format!("cannot create {}: {e}", dir.display()),
        )
    })?;
    let source = dir.join(CASE_SOURCE_NAME);
    let binary = dir.join("case");
    std::fs::write(&source, &program.source)
        .map_err(|e| CaseFailure::at(Stage::Compile, format!("cannot write source: {e}")))?;

    let mut cc = Command::new(&config.toolchain.cc);
    cc.args(config.toolchain.flags())
        .args(&config.extra_cflags)
        .arg("-o")
        .arg(&binary)
        .arg(CASE_SOURCE_NAME)
        .current_dir(&dir);
    match Watchdog::new(Duration::from_secs(120)).run_command(cc) {
        Ok(out) if out.status.success() => {
            let warnings = String::from_utf8_lossy(&out.stderr);
            if warnings.contains("warning:") {
                return Err(CaseFailure::at(
                    Stage::Compile,
                    format!("compiler warnings: {}", tail(&warnings, 800)),
                ));
            }
        }
        Ok(out) => {
            return Err(CaseFailure::at(
                Stage::Compile,
                format!(
                    "compile failed ({:?}): {}",
                    out.status,
                    tail(&String::from_utf8_lossy(&out.stderr), 800)
                ),
            ))
        }
        Err(e) => {
            return Err(CaseFailure::at(
                Stage::Compile,
                format!("compile error: {e}"),
            ))
        }
    }
    Ok(ReplayCase {
        program,
        dir,
        source,
        binary,
    })
}

/// Run the binary on its own and compare exit code and output with the
/// generator's prediction (stage 2).
pub fn check_standalone(config: &ReplayConfig, case: &ReplayCase) -> Result<(), CaseFailure> {
    let mut cmd = config.toolchain.run_command(&case.binary);
    cmd.current_dir(&case.dir);
    let out = Watchdog::new(config.timeout)
        .run_command(cmd)
        .map_err(|e| CaseFailure::at(Stage::Standalone, format!("run failed: {e}")))?;

    let mut mismatches = Vec::new();
    let expected_code = case.program.exit_code.to_string();
    let actual_code = out
        .status
        .code()
        .map_or_else(|| format!("{:?}", out.status), |c| c.to_string());
    if actual_code != expected_code {
        mismatches.push(FieldMismatch {
            field: "exit_code".to_string(),
            expected: expected_code,
            actual: actual_code,
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if stdout != case.program.stdout {
        mismatches.push(FieldMismatch {
            field: "stdout".to_string(),
            expected: case.program.stdout.clone(),
            actual: tail(&stdout, 400),
        });
    }
    if mismatches.is_empty() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut reason = "standalone run does not match the generator's prediction".to_string();
    if !stderr.trim().is_empty() {
        reason.push_str(&format!("; stderr tail: {}", tail(&stderr, 400)));
    }
    Err(CaseFailure {
        stage: Stage::Standalone,
        not_wired: false,
        reason,
        first_differing_step: None,
        mismatches,
    })
}

/// Record, observe and verify one case through the engine (stages 3-5).
///
/// `fault` is armed right after recording. The session is closed on
/// every path.
pub fn check_with_engine(
    engine: &dyn Engine,
    case: &ReplayCase,
    fault: Option<&Fault>,
) -> Result<EngineReport, CaseFailure> {
    let program = &case.program;
    let stop = Location::line(CASE_SOURCE_NAME, program.final_mark.line);
    let request = RecordRequest::new(&case.binary).until(stop);
    let mut session = engine
        .record(&request)
        .map_err(|e| CaseFailure::from_engine(Stage::Record, "record", e))?;

    let result = (|| {
        let total_steps = session.total_steps();
        if total_steps == 0 {
            return Err(CaseFailure::at(Stage::Record, "recording has no steps"));
        }
        if let Some(fault) = fault {
            let fault = match fault {
                // A step inside this particular recording.
                Fault::CorruptReplay { .. } => Fault::CorruptReplay {
                    step: total_steps / 2,
                },
                other => other.clone(),
            };
            session
                .inject_fault(&fault)
                .map_err(|e| CaseFailure::from_engine(Stage::Record, "inject fault", e))?;
        }

        // Intermediate marks: go to the single arrival at each line.
        let mut marks_checked = 0;
        let mut previous_step = 0;
        for mark in &program.marks {
            let at = Location::line(CASE_SOURCE_NAME, mark.line);
            let step = goto_hit(session.as_mut(), &at, 1)
                .map_err(|e| CaseFailure::from_engine(Stage::Observe, "go to mark", e))?
                .ok_or_else(|| {
                    CaseFailure::at(
                        Stage::Observe,
                        format!(
                            "mark {} ({at}) was never reached in the recording",
                            mark.name
                        ),
                    )
                })?;
            if step <= previous_step && marks_checked > 0 {
                return Err(CaseFailure {
                    first_differing_step: Some(step),
                    ..CaseFailure::at(
                        Stage::Observe,
                        format!(
                            "mark {} was reached at step {step}, not after the previous mark at step {previous_step}",
                            mark.name
                        ),
                    )
                });
            }
            previous_step = step;
            check_mark(session.as_mut(), mark, step)?;
            marks_checked += 1;
        }

        // The recording stops on arrival at the final mark.
        session
            .seek(total_steps)
            .map_err(|e| CaseFailure::from_engine(Stage::Observe, "seek to end", e))?;
        check_mark(session.as_mut(), &program.final_mark, total_steps)?;
        marks_checked += 1;

        let report = session
            .verify_strict()
            .map_err(|e| CaseFailure::from_engine(Stage::Verify, "strict verification", e))?;
        if !report.is_clean() {
            return Err(CaseFailure {
                stage: Stage::Verify,
                not_wired: false,
                reason: "replay does not reproduce the recording".to_string(),
                first_differing_step: report.first_differing_step,
                mismatches: report.mismatches,
            });
        }
        if report.steps_checked != total_steps {
            return Err(CaseFailure::at(
                Stage::Verify,
                format!(
                    "strict verification covered {} of {total_steps} steps",
                    report.steps_checked
                ),
            ));
        }
        Ok(EngineReport {
            total_steps,
            marks_checked,
            verified_steps: report.steps_checked,
        })
    })();

    let closed = session.close();
    let report = result?;
    closed.map_err(|e| CaseFailure::from_engine(Stage::Verify, "close session", e))?;
    Ok(report)
}

/// Compare the checksum the engine prints at a mark with the expected one.
fn check_mark(
    session: &mut dyn chronos_tests::engine::Session,
    mark: &Mark,
    step: u64,
) -> Result<(), CaseFailure> {
    let mut expected = Observation::default();
    expected
        .vars
        .insert(mark.expr.clone(), mark.value.to_string());
    let actual = observe(session, &expected)
        .map_err(|e| CaseFailure::from_engine(Stage::Observe, "observe", e))?;
    let mismatches = compare(&expected, &actual);
    if mismatches.is_empty() {
        return Ok(());
    }
    Err(CaseFailure {
        stage: Stage::Observe,
        not_wired: false,
        reason: format!(
            "value at mark {} ({CASE_SOURCE_NAME}:{}) differs from the generator's",
            mark.name, mark.line
        ),
        first_differing_step: Some(step),
        mismatches,
    })
}

/// Run every requested stage for one seed and write an artifact if it
/// fails.
pub fn run_replay_case(config: &ReplayConfig, engine: &dyn Engine, seed: u64) -> CaseReport {
    let truth = generate_replay_program(seed);
    let kinds = truth.kinds.clone();
    let mut expected = truth.clone();
    if config.known_bad == Some(KnownBad::Standalone) {
        // Predict a different final value than the program computes.
        let wrong = truth.final_mark.value ^ 1;
        expected.stdout = format!("chk={wrong:016x}\n");
        expected.exit_code = (wrong & 63) as i32;
    }

    let mut passed = Vec::new();
    let mut total_steps = None;
    let outcome: Result<(), CaseFailure> = (|| {
        let mut case = build_case(config, expected.clone())?;
        passed.push(Stage::Compile);
        if config.compile_only {
            return Ok(());
        }
        check_standalone(config, &case)?;
        passed.push(Stage::Standalone);
        if config.standalone_only {
            return Ok(());
        }
        let fault = match config.known_bad {
            Some(KnownBad::ExpectedMark) => {
                case.program.marks[0].value = case.program.marks[0].value.wrapping_add(1);
                None
            }
            Some(KnownBad::Observation) => Some(Fault::Misreport(Mutation::Var("chk".to_string()))),
            Some(KnownBad::Replay) => Some(Fault::CorruptReplay { step: 0 }),
            Some(KnownBad::Standalone) | None => None,
        };
        let report = check_with_engine(engine, &case, fault.as_ref()).inspect_err(|f| {
            // Stages before the failing one did complete.
            for s in [Stage::Record, Stage::Observe] {
                if s < f.stage {
                    passed.push(s);
                }
            }
        })?;
        total_steps = Some(report.total_steps);
        passed.extend([Stage::Record, Stage::Observe, Stage::Verify]);
        Ok(())
    })();

    let case_dir = config.work_dir.join(format!("replay_{seed:016x}"));
    match outcome {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&case_dir);
            CaseReport {
                seed,
                verdict: Verdict::Pass,
                stages_passed: passed,
                failure: None,
                artifact_dir: None,
                kinds,
                total_steps,
            }
        }
        Err(failure) if failure.not_wired => {
            let _ = std::fs::remove_dir_all(&case_dir);
            CaseReport {
                seed,
                verdict: Verdict::NotWired,
                stages_passed: passed,
                failure: Some(failure),
                artifact_dir: None,
                kinds,
                total_steps,
            }
        }
        Err(failure) => {
            let artifact_dir = write_artifact(config, engine.name(), &expected, &failure)
                .inspect_err(|e| eprintln!("[chronos-fuzz] could not write artifact: {e}"))
                .ok();
            let _ = std::fs::remove_dir_all(&case_dir);
            CaseReport {
                seed,
                verdict: Verdict::Fail,
                stages_passed: passed,
                failure: Some(failure),
                artifact_dir,
                kinds,
                total_steps,
            }
        }
    }
}

/// The JSON document written next to the source of a failed case.
#[derive(Debug, Serialize)]
struct ArtifactDoc<'a> {
    schema: u32,
    lane: &'static str,
    seed: String,
    seed_decimal: u64,
    engine: &'a str,
    known_bad: Option<&'static str>,
    stage: &'static str,
    reason: &'a str,
    first_differing_step: Option<u64>,
    mismatches: &'a [FieldMismatch],
    expected: ExpectedDoc<'a>,
    snippet_kinds: Vec<&'static str>,
    compiler: CompilerDoc,
    rustc_version: &'static str,
    fuzz_version: &'static str,
    git_commit: Option<String>,
    host_arch: &'static str,
    host_os: &'static str,
    source_file: &'static str,
    repro: String,
}

#[derive(Debug, Serialize)]
struct ExpectedDoc<'a> {
    exit_code: i32,
    stdout: &'a str,
    marks: Vec<MarkDoc<'a>>,
}

#[derive(Debug, Serialize)]
struct MarkDoc<'a> {
    name: &'a str,
    line: u64,
    expr: &'a str,
    value: String,
    value_decimal: u64,
}

#[derive(Debug, Serialize)]
struct CompilerDoc {
    command: String,
    version: String,
    target: String,
    flags: Vec<String>,
    runner: Vec<String>,
}

/// The command that reruns one seed of the replay lane.
pub fn repro_command(seed: u64, known_bad: Option<KnownBad>) -> String {
    let mut cmd = format!("cargo run -p chronos-fuzz -- --lane replay --repro {seed:#x}");
    if let Some(kb) = known_bad {
        cmd.push_str(&format!(" --known-bad {}", kb.name()));
    }
    cmd
}

/// Write the artifact directory for a failed case and return its path.
///
/// The directory is `<artifacts>/replay-seed-<seed>/` and holds:
///
/// - `case.c`: the generated source, byte for byte;
/// - `artifact.json`: seed, failing stage and reason, first differing
///   step, expected and actual fields, the expected outcome, compiler
///   command, version, target and flags, the rustc version this tool was
///   built with, the git commit when available, and a repro command;
/// - `repro.txt`: the repro command on its own line.
pub fn write_artifact(
    config: &ReplayConfig,
    engine_name: &str,
    expected: &ReplayProgram,
    failure: &CaseFailure,
) -> Result<PathBuf, String> {
    let dir = config
        .artifacts_dir
        .join(format!("replay-seed-{:016x}", expected.seed));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let write = |name: &str, text: &str| {
        std::fs::write(dir.join(name), text).map_err(|e| format!("write {name}: {e}"))
    };
    write(CASE_SOURCE_NAME, &expected.source)?;

    let mut flags = config.toolchain.flags();
    flags.extend(config.extra_cflags.iter().cloned());
    let repro = repro_command(expected.seed, config.known_bad);
    let doc = ArtifactDoc {
        schema: 1,
        lane: "replay",
        seed: format!("{:#018x}", expected.seed),
        seed_decimal: expected.seed,
        engine: engine_name,
        known_bad: config.known_bad.map(KnownBad::name),
        stage: failure.stage.name(),
        reason: &failure.reason,
        first_differing_step: failure.first_differing_step,
        mismatches: &failure.mismatches,
        expected: ExpectedDoc {
            exit_code: expected.exit_code,
            stdout: &expected.stdout,
            marks: expected
                .all_marks()
                .map(|m| MarkDoc {
                    name: &m.name,
                    line: m.line,
                    expr: &m.expr,
                    value: format!("{:#018x}", m.value),
                    value_decimal: m.value,
                })
                .collect(),
        },
        snippet_kinds: expected.kinds.iter().map(|k| k.name()).collect(),
        compiler: CompilerDoc {
            command: config.toolchain.cc.clone(),
            version: config.toolchain.version(),
            target: config.toolchain.machine(),
            flags,
            runner: config.toolchain.runner.clone(),
        },
        rustc_version: crate::RUSTC_VERSION,
        fuzz_version: env!("CARGO_PKG_VERSION"),
        git_commit: git_commit(),
        host_arch: std::env::consts::ARCH,
        host_os: std::env::consts::OS,
        source_file: CASE_SOURCE_NAME,
        repro: repro.clone(),
    };
    let mut json =
        serde_json::to_string_pretty(&doc).map_err(|e| format!("encode artifact: {e}"))?;
    json.push('\n');
    write("artifact.json", &json)?;
    write("repro.txt", &format!("{repro}\n"))?;
    Ok(dir)
}

/// The current git commit, when run inside a checkout with git at hand.
fn git_commit() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Totals of a replay-lane run.
#[derive(Debug)]
pub struct ReplaySummary {
    /// Engine name.
    pub engine: String,
    /// One entry per seed, in run order.
    pub cases: Vec<CaseReport>,
    /// The known-bad mode, if the run was broken on purpose.
    pub known_bad: Option<KnownBad>,
    /// True when only compile and standalone stages were requested.
    pub standalone_only: bool,
    /// True when only the compile stage was requested.
    pub compile_only: bool,
}

/// Overall result of a replay-lane run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneResult {
    /// Everything requested ran and agreed (or, in a known-bad run,
    /// every case was caught at the right stage).
    Pass,
    /// At least one case failed (or, in a known-bad run, slipped through).
    Fail,
    /// Nothing failed, but the engine stages could not run.
    Incomplete,
}

impl LaneResult {
    /// Process exit code: 0 pass, 1 fail, 2 incomplete.
    pub fn exit_code(self) -> i32 {
        match self {
            LaneResult::Pass => 0,
            LaneResult::Fail => 1,
            LaneResult::Incomplete => 2,
        }
    }
}

impl ReplaySummary {
    /// Whether a case counts as good for this run. In a known-bad run a
    /// case is good when it failed at the stage that must catch the
    /// defect, with an artifact on disk.
    pub fn case_ok(&self, case: &CaseReport) -> bool {
        match self.known_bad {
            None => case.verdict == Verdict::Pass,
            Some(kb) => {
                case.verdict == Verdict::Fail
                    && case
                        .failure
                        .as_ref()
                        .is_some_and(|f| f.stage == kb.caught_by() && !f.mismatches.is_empty())
                    && case.artifact_dir.is_some()
            }
        }
    }

    /// Overall result.
    pub fn result(&self) -> LaneResult {
        if self.cases.is_empty() {
            return LaneResult::Fail;
        }
        let mut incomplete = false;
        for case in &self.cases {
            if case.verdict == Verdict::NotWired {
                incomplete = true;
            } else if !self.case_ok(case) {
                return LaneResult::Fail;
            }
        }
        if incomplete {
            LaneResult::Incomplete
        } else {
            LaneResult::Pass
        }
    }

    /// The seeds that were run.
    pub fn seeds(&self) -> Vec<u64> {
        self.cases.iter().map(|c| c.seed).collect()
    }

    /// The report printed at the end of a run.
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "---- chronos-fuzz report: replay lane ----");
        let _ = writeln!(out, "engine    : {}", self.engine);
        let scope = if self.compile_only {
            "compile only; nothing was run, recorded or replayed"
        } else if self.standalone_only {
            "compile + standalone run only; REPLAY NOT EXERCISED"
        } else {
            "compile, standalone run, record, observe at marks, strict verify"
        };
        let _ = writeln!(out, "stages    : {scope}");
        if let Some(kb) = self.known_bad {
            let _ = writeln!(
                out,
                "known-bad : {} (every case must FAIL at the {} stage)",
                kb.name(),
                kb.caught_by().name()
            );
        }
        let count = |v: Verdict| self.cases.iter().filter(|c| c.verdict == v).count();
        let _ = writeln!(out, "cases     : {}", self.cases.len());
        let _ = writeln!(out, "passed    : {}", count(Verdict::Pass));
        let _ = writeln!(out, "failed    : {}", count(Verdict::Fail));
        let _ = writeln!(out, "not wired : {}", count(Verdict::NotWired));
        let _ = writeln!(out, "coverage  : snippet kind = seeds containing it");
        for (kind, n) in coverage(&self.seeds()) {
            let _ = writeln!(out, "  {:<10} {n}", kind.name());
        }
        for case in &self.cases {
            let Some(failure) = &case.failure else {
                continue;
            };
            let label = match case.verdict {
                Verdict::NotWired => "NOT WIRED",
                _ if self.known_bad.is_some() && self.case_ok(case) => "CAUGHT",
                _ => "FAIL",
            };
            let _ = writeln!(out, "  {label} seed {0:#018x} ({0})", case.seed);
            let _ = writeln!(out, "       stage    : {}", failure.stage.name());
            let _ = writeln!(out, "       reason   : {}", failure.reason);
            if let Some(step) = failure.first_differing_step {
                let _ = writeln!(out, "       step     : {step}");
            }
            for m in &failure.mismatches {
                let _ = writeln!(
                    out,
                    "       mismatch : {} expected {:?} actual {:?}",
                    m.field, m.expected, m.actual
                );
            }
            if let Some(dir) = &case.artifact_dir {
                let _ = writeln!(out, "       artifacts: {}", dir.display());
            }
            if case.verdict == Verdict::Fail {
                let _ = writeln!(
                    out,
                    "       repro    : {}",
                    repro_command(case.seed, self.known_bad)
                );
            }
        }
        if self.known_bad.is_some() {
            for case in self.cases.iter().filter(|c| c.verdict == Verdict::Pass) {
                let _ = writeln!(
                    out,
                    "  MISSED seed {0:#018x} ({0}): the deliberate defect was not detected",
                    case.seed
                );
            }
        }
        let line = match self.result() {
            LaneResult::Pass if self.known_bad.is_some() => {
                "PASS (known-bad self-test: every deliberate defect was caught)".to_string()
            }
            LaneResult::Pass if self.compile_only => {
                "PASS (compile only; replay not exercised)".to_string()
            }
            LaneResult::Pass if self.standalone_only => {
                "PASS (standalone stages only; replay not exercised)".to_string()
            }
            LaneResult::Pass => "PASS".to_string(),
            LaneResult::Fail => "FAIL".to_string(),
            LaneResult::Incomplete => {
                "INCOMPLETE (engine oracle not wired; replay was not exercised and nothing is claimed about it)"
                    .to_string()
            }
        };
        let _ = writeln!(out, "result    : {line}");
        out
    }
}

/// Run the replay lane over `seeds`, stopping early when `keep_going`
/// says so (used for time budgets). At least one seed always runs.
pub fn run_replay_lane(
    config: &ReplayConfig,
    engine: &dyn Engine,
    seeds: impl IntoIterator<Item = u64>,
    mut keep_going: impl FnMut() -> bool,
) -> ReplaySummary {
    let mut cases = Vec::new();
    for seed in seeds {
        if !cases.is_empty() && !keep_going() {
            break;
        }
        let report = run_replay_case(config, engine, seed);
        if config.verbose {
            let word = match report.verdict {
                Verdict::Pass => "PASS",
                Verdict::Fail => "FAIL",
                Verdict::NotWired => "NOT WIRED",
            };
            eprintln!("[chronos-fuzz] replay seed {seed:#018x} {word}");
        }
        cases.push(report);
    }
    ReplaySummary {
        engine: engine.name().to_string(),
        cases,
        known_bad: config.known_bad,
        standalone_only: config.standalone_only,
        compile_only: config.compile_only,
    }
}

/// The directory a passing run must leave empty of case folders.
pub fn leftover_case_dirs(work_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(work_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("replay_"))
                })
                .collect()
        })
        .unwrap_or_default()
}

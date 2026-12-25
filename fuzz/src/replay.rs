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
//! [`chronos_tests::engine::Engine`], which is the Chronos recorder on
//! AArch64 Linux. On any other host they end in a "not wired" verdict,
//! which is reported as incomplete and never as a pass. Verification is
//! strict: every step, one attempt, no retries. Any failure leaves an artifact directory behind with everything
//! needed to look at the case again (see [`write_artifact`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use chronos_tests::engine::{
    goto_hit, observe, replayed_step_near, Boundary, Engine, EngineError, Fault, Location,
    RecordRequest,
};
use chronos_tests::obs::{compare, FieldMismatch, Observation};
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
    /// Flip a bit of the stored checksum in the replayed process's
    /// memory at the first mark, so what the debugger shows there is
    /// wrong. Caught by the observe stage.
    Observation,
    /// Flip a bit of a register in the replayed process halfway through
    /// the recording. Caught by the verify stage.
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
    /// What the engine stages covered, for a case that passed them all.
    pub engine: Option<EngineReport>,
    /// Wall-clock time of the whole case, in milliseconds.
    pub wall_ms: u64,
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
    /// Steps between checkpoints for every recording. `None` picks one
    /// per program from its recorded length (see
    /// [`checkpoint_interval_for`]).
    pub checkpoint_interval: Option<u64>,
}

/// The engine's own checkpoint interval (`RecordOptions::default()`).
const ENGINE_DEFAULT_INTERVAL: u64 = 64;

/// The checkpoint interval the lane uses for a recording of `total_steps`
/// steps when none is given: the smallest power of two from 16 up that
/// keeps the recording within 800 checkpoints.
///
/// Strict verification rebuilds every step from the nearest checkpoint,
/// so its cost per step grows with the interval, and the engine stops
/// taking checkpoints after 1024. The length of a program's recording is
/// fixed by its seed, so a case reproduces with the same interval.
pub fn checkpoint_interval_for(total_steps: u64) -> u64 {
    let mut interval = 16;
    while total_steps / interval > 800 {
        interval *= 2;
    }
    interval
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
    /// Points covered by strict verification (every step, 0 to the last).
    pub verified_points: u64,
    /// The same, per boundary class.
    pub by_boundary: BTreeMap<Boundary, u64>,
    /// Retained checkpoints.
    pub checkpoints: u64,
    /// Steps between checkpoints in this recording.
    pub checkpoint_interval: u64,
    /// Mismatching fields, acquisition errors and retries the strict
    /// pass reported. A passing case has zero of each; they are carried
    /// from the engine's report rather than assumed.
    pub mismatching_fields: u64,
    /// See `mismatching_fields`.
    pub acquisition_errors: u64,
    /// See `mismatching_fields`.
    pub retries: u64,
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
/// `known_bad` arms the matching deliberate defect after recording. The
/// session is closed on every path. Verification is strict: every step,
/// one attempt, and any mismatch or acquisition error fails the case.
pub fn check_with_engine(
    engine: &dyn Engine,
    case: &ReplayCase,
    known_bad: Option<KnownBad>,
    checkpoint_interval: Option<u64>,
) -> Result<EngineReport, CaseFailure> {
    let program = &case.program;
    let stop = Location::line(CASE_SOURCE_NAME, program.final_mark.line);
    let mut request = RecordRequest::new(&case.binary).until(stop);
    request.checkpoint_interval = checkpoint_interval;
    let record = |request: &RecordRequest| {
        engine
            .record(request)
            .map_err(|e| CaseFailure::from_engine(Stage::Record, "record", e))
    };
    let mut session = record(&request)?;
    let mut interval = checkpoint_interval.unwrap_or(ENGINE_DEFAULT_INTERVAL);
    if checkpoint_interval.is_none() {
        // The first recording (engine defaults) tells how long the program
        // is; record again if another interval suits that length.
        let chosen = checkpoint_interval_for(session.total_steps());
        if chosen != interval {
            session
                .close()
                .map_err(|e| CaseFailure::from_engine(Stage::Record, "close session", e))?;
            request.checkpoint_interval = Some(chosen);
            session = record(&request)?;
            interval = chosen;
        }
    }

    let result = (|| {
        let total_steps = session.total_steps();
        if total_steps == 0 {
            return Err(CaseFailure::at(Stage::Record, "recording has no steps"));
        }
        let stats = session.stats();
        if stats.exit_code.is_some() {
            return Err(CaseFailure::at(
                Stage::Record,
                format!(
                    "the program exited (status {:?}) before reaching the final mark",
                    stats.exit_code
                ),
            ));
        }
        let inject = |session: &mut dyn chronos_tests::engine::Session, fault: Fault| {
            session
                .inject_fault(&fault)
                .map_err(|e| CaseFailure::from_engine(Stage::Record, "inject fault", e))
        };
        if known_bad == Some(KnownBad::Replay) {
            let step = replayed_step_near(&stats, total_steps / 2).ok_or_else(|| {
                CaseFailure::at(
                    Stage::Record,
                    "no replayed step to damage in this recording",
                )
            })?;
            inject(session.as_mut(), Fault::CorruptReplay { step })?;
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
            if known_bad == Some(KnownBad::Observation) && marks_checked == 0 {
                // Real damage: the stored checksum is changed in the
                // memory of every replayed process that reaches this step.
                inject(
                    session.as_mut(),
                    Fault::CorruptVariable {
                        step,
                        expr: mark.expr.clone(),
                    },
                )?;
            }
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
        if !report.strict_pass() {
            return Err(CaseFailure {
                stage: Stage::Verify,
                not_wired: false,
                reason: format!(
                    "strict replay verification failed: {} of {} points mismatched ({} fields), \
                     {} acquisition error(s), {} retries",
                    report.mismatched_points(),
                    report.points_checked,
                    report.mismatches.len(),
                    report.acquisition_errors.len(),
                    report.retries
                ),
                first_differing_step: report.first_differing_step(),
                mismatches: report.first_field_mismatches(),
            });
        }
        if report.points_checked != total_steps + 1 {
            return Err(CaseFailure::at(
                Stage::Verify,
                format!(
                    "strict verification covered {} of {} points",
                    report.points_checked,
                    total_steps + 1
                ),
            ));
        }
        Ok(EngineReport {
            total_steps,
            marks_checked,
            verified_points: report.points_checked,
            by_boundary: report.by_boundary.clone(),
            checkpoints: stats.checkpoint_steps.len() as u64,
            checkpoint_interval: interval,
            mismatching_fields: report.mismatches.len() as u64,
            acquisition_errors: report.acquisition_errors.len() as u64,
            retries: report.retries,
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
    let mut engine_report = None;
    let started = std::time::Instant::now();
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
        if config.known_bad == Some(KnownBad::ExpectedMark) {
            // The expectation is wrong, the engine is left alone.
            case.program.marks[0].value = case.program.marks[0].value.wrapping_add(1);
        }
        let report = check_with_engine(engine, &case, config.known_bad, config.checkpoint_interval)
            .inspect_err(|f| {
                // Stages before the failing one did complete.
                for s in [Stage::Record, Stage::Observe] {
                    if s < f.stage {
                        passed.push(s);
                    }
                }
            })?;
        total_steps = Some(report.total_steps);
        engine_report = Some(report);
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
                engine: engine_report.clone(),
                wall_ms: started.elapsed().as_millis() as u64,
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
                engine: engine_report.clone(),
                wall_ms: started.elapsed().as_millis() as u64,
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
                engine: engine_report.clone(),
                wall_ms: started.elapsed().as_millis() as u64,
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

/// One case in the machine-readable summary.
#[derive(Debug, Serialize)]
struct CaseDoc {
    seed: u64,
    verdict: &'static str,
    stages_passed: Vec<&'static str>,
    snippet_kinds: Vec<&'static str>,
    total_steps: Option<u64>,
    checkpoint_interval: Option<u64>,
    checkpoints: Option<u64>,
    marks_checked: Option<u32>,
    verified_points: Option<u64>,
    points_by_boundary: Option<BTreeMap<Boundary, u64>>,
    wall_ms: u64,
    failed_stage: Option<&'static str>,
    failure: Option<String>,
    first_differing_step: Option<u64>,
    artifact_dir: Option<String>,
}

/// The machine-readable summary of a replay-lane run.
#[derive(Debug, Serialize)]
struct SummaryDoc {
    schema: u32,
    lane: &'static str,
    engine: String,
    stages: &'static str,
    verification: &'static str,
    known_bad: Option<&'static str>,
    result: &'static str,
    cases: usize,
    passed: usize,
    failed: usize,
    not_wired: usize,
    caught_known_bad: Option<usize>,
    total_steps: u64,
    marks_checked: u64,
    verified_points: u64,
    points_by_boundary: BTreeMap<Boundary, u64>,
    mismatches_in_passing_cases: u64,
    acquisition_errors_in_passing_cases: u64,
    retries: u64,
    seeds: Vec<u64>,
    snippet_coverage: BTreeMap<&'static str, usize>,
    wall_seconds: u64,
    compiler: String,
    compiler_target: String,
    rustc_version: &'static str,
    git_commit: Option<String>,
    environment: serde_json::Value,
    case_reports: Vec<CaseDoc>,
}

impl ReplaySummary {
    /// The machine-readable form of this run, as pretty JSON.
    pub fn to_json(&self, config: &ReplayConfig) -> String {
        let count = |v: Verdict| self.cases.iter().filter(|c| c.verdict == v).count();
        let engine_reports = || self.cases.iter().filter_map(|c| c.engine.as_ref());
        let mut by_boundary: BTreeMap<Boundary, u64> = BTreeMap::new();
        for e in engine_reports() {
            for (class, n) in &e.by_boundary {
                *by_boundary.entry(*class).or_insert(0) += n;
            }
        }
        let doc = SummaryDoc {
            schema: 1,
            lane: "replay",
            engine: self.engine.clone(),
            stages: if self.compile_only {
                "compile only; replay not exercised"
            } else if self.standalone_only {
                "compile + standalone; replay not exercised"
            } else {
                "compile, standalone, record, observe at marks, strict verify"
            },
            verification: "strict: every step, start, end and checkpoint boundaries included, one attempt per step",
            known_bad: self.known_bad.map(KnownBad::name),
            result: match self.result() {
                LaneResult::Pass => "pass",
                LaneResult::Fail => "fail",
                LaneResult::Incomplete => "incomplete",
            },
            cases: self.cases.len(),
            passed: count(Verdict::Pass),
            failed: count(Verdict::Fail),
            not_wired: count(Verdict::NotWired),
            caught_known_bad: self
                .known_bad
                .map(|_| self.cases.iter().filter(|c| self.case_ok(c)).count()),
            total_steps: engine_reports().map(|e| e.total_steps).sum(),
            marks_checked: engine_reports().map(|e| u64::from(e.marks_checked)).sum(),
            verified_points: engine_reports().map(|e| e.verified_points).sum(),
            points_by_boundary: by_boundary,
            mismatches_in_passing_cases: engine_reports().map(|e| e.mismatching_fields).sum(),
            acquisition_errors_in_passing_cases: engine_reports()
                .map(|e| e.acquisition_errors)
                .sum(),
            retries: engine_reports().map(|e| e.retries).sum(),
            seeds: self.seeds(),
            snippet_coverage: coverage(&self.seeds())
                .into_iter()
                .map(|(k, n)| (k.name(), n))
                .collect(),
            wall_seconds: self.cases.iter().map(|c| c.wall_ms).sum::<u64>() / 1000,
            compiler: config.toolchain.version(),
            compiler_target: config.toolchain.machine(),
            rustc_version: crate::RUSTC_VERSION,
            git_commit: git_commit(),
            environment: chronos_tests::environment_note(),
            case_reports: self
                .cases
                .iter()
                .map(|c| CaseDoc {
                    seed: c.seed,
                    verdict: match c.verdict {
                        Verdict::Pass => "pass",
                        Verdict::Fail => "fail",
                        Verdict::NotWired => "not_wired",
                    },
                    stages_passed: c.stages_passed.iter().map(|s| s.name()).collect(),
                    snippet_kinds: c.kinds.iter().map(|k| k.name()).collect(),
                    total_steps: c.total_steps,
                    checkpoint_interval: c.engine.as_ref().map(|e| e.checkpoint_interval),
                    checkpoints: c.engine.as_ref().map(|e| e.checkpoints),
                    marks_checked: c.engine.as_ref().map(|e| e.marks_checked),
                    verified_points: c.engine.as_ref().map(|e| e.verified_points),
                    points_by_boundary: c.engine.as_ref().map(|e| e.by_boundary.clone()),
                    wall_ms: c.wall_ms,
                    failed_stage: c.failure.as_ref().map(|f| f.stage.name()),
                    failure: c.failure.as_ref().map(|f| f.reason.clone()),
                    first_differing_step: c.failure.as_ref().and_then(|f| f.first_differing_step),
                    artifact_dir: c.artifact_dir.as_ref().map(|d| d.display().to_string()),
                })
                .collect(),
        };
        let mut text = serde_json::to_string_pretty(&doc)
            .unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"));
        text.push('\n');
        text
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
            let detail = report.engine.as_ref().map_or_else(String::new, |e| {
                format!(
                    " steps={} checkpoint_interval={} verified_points={} marks={}",
                    e.total_steps, e.checkpoint_interval, e.verified_points, e.marks_checked
                )
            });
            eprintln!(
                "[chronos-fuzz] replay seed {seed:#018x} {word}{detail} ({:.1}s)",
                report.wall_ms as f64 / 1000.0
            );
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

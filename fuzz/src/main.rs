//! chronos-fuzz CLI. Two lanes, chosen with `--lane`:
//!
//! - `smoke` (default): compile and run generated programs. Checks the
//!   generator and the toolchain; does not record or replay anything.
//! - `replay`: controlled programs with generator-computed expectations,
//!   judged stage by stage up to strict replay verification.
//!
//! Typical invocations:
//!   chronos-fuzz --lane smoke --duration 60
//!   chronos-fuzz --lane replay --curated
//!   chronos-fuzz --lane replay --seed-range 1000..1200
//!   chronos-fuzz --lane replay --duration 600 --seed 7
//!   chronos-fuzz --lane replay --repro 0x2a
//!   chronos-fuzz --lane replay --curated --known-bad standalone

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use clap::{Parser, ValueEnum};

use chronos_fuzz::replay::{run_replay_lane, KnownBad, ReplayConfig};
use chronos_fuzz::replay_gen::{coverage, CURATED_SEEDS};
use chronos_fuzz::{
    attached_engine, run_repro, run_session, CompileRunSmokeOracle, FuzzConfig, SplitMix64,
    Summary, Toolchain,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Lane {
    /// Compile and run generated programs. Does NOT exercise record or replay.
    Smoke,
    /// Record, observe and verify controlled programs against expected values.
    Replay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum KnownBadArg {
    /// Predict the wrong output; the standalone stage must fail.
    Standalone,
    /// Predict the wrong value at the first mark; the observe stage must fail.
    ExpectedMark,
    /// Make the engine misreport the checksum; the observe stage must fail.
    Observation,
    /// Disturb the replay; strict verification must fail.
    Replay,
}

impl From<KnownBadArg> for KnownBad {
    fn from(arg: KnownBadArg) -> Self {
        match arg {
            KnownBadArg::Standalone => KnownBad::Standalone,
            KnownBadArg::ExpectedMark => KnownBad::ExpectedMark,
            KnownBadArg::Observation => KnownBad::Observation,
            KnownBadArg::Replay => KnownBad::Replay,
        }
    }
}

/// Seeded C-program generators for Chronos.
///
/// The smoke lane only compiles and runs programs; it does not exercise
/// record or replay. The replay lane checks recordings against values
/// the generator computed in advance. Exit codes: 0 pass, 1 failure,
/// 2 incomplete (the replay lane ran without an attached engine).
#[derive(Parser, Debug)]
#[command(name = "chronos-fuzz", version, about, long_about)]
struct Args {
    /// Which lane to run.
    #[arg(long, value_enum, default_value_t = Lane::Smoke)]
    lane: Lane,

    /// Replay lane: run exactly these seeds (comma separated, decimal or
    /// 0x-hex).
    #[arg(long, value_delimiter = ',', value_parser = parse_seed)]
    seeds: Vec<u64>,

    /// Replay lane: run the built-in curated seed list (the default when
    /// no other seed selection is given).
    #[arg(long)]
    curated: bool,

    /// Replay lane: run every seed in START..END (END excluded).
    #[arg(long, value_parser = parse_seed_range)]
    seed_range: Option<(u64, u64)>,

    /// Wall-clock budget in seconds for a seed stream derived from
    /// --seed. At least one case always runs. Smoke lane default: 60.
    #[arg(long)]
    duration: Option<u64>,

    /// Base seed of the stream used with --duration. Default: derived
    /// from the clock and printed.
    #[arg(long, value_parser = parse_seed)]
    seed: Option<u64>,

    /// Hard cap on the number of cases.
    #[arg(long)]
    cases: Option<u64>,

    /// Rerun exactly one case with this seed (as printed in a failure
    /// report), then exit.
    #[arg(long, value_parser = parse_seed)]
    repro: Option<u64>,

    /// Directory for failure artifacts (seed, source, versions, flags,
    /// first differing step, expected and actual fields).
    /// Default: <workspace>/target/fuzz-artifacts.
    #[arg(long)]
    artifacts: Option<PathBuf>,

    /// Scratch directory. Default: <workspace>/target/fuzz.
    #[arg(long)]
    work_dir: Option<PathBuf>,

    /// Per-case run timeout in seconds.
    #[arg(long, default_value_t = 10)]
    timeout: u64,

    /// C compiler. Use a cross compiler together with --compile-only or
    /// --runner to check AArch64 builds from another host.
    #[arg(long, default_value = "gcc")]
    cc: String,

    /// Command used to run compiled binaries (the binary path is
    /// appended), e.g. an emulator. Split on whitespace.
    #[arg(long)]
    runner: Option<String>,

    /// Replay lane: steps between checkpoints for every recording.
    /// Default: chosen per program from the length of its recording
    /// (16 for up to 12,800 steps, doubling from there).
    #[arg(long)]
    checkpoint_interval: Option<u64>,

    /// Replay lane: also write the run's result as JSON to this file
    /// (counts, per-seed steps and verified points by boundary class).
    #[arg(long)]
    summary_json: Option<PathBuf>,

    /// Replay lane: stop after compiling.
    #[arg(long)]
    compile_only: bool,

    /// Replay lane: stop after the standalone run. Replay is then not
    /// exercised and the report says so.
    #[arg(long)]
    standalone_only: bool,

    /// Replay lane: build with the undefined-behaviour and address
    /// sanitizers. Requires --standalone-only.
    #[arg(long, requires = "standalone_only")]
    sanitize: bool,

    /// Replay lane self-test: break the run on purpose. The run passes
    /// only if every case fails at the stage that must catch the defect.
    #[arg(long, value_enum)]
    known_bad: Option<KnownBadArg>,

    /// Replay lane: print which snippet kinds the selected seeds contain
    /// and exit without running anything.
    #[arg(long)]
    list_coverage: bool,

    /// Print a line per case.
    #[arg(long, short)]
    verbose: bool,
}

fn parse_seed(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    parsed.map_err(|e| format!("invalid seed `{s}`: {e}"))
}

fn parse_seed_range(s: &str) -> Result<(u64, u64), String> {
    let (lo, hi) = s
        .split_once("..")
        .ok_or_else(|| format!("invalid range `{s}`: expected START..END"))?;
    let (lo, hi) = (parse_seed(lo)?, parse_seed(hi)?);
    if lo >= hi {
        return Err(format!("invalid range `{s}`: START must be below END"));
    }
    Ok((lo, hi))
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let root = chronos_tests::workspace_root().context("locating workspace root")?;
    let work_dir = args
        .work_dir
        .clone()
        .unwrap_or_else(|| root.join("target").join("fuzz"));
    let toolchain = Toolchain {
        cc: args.cc.clone(),
        runner: args
            .runner
            .as_deref()
            .map(|r| r.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default(),
    };

    let code = match args.lane {
        Lane::Smoke => run_smoke(&args, work_dir, toolchain)?,
        Lane::Replay => run_replay(
            &args,
            work_dir,
            root.join("target/fuzz-artifacts"),
            toolchain,
        )?,
    };
    std::process::exit(code);
}

fn run_smoke(args: &Args, work_dir: PathBuf, toolchain: Toolchain) -> anyhow::Result<i32> {
    if !args.seeds.is_empty() || args.curated || args.seed_range.is_some() {
        bail!("--seeds, --curated and --seed-range select replay-lane programs; use --lane replay");
    }
    if args.known_bad.is_some() || args.compile_only || args.standalone_only {
        bail!("--known-bad, --compile-only and --standalone-only belong to --lane replay");
    }
    if !toolchain.can_run() {
        bail!(
            "`{}` builds for {}, which cannot run here; pass --runner",
            toolchain.cc,
            toolchain.machine()
        );
    }
    let base_seed = args.seed.unwrap_or_else(clock_seed);
    let duration = args.duration.unwrap_or(60);
    let config = FuzzConfig {
        base_seed,
        duration: Duration::from_secs(duration),
        max_cases: args.cases,
        work_dir,
        verbose: args.verbose,
        toolchain: toolchain.clone(),
    };
    let oracle = CompileRunSmokeOracle::new(Duration::from_secs(args.timeout), toolchain);
    eprintln!("[chronos-fuzz] smoke lane: compile and run only; record/replay is NOT exercised");
    let summary = match args.repro {
        Some(case_seed) => {
            eprintln!("[chronos-fuzz] reproducing single case {case_seed:#018x}");
            run_repro(&config, &oracle, case_seed).context("repro run failed")?
        }
        None => {
            eprintln!(
                "[chronos-fuzz] base seed {base_seed} ({base_seed:#018x}), budget {duration}s"
            );
            run_session(&config, &oracle).context("smoke session failed")?
        }
    };
    print_smoke_report(&summary, &config);
    Ok(if summary.all_passed() { 0 } else { 1 })
}

fn print_smoke_report(summary: &Summary, config: &FuzzConfig) {
    println!("---- chronos-fuzz report: compile/run smoke lane ----");
    println!("scope     : generated programs compile and exit 0; record/replay NOT exercised");
    println!("base seed : {0} ({0:#018x})", summary.base_seed);
    println!("oracle    : {}", summary.oracle);
    println!("generated : {}", summary.generated);
    println!("passed    : {}", summary.passed);
    println!("failed    : {}", summary.failures.len());
    for f in &summary.failures {
        println!("  FAIL seed {0:#018x} ({0})", f.case_seed);
        println!("       reason   : {}", f.reason);
        println!("       artifacts: {}", f.kept_dir.display());
        println!(
            "       repro    : cargo run -p chronos-fuzz -- --lane smoke --repro {}",
            f.case_seed
        );
    }
    if summary.failures.is_empty() {
        println!("result    : PASS (smoke only; says nothing about replay)");
    } else {
        println!("result    : FAIL ({} case(s))", summary.failures.len());
        println!("work dir  : {}", config.work_dir.display());
    }
}

fn run_replay(
    args: &Args,
    work_dir: PathBuf,
    default_artifacts: PathBuf,
    toolchain: Toolchain,
) -> anyhow::Result<i32> {
    // Seed selection, most specific first.
    let stream_base = args.seed.unwrap_or_else(clock_seed);
    let (label, seeds): (String, Box<dyn Iterator<Item = u64>>) = if let Some(seed) = args.repro {
        (
            format!("repro of seed {seed:#x}"),
            Box::new([seed].into_iter()),
        )
    } else if !args.seeds.is_empty() {
        (
            "explicit seed list".to_string(),
            Box::new(args.seeds.clone().into_iter()),
        )
    } else if let Some((lo, hi)) = args.seed_range {
        (format!("seed range {lo}..{hi}"), Box::new(lo..hi))
    } else if args.duration.is_some() && !args.curated {
        let mut stream = SplitMix64::new(stream_base);
        (
            format!("seed stream from base {stream_base} ({stream_base:#018x})"),
            Box::new(std::iter::repeat_with(move || stream.next_u64())),
        )
    } else {
        (
            "curated seed list".to_string(),
            Box::new(CURATED_SEEDS.into_iter()),
        )
    };
    let seeds: Box<dyn Iterator<Item = u64>> = match args.cases {
        Some(cap) => Box::new(seeds.take(cap as usize)),
        None => seeds,
    };

    if args.list_coverage {
        let list: Vec<u64> = seeds.take(100_000).collect();
        println!("coverage of {} seed(s) ({label}):", list.len());
        for (kind, n) in coverage(&list) {
            println!("  {:<10} {n}", kind.name());
        }
        return Ok(0);
    }

    if !args.compile_only && !toolchain.can_run() {
        bail!(
            "`{}` builds for {}, which cannot run here; pass --compile-only or --runner",
            toolchain.cc,
            toolchain.machine()
        );
    }
    let known_bad: Option<KnownBad> = args.known_bad.map(Into::into);
    if known_bad.is_some() && args.compile_only {
        bail!("--known-bad needs at least the standalone stage; drop --compile-only");
    }
    if matches!(known_bad, Some(kb) if kb != KnownBad::Standalone) && args.standalone_only {
        bail!("this --known-bad mode is caught by an engine stage; drop --standalone-only");
    }

    let config = ReplayConfig {
        toolchain,
        work_dir,
        artifacts_dir: args.artifacts.clone().unwrap_or(default_artifacts),
        timeout: Duration::from_secs(args.timeout),
        compile_only: args.compile_only,
        standalone_only: args.standalone_only,
        known_bad,
        extra_cflags: if args.sanitize {
            ["-fsanitize=undefined,address", "-fno-sanitize-recover=all"]
                .map(String::from)
                .to_vec()
        } else {
            Vec::new()
        },
        verbose: args.verbose,
        checkpoint_interval: args.checkpoint_interval,
    };
    std::fs::create_dir_all(&config.work_dir)
        .with_context(|| format!("creating {}", config.work_dir.display()))?;

    let engine = attached_engine();
    eprintln!(
        "[chronos-fuzz] replay lane: {label}; engine `{}`; compiler {} ({})",
        engine.name(),
        config.toolchain.version(),
        config.toolchain.machine()
    );
    let started = Instant::now();
    let budget = args.duration.map(Duration::from_secs);
    let summary = run_replay_lane(&config, engine.as_ref(), seeds, || {
        budget.is_none_or(|b| started.elapsed() < b)
    });
    print!("{}", summary.render());
    if let Some(path) = &args.summary_json {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(path, summary.to_json(&config))
            .with_context(|| format!("writing {}", path.display()))?;
        println!("summary   : {}", path.display());
    }
    Ok(summary.result().exit_code())
}

/// Entropy-free fallback seed: nanoseconds since the epoch, mixed a bit.
fn clock_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x5EED);
    nanos ^ (std::process::id() as u64).rotate_left(32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_parse_as_decimal_or_hex() {
        assert_eq!(parse_seed("42"), Ok(42));
        assert_eq!(parse_seed("0x2a"), Ok(42));
        assert!(parse_seed("nope").is_err());
    }

    #[test]
    fn seed_ranges_are_half_open_and_ordered() {
        assert_eq!(parse_seed_range("5..9"), Ok((5, 9)));
        assert_eq!(parse_seed_range("0x10..0x20"), Ok((16, 32)));
        assert!(parse_seed_range("9..5").is_err());
        assert!(parse_seed_range("5").is_err());
    }

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }

    #[test]
    fn lane_and_seed_list_parse() {
        let args = Args::parse_from(["chronos-fuzz", "--lane", "replay", "--seeds", "1,0x2,3"]);
        assert_eq!(args.lane, Lane::Replay);
        assert_eq!(args.seeds, [1, 2, 3]);
        let args = Args::parse_from(["chronos-fuzz"]);
        assert_eq!(args.lane, Lane::Smoke);
    }
}

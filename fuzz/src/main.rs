//! chronos-fuzz CLI: bounded, seeded fuzzing of Chronos's nondeterminism
//! handling. See lib.rs for the generator and oracle machinery.
//!
//! Typical invocations:
//!   chronos-fuzz --duration 60
//!   chronos-fuzz --duration 300 --seed 12345
//!   chronos-fuzz --repro 0xdeadbeefcafef00d   (rerun one failing case)

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use clap::Parser;

use chronos_fuzz::{run_repro, run_session, FuzzConfig, StandaloneRunOracle, Summary};

/// Seeded C-program fuzzer for Chronos (SPEC §6).
#[derive(Parser, Debug)]
#[command(name = "chronos-fuzz", version, about)]
struct Args {
    /// Wall-clock budget in seconds (at least one case always runs).
    #[arg(long, default_value_t = 60)]
    duration: u64,

    /// Base seed for the case stream. Default: derived from the clock
    /// (printed, so any session is reproducible after the fact).
    #[arg(long)]
    seed: Option<u64>,

    /// Hard cap on the number of cases (in addition to the time budget).
    #[arg(long)]
    cases: Option<u64>,

    /// Rerun exactly one case with this per-case seed (as printed in a
    /// failure report), then exit. Accepts decimal or 0x-hex.
    #[arg(long, value_parser = parse_seed)]
    repro: Option<u64>,

    /// Per-case run timeout in seconds.
    #[arg(long, default_value_t = 10)]
    timeout: u64,

    /// Directory for case artifacts. Default: <workspace>/target/fuzz/.
    /// Passing cases are deleted; failing cases are kept here.
    #[arg(long)]
    work_dir: Option<PathBuf>,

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

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let base_seed = args.seed.unwrap_or_else(clock_seed);
    let work_dir = match &args.work_dir {
        Some(d) => d.clone(),
        None => chronos_tests::workspace_root()
            .context("locating workspace root for the default work dir")?
            .join("target")
            .join("fuzz"),
    };

    let config = FuzzConfig {
        base_seed,
        duration: Duration::from_secs(args.duration),
        max_cases: args.cases,
        work_dir,
        verbose: args.verbose,
    };
    let oracle = StandaloneRunOracle::new(Duration::from_secs(args.timeout));

    let summary = match args.repro {
        Some(case_seed) => {
            eprintln!("[chronos-fuzz] reproducing single case {case_seed:#018x}");
            run_repro(&config, &oracle, case_seed).context("repro run failed")?
        }
        None => {
            eprintln!(
                "[chronos-fuzz] base seed {base_seed} ({base_seed:#018x}), \
                 budget {}s, oracle standalone-run",
                args.duration
            );
            run_session(&config, &oracle).context("fuzz session failed")?
        }
    };

    print_report(&summary, &config);
    if summary.all_passed() {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

fn print_report(summary: &Summary, config: &FuzzConfig) {
    println!("---- chronos-fuzz report ----");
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
            "       repro    : cargo run -p chronos-fuzz -- --repro {}",
            f.case_seed
        );
    }
    if summary.failures.is_empty() {
        println!("result    : PASS");
    } else {
        println!("result    : FAIL ({} case(s))", summary.failures.len());
        println!("work dir  : {}", config.work_dir.display());
    }
}

/// Entropy-free fallback seed: nanoseconds since the epoch, mixed a bit.
fn clock_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x5EED);
    nanos ^ (std::process::id() as u64).rotate_left(32)
}

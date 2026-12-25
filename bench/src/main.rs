//! chronos-bench: measure recording, seek and reverse-continue on the
//! benchmark fixtures and write raw samples plus a summary.
//!
//! Typical invocations:
//!   chronos-bench --fixture short
//!   chronos-bench --fixture long --iterations 5 --seek-samples 64
//!   chronos-bench --fixture long --mode stress --concurrency 4
//!   chronos-bench --fixture long --dry-run
//!
//! Exit codes: 0 complete, 1 failed (including processes left behind),
//! 2 no engine on this architecture (nothing was measured).

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context};
use clap::{Parser, ValueEnum};

use chronos_bench::fixture::{spec_by_name, Fixture};
use chronos_bench::plan::{Budgets, Mode};
use chronos_bench::report::{
    standard_notes, summarize_samples, write_report, CleanupDoc, FixtureDoc, Report, Status,
};
use chronos_bench::runner::{run, BenchError, RunOutput};
use chronos_bench::{meta, RUSTC_VERSION};
use chronos_tests::engine::{attached_engine, RecordRequest};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModeArg {
    /// Nothing else is started; one recorder runs.
    Clean,
    /// Additional recorders run at the same time as load.
    Stress,
}

/// Benchmark harness for Chronos.
///
/// Writes samples.csv (one row per raw sample) and summary.json (command
/// line, budgets, run mode, host description, per-metric statistics)
/// into the output directory. The numbers describe one machine in one
/// configuration; they are not a performance claim.
#[derive(Parser, Debug)]
#[command(name = "chronos-bench", version, about, long_about)]
struct Args {
    /// Fixture to record: `short` (a few hundred steps) or `long` (a few
    /// hundred thousand).
    #[arg(long, default_value = "short")]
    fixture: String,

    /// Fixture binary. Default: examples/build/<fixture>.
    #[arg(long)]
    binary: Option<PathBuf>,

    /// `clean`: nothing else is running. `stress`: --concurrency
    /// recorders run at once. The mode is stored in the report.
    #[arg(long, value_enum, default_value_t = ModeArg::Clean)]
    mode: ModeArg,

    /// Recorders running at once (the measured one included). Must be 1
    /// in clean mode and at least 2 in stress mode. Stress default: 4.
    #[arg(long)]
    concurrency: Option<u32>,

    /// Repetitions of the whole measurement; each records afresh.
    #[arg(long, default_value_t = 5)]
    iterations: u32,

    /// Seek targets per iteration, chosen pseudo-randomly from --seed.
    #[arg(long, default_value_t = 64)]
    seek_samples: u32,

    /// Upper bound on reverse-continue samples per breakpoint kind and
    /// iteration.
    #[arg(long, default_value_t = 32)]
    reverse_samples: u32,

    /// Seed for the choice of seek targets.
    #[arg(long, default_value_t = 1)]
    seed: u64,

    /// Steps between checkpoints (default: the engine's own).
    #[arg(long)]
    checkpoint_interval: Option<u64>,

    /// Output directory. Default: target/bench/<fixture>-<mode>.
    #[arg(long)]
    out_dir: Option<PathBuf>,

    /// A sentence describing the machine, stored verbatim in the report
    /// (for example "QEMU TCG guest on an x86_64 host"). Use it for what
    /// the tool cannot detect from inside, such as the host under an
    /// emulator. Also read from CHRONOS_BENCH_ENVIRONMENT.
    #[arg(long)]
    environment: Option<String>,

    /// Write the plan and host description without measuring anything.
    #[arg(long)]
    dry_run: bool,

    /// Internal: record the fixture in a loop until killed (the load
    /// processes of stress mode).
    #[arg(long, hide = true)]
    load_worker: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let root = chronos_tests::workspace_root().context("locating workspace root")?;
    let spec = spec_by_name(&args.fixture)
        .ok_or_else(|| anyhow!("unknown fixture `{}` (use `short` or `long`)", args.fixture))?;
    let mut fixture = Fixture::resolve(&root, spec).map_err(|e| anyhow!(e))?;
    if let Some(binary) = &args.binary {
        fixture.binary = binary.clone();
    }

    if args.load_worker {
        return load_worker(&fixture);
    }

    let mode = match args.mode {
        ModeArg::Clean => Mode::Clean,
        ModeArg::Stress => Mode::Stress,
    };
    let budgets = Budgets {
        seed: args.seed,
        iterations: args.iterations,
        seek_samples: args.seek_samples,
        reverse_samples: args.reverse_samples,
        checkpoint_interval: args.checkpoint_interval,
        mode,
        concurrency: args
            .concurrency
            .unwrap_or(if mode == Mode::Stress { 4 } else { 1 }),
    };
    budgets.validate().map_err(|e| anyhow!(e))?;
    let out_dir = args.out_dir.clone().unwrap_or_else(|| {
        root.join("target/bench")
            .join(format!("{}-{}", spec.name, mode.name()))
    });

    let engine = attached_engine();
    let host = meta::collect(
        args.environment
            .clone()
            .or_else(|| std::env::var("CHRONOS_BENCH_ENVIRONMENT").ok()),
    );
    let started_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let (status, error, output) = if args.dry_run {
        (Status::DryRun, None, RunOutput::default())
    } else if !fixture.binary.is_file() {
        bail!(
            "fixture binary {} is missing; run `make -C examples` first",
            fixture.binary.display()
        );
    } else {
        let mut load = start_load(&args, &budgets)?;
        let result = run(engine.as_ref(), &fixture, &budgets);
        let load_died = stop_load(&mut load);
        match result {
            Ok(_) if load_died => (
                Status::Failed,
                Some("a stress load process exited before the measurement finished".to_string()),
                RunOutput::default(),
            ),
            Ok(output) if output.clean() => (Status::Complete, None, output),
            Ok(output) => (
                Status::Failed,
                Some("processes were left behind after a session was closed".to_string()),
                output,
            ),
            Err(BenchError::NotWired) => (
                Status::NotWired,
                Some(BenchError::NotWired.to_string()),
                RunOutput::default(),
            ),
            Err(other) => (
                Status::Failed,
                Some(other.to_string()),
                RunOutput::default(),
            ),
        }
    };

    let report = Report {
        schema: 1,
        tool: "chronos-bench",
        tool_version: env!("CARGO_PKG_VERSION"),
        status,
        error,
        engine: engine.name().to_string(),
        command_line: std::env::args().collect(),
        started_unix_s,
        notes: standard_notes(&budgets, &host),
        budgets,
        fixture: FixtureDoc::from(&fixture),
        host,
        samples_file: "samples.csv",
        sample_count: output.samples.len(),
        metrics: summarize_samples(&output.samples),
        cleanup: CleanupDoc::from_iterations(&output.cleanup),
    };
    write_report(&out_dir, &report, &output.samples)
        .with_context(|| format!("writing report to {}", out_dir.display()))?;

    println!("---- chronos-bench ----");
    println!("fixture   : {}", report.fixture.name);
    println!("engine    : {}", report.engine);
    println!(
        "mode      : {} ({} recorder(s) at once)",
        report.budgets.mode.name(),
        report.budgets.concurrency
    );
    println!("rustc     : {RUSTC_VERSION}");
    println!(
        "host      : {} {}, {} ({})",
        report.host.uname_machine,
        report.host.uname_release,
        report.host.cpu_model,
        report.host.virtualization.verdict
    );
    println!("measured  : {}", report.host.measured_on);
    if let Some(declared) = &report.host.declared_environment {
        println!("declared  : {declared}");
    }
    println!("samples   : {}", report.sample_count);
    for (name, m) in &report.metrics {
        println!(
            "  {name:<32} n={:<5} p50={:<12} p95={:<12} {}",
            m.distribution.count, m.distribution.p50, m.distribution.p95, m.unit
        );
    }
    println!("output    : {}", out_dir.display());
    let code = match report.status {
        Status::Complete => {
            println!("status    : complete (raw measurements; not a performance claim)");
            0
        }
        Status::DryRun => {
            println!("status    : dry run; nothing was measured");
            0
        }
        Status::NotWired => {
            println!(
                "status    : NOT MEASURED ({})",
                report.error.as_deref().unwrap_or("engine not wired")
            );
            2
        }
        Status::Failed => {
            println!(
                "status    : FAILED ({})",
                report.error.as_deref().unwrap_or("unknown error")
            );
            1
        }
    };
    std::process::exit(code);
}

/// Record the fixture over and over until killed.
fn load_worker(fixture: &Fixture) -> anyhow::Result<()> {
    let engine = attached_engine();
    let request = RecordRequest::new(&fixture.binary).until(fixture.end());
    loop {
        let session = engine.record(&request).map_err(|e| anyhow!("{e}"))?;
        session.close().map_err(|e| anyhow!("{e}"))?;
    }
}

/// Start the load processes of stress mode (none in clean mode).
fn start_load(args: &Args, budgets: &Budgets) -> anyhow::Result<Vec<Child>> {
    let mut children = Vec::new();
    if budgets.mode != Mode::Stress {
        return Ok(children);
    }
    let exe = std::env::current_exe().context("locating own executable")?;
    for _ in 1..budgets.concurrency {
        let mut cmd = Command::new(&exe);
        cmd.arg("--load-worker")
            .arg("--fixture")
            .arg(&args.fixture)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(binary) = &args.binary {
            cmd.arg("--binary").arg(binary);
        }
        children.push(cmd.spawn().context("starting a stress load process")?);
    }
    // Give the load a moment to get going, then make sure it did.
    std::thread::sleep(Duration::from_millis(500));
    for child in &mut children {
        if let Some(status) = child.try_wait().context("checking a load process")? {
            stop_load(&mut children);
            bail!("a stress load process exited right away ({status}); is an engine attached?");
        }
    }
    Ok(children)
}

/// Stop the load processes. Returns true when one had already exited.
fn stop_load(children: &mut Vec<Child>) -> bool {
    let mut died = false;
    for child in children.iter_mut() {
        if matches!(child.try_wait(), Ok(Some(_))) {
            died = true;
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    children.clear();
    died
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }

    #[test]
    fn defaults_describe_a_clean_run() {
        let args = Args::parse_from(["chronos-bench"]);
        assert_eq!(args.mode, ModeArg::Clean);
        assert_eq!(args.fixture, "short");
        assert_eq!((args.iterations, args.seek_samples, args.seed), (5, 64, 1));
        assert!(!args.dry_run && !args.load_worker);
    }
}

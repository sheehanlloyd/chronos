//! The `chronos` command-line binary: a gdb-like REPL and launcher for the
//! Chronos AArch64 reverse-execution debugger.
//!
//! This is the binary boundary, so `anyhow` is used for error context here while
//! the libraries below use typed errors. Subcommands grow with the milestones;
//! `run` and `registers` exercise the M1 process-control core.

mod format;
mod repl;
mod replay;
mod trace;
mod ui;

use anyhow::{Context, Result};
use chronos_ptrace::{Tracee, WaitOutcome};
use clap::{Parser, Subcommand};

/// AArch64 Linux reverse-execution debugger.
#[derive(Parser)]
#[command(name = "chronos", version, about, long_about = None)]
struct Cli {
    /// Enable debug-level structured tracing to stderr (same as CHRONOS_LOG=debug).
    #[arg(long, global = true)]
    trace: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Launch a target under ptrace and run it to completion, reporting its exit code.
    Run {
        /// Path to the target executable.
        target: String,
        /// Arguments passed to the target.
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Launch a target, stop at its entry point, and print the full register file.
    Registers {
        /// Path to the target executable.
        target: String,
    },
    /// Launch a target under an interactive debugging REPL.
    Debug {
        /// Path to the target executable.
        target: String,
        /// Arguments passed to the target.
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Record a target and enter a reverse-execution REPL (record/replay).
    Replay {
        /// Path to the target executable.
        target: String,
        /// Stop recording at this source location (`file.c:line`); defaults to the
        /// last line of `main`.
        #[arg(long)]
        stop: Option<String>,
    },
    /// Serve the web UI with a live recorded timeline (loopback only).
    Ui {
        /// Path to the target executable.
        target: String,
        /// Port to bind (default: an ephemeral port printed to stdout).
        #[arg(long)]
        port: Option<u16>,
        /// Stop recording at this source location (`file.c:line`); defaults to the
        /// last line of `main`.
        #[arg(long)]
        stop: Option<String>,
        /// Extra directory the UI may show source files from (repeatable). By
        /// default only sources under the target's directory or the current
        /// directory are shown.
        #[arg(long = "source-root", value_name = "DIR")]
        source_roots: Vec<std::path::PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    trace::init(cli.trace);

    match cli.command {
        Command::Run { target, args } => run(&target, &args),
        Command::Registers { target } => registers(&target),
        Command::Debug { target, args } => repl::run(&target, &args),
        Command::Replay { target, stop } => {
            let (file, line) = resolve_stop(&target, stop.as_deref())?;
            replay::run(&target, &file, line)
        }
        Command::Ui {
            target,
            port,
            stop,
            source_roots,
        } => {
            let (file, line) = resolve_stop(&target, stop.as_deref())?;
            ui::run(&target, port, &file, line, &source_roots)
        }
    }
}

/// Resolve a `--stop file:line` argument, or auto-detect the last line of `main`.
fn resolve_stop(target: &str, stop: Option<&str>) -> Result<(String, u64)> {
    match stop {
        Some(s) => {
            let (file, line) = s.rsplit_once(':').context("--stop must be file.c:line")?;
            Ok((
                file.to_string(),
                line.parse().context("parsing --stop line")?,
            ))
        }
        None => ui::default_stop(target),
    }
}

/// Launch `target` and let it run to exit, forwarding its stdout/stderr and
/// resuming through any intermediate signal-delivery stops.
fn run(target: &str, args: &[String]) -> Result<()> {
    let mut tracee = Tracee::launch(target, args).with_context(|| format!("launching {target}"))?;
    tracee.cont(0).context("initial continue")?;
    loop {
        match tracee.wait(0).context("waiting for target")? {
            Some(res) => match res.outcome {
                WaitOutcome::Exited { code } => {
                    println!("[chronos] target exited with code {code}");
                    return Ok(());
                }
                WaitOutcome::Signaled { signal } => {
                    println!("[chronos] target terminated by signal {signal}");
                    return Ok(());
                }
                WaitOutcome::SyscallStop => tracee.syscall_step(0).context("syscall resume")?,
                WaitOutcome::PtraceEvent { .. } => tracee.cont(0).context("event resume")?,
                WaitOutcome::Stopped { signal } => {
                    // Forward a genuine signal (not the initial SIGTRAP) to the target.
                    let deliver = if signal == libc::SIGTRAP { 0 } else { signal };
                    tracee.cont(deliver).context("signal resume")?;
                }
            },
            None => return Ok(()),
        }
    }
}

/// Launch `target`, stop at entry, and print all 31 GPRs plus SP, PC, and PSTATE
/// with its condition flags decoded.
fn registers(target: &str) -> Result<()> {
    let tracee = Tracee::launch(target, &[]).with_context(|| format!("launching {target}"))?;
    let regs = tracee.get_regs().context("reading registers")?;
    println!("{}", format::format_registers(&regs));
    Ok(())
}

//! The `chronos` command-line binary: a gdb-like REPL and launcher for the
//! Chronos AArch64 reverse-execution debugger.

mod format;
mod repl;
mod trace;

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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    trace::init(cli.trace);

    match cli.command {
        Command::Run { target, args } => run(&target, &args),
        Command::Registers { target } => registers(&target),
        Command::Debug { target, args } => repl::run(&target, &args),
    }
}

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
                    let deliver = if signal == libc::SIGTRAP { 0 } else { signal };
                    tracee.cont(deliver).context("signal resume")?;
                }
            },
            None => return Ok(()),
        }
    }
}

fn registers(target: &str) -> Result<()> {
    let tracee = Tracee::launch(target, &[]).with_context(|| format!("launching {target}"))?;
    let regs = tracee.get_regs().context("reading registers")?;
    println!("{}", format::format_registers(&regs));
    Ok(())
}

//! The reverse-execution REPL: record a target, then move forward and backward
//! through its recorded history.
//!
//! Everything it prints about the session — where it is, why it stopped,
//! breakpoints, variables — comes from [`Session`], the same code the web UI
//! backend uses, so the two always agree.
//!
//! Commands are read with line editing when stdin is a terminal and as plain
//! lines otherwise, so the REPL can be driven by a pipe or a script:
//!
//! ```text
//! printf 'seek 120\nwhere\nprint counter\nquit\n' | chronos replay ./target
//! ```

use std::io::{BufRead, IsTerminal};

use crate::diag;
use crate::format::format_registers;
use crate::session::{Op, Session, StopAt};
use anyhow::{anyhow, Context, Result};
use chronos_record::RecordOptions;
use chronos_server::{BreakTarget, Command, Verb};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

/// Record `program` up to `stop`, then run the reverse REPL until `quit` or
/// the end of input.
pub fn run(program: &str, stop: StopAt, source_roots: &[std::path::PathBuf]) -> Result<()> {
    println!("chronos: recording {program} up to {stop} ...");
    let sources = crate::session::session_sources(program, source_roots);
    let mut session = Session::record(program, &stop, sources, RecordOptions::default())
        .map_err(|e| anyhow!("{}", diag::with_hint(&e)))
        .with_context(|| format!("recording {program}"))?;
    println!(
        "recorded {} instructions, {} checkpoints. Now at the end of the recording.",
        session.recorder().total_steps(),
        session.recorder().checkpoint_count()
    );
    print_where(&session);
    println!("Type 'help' for commands.");

    if std::io::stdin().is_terminal() {
        let mut editor = DefaultEditor::new().context("initialising line editor")?;
        loop {
            match editor.readline("(chronos-rr) ") {
                Ok(line) => {
                    let _ = editor.add_history_entry(line.trim());
                    if !handle_line(&mut session, &line) {
                        break;
                    }
                }
                Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => break,
                Err(e) => return Err(e).context("readline"),
            }
        }
    } else {
        // Not a terminal: no prompt, no editing; stop at end of input.
        for line in std::io::stdin().lock().lines() {
            let line = line.context("reading commands from stdin")?;
            if !handle_line(&mut session, &line) {
                break;
            }
        }
    }
    // Dropping the session kills and reaps every process it holds.
    Ok(())
}

/// Run one input line. Returns `false` when the REPL should end.
fn handle_line(session: &mut Session, line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return true;
    }
    if line == "quit" || line == "q" {
        return false;
    }
    if let Err(e) = dispatch(session, line) {
        println!("error: {e:#}");
    }
    true
}

fn dispatch(session: &mut Session, line: &str) -> Result<()> {
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    match cmd {
        "help" | "h" => print_help(),
        "reverse-stepi" | "rsi" => go(session, Op::ReverseStepi)?,
        "reverse-step" | "rs" => go(session, Op::ReverseStep)?,
        "reverse-next" | "rn" => go(session, Op::ReverseNext)?,
        "reverse-continue" | "rc" => go(session, Op::ReverseContinue)?,
        "stepi" | "si" => go(session, Op::Stepi)?,
        "step" | "s" => go(session, Op::Step)?,
        "next" | "n" => go(session, Op::Next)?,
        "continue" | "c" => go(session, Op::Continue)?,
        "seek" => {
            let step: u64 = rest
                .first()
                .ok_or_else(|| anyhow!("usage: seek <step>"))?
                .parse()
                .context("seek needs a step number")?;
            go(session, Op::Seek(step))?;
        }
        "break" | "b" => {
            let target = parse_break(&rest.join(" "))?;
            let id = session.add_breakpoint(&target)?;
            match session.breakpoint(id) {
                Some(view) => println!("breakpoint {view}"),
                None => println!("breakpoint {id}"),
            }
        }
        "delete" | "d" => {
            let id: u32 = rest
                .first()
                .ok_or_else(|| anyhow!("usage: delete <breakpoint id>"))?
                .parse()
                .context("delete needs a breakpoint id")?;
            session.remove_breakpoint(id)?;
            println!("deleted breakpoint {id}");
        }
        "breakpoints" => print_breakpoints(session),
        "info" | "i" => match rest.first().copied() {
            Some("breakpoints" | "break" | "b") => print_breakpoints(session),
            Some("locals") => print_variables(session, false)?,
            Some("args") => print_variables(session, true)?,
            Some("registers" | "regs") => println!("{}", format_registers(&session.registers()?)),
            _ => println!("usage: info breakpoints | locals | args | registers"),
        },
        "print" | "p" => {
            let expr = rest.join(" ");
            if expr.is_empty() {
                return Err(anyhow!("usage: print <expr>"));
            }
            println!("{}", session.print(&expr)?);
        }
        "locals" => print_variables(session, false)?,
        "frame" | "f" => {
            let index: usize = rest
                .first()
                .ok_or_else(|| anyhow!("usage: frame <n>"))?
                .parse()
                .context("frame needs a frame number")?;
            session.select_frame(index)?;
            println!("frame {index} selected");
        }
        "backtrace" | "bt" => {
            for f in session.frames()? {
                let func = f.function.as_deref().unwrap_or("??");
                let loc = match &f.source {
                    Some(s) => format!(" at {}:{}", s.file, s.line),
                    None => String::new(),
                };
                println!("  #{} {} {func}{loc}", f.index, f.pc);
            }
        }
        "registers" | "regs" => println!("{}", format_registers(&session.registers()?)),
        "where" | "w" => print_where(session),
        // A strict check of a sample of the recording: every 7th point, plus
        // the first and last point and each checkpoint step with its two
        // neighbours. Each point is rebuilt once; nothing is retried.
        "fidelity" => match session.recorder_mut().verify_fidelity(7)? {
            None => println!("replay fidelity verified: every sampled point matches"),
            Some(step) => println!("DIVERGENCE at execution point {step}"),
        },
        other => println!("unknown command: {other} (try 'help')"),
    }
    Ok(())
}

/// Move, then say why the session stopped (when that is worth saying) and
/// where it is. An engine error is returned as it is, so `seek 99999999`
/// prints the engine's "outside the recording" message.
fn go(session: &mut Session, op: Op) -> Result<()> {
    let stop = session.run(op)?;
    if let Some(why) = stop.describe() {
        println!("{why}");
    }
    print_where(session);
    Ok(())
}

/// `file:line` or a function name, split by the same rule the web API uses.
fn parse_break(text: &str) -> Result<BreakTarget> {
    match Command::parse(Verb::Break, Some(text)) {
        Ok(Command::Break(target)) => Ok(target),
        Ok(_) => Err(anyhow!("usage: break file.c:line | break <function>")),
        Err(e) => Err(anyhow!("{e} (usage: break file.c:line | break <function>)")),
    }
}

fn print_where(session: &Session) {
    match session.place() {
        Ok(place) => println!("{place}"),
        Err(e) => println!("error: cannot read the current position: {e}"),
    }
}

fn print_breakpoints(session: &Session) {
    let all = session.breakpoints();
    if all.is_empty() {
        println!("no breakpoints");
    }
    for b in all {
        println!("{b}");
    }
}

fn print_variables(session: &Session, params: bool) -> Result<()> {
    let (args, locals) = session.variables()?;
    let vars = if params { args } else { locals };
    if vars.is_empty() {
        println!("(none)");
    }
    for v in vars {
        println!("{}: {} = {}", v.name, v.ty, v.value);
    }
    Ok(())
}

fn print_help() {
    println!(
        "reverse-execution commands:\n\
         \x20 reverse-stepi|rsi     one instruction backward\n\
         \x20 reverse-step|rs       one source line backward, into calls\n\
         \x20 reverse-next|rn       one source line backward, over calls\n\
         \x20 reverse-continue|rc   backward to the previous breakpoint hit, else to the start of history\n\
         \x20 stepi|si              one instruction forward\n\
         \x20 step|s                one source line forward, into calls\n\
         \x20 next|n                one source line forward, over calls\n\
         \x20 continue|c            forward to the next breakpoint hit, else to the end of the recording\n\
         \x20 seek <step>           jump to an execution point\n\
         \x20 break|b file.c:line   breakpoint on a source line\n\
         \x20 break|b <function>    breakpoint on a function's first instruction\n\
         \x20 delete|d <id>         remove a breakpoint\n\
         \x20 info breakpoints      list breakpoints (also: breakpoints)\n\
         \x20 print|p <expr>        evaluate an expression in the selected frame\n\
         \x20 info locals|args      variables of the selected frame (also: locals)\n\
         \x20 frame|f <n>           select a stack frame\n\
         \x20 backtrace|bt          the call stack\n\
         \x20 registers|regs        the register file\n\
         \x20 where|w               the current execution point\n\
         \x20 fidelity              check replay against the recording\n\
         \x20 quit|q                exit"
    );
}

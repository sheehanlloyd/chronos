//! The reverse-execution REPL: record a target, then step forward and backward
//! through its recorded history.

use crate::format::format_registers;
use anyhow::{anyhow, Context, Result};
use chronos_record::Recorder;
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

/// Record `program` up to `stop_file:stop_line`, then run the reverse REPL.
pub fn run(program: &str, stop_file: &str, stop_line: u64) -> Result<()> {
    println!("chronos: recording {program} up to {stop_file}:{stop_line} ...");
    let mut rec = Recorder::record_until(program, &[], stop_file, stop_line)
        .with_context(|| format!("recording {program}"))?;
    println!(
        "recorded {} instructions, {} checkpoints. Now at the end of history.",
        rec.total_steps(),
        rec.checkpoint_count()
    );
    print_where(&rec);
    println!("Type 'help' for commands.");

    let mut editor = DefaultEditor::new().context("initialising line editor")?;
    loop {
        match editor.readline("(chronos-rr) ") {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let _ = editor.add_history_entry(line);
                if line == "quit" || line == "q" {
                    break;
                }
                if let Err(e) = dispatch(&mut rec, line) {
                    println!("error: {e:#}");
                }
            }
            Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e).context("readline"),
        }
    }
    Ok(())
}

fn dispatch(rec: &mut Recorder, line: &str) -> Result<()> {
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    match cmd {
        "help" | "h" => print_help(),
        "reverse-stepi" | "rsi" => {
            rec.reverse_stepi()?;
            print_where(rec);
        }
        "reverse-step" | "rs" => {
            rec.reverse_step()?;
            print_where(rec);
        }
        "reverse-continue" | "rc" => {
            if rec.reverse_continue()? {
                print_where(rec);
            } else {
                println!("no earlier breakpoint; at the start of history");
            }
        }
        "stepi" | "si" => {
            let s = rec.current_step();
            rec.seek((s + 1).min(rec.total_steps()))?;
            print_where(rec);
        }
        "step" | "s" | "next" | "n" => {
            rec.forward_step()?;
            print_where(rec);
        }
        "continue" | "c" => {
            rec.forward_continue()?;
            print_where(rec);
        }
        "seek" => {
            let step: u64 = rest
                .first()
                .ok_or_else(|| anyhow!("usage: seek <step>"))?
                .parse()
                .context("parsing step")?;
            rec.seek(step)?;
            print_where(rec);
        }
        "break" | "b" => {
            let (file, l) = rest
                .first()
                .and_then(|s| s.rsplit_once(':'))
                .and_then(|(f, l)| l.parse::<u64>().ok().map(|n| (f.to_string(), n)))
                .ok_or_else(|| anyhow!("usage: break file.c:line"))?;
            let addr = rec.add_reverse_breakpoint(&file, l)?;
            println!("reverse breakpoint at {addr} ({file}:{l})");
        }
        "print" | "p" => {
            let expr = rest.join(" ");
            if expr.is_empty() {
                return Err(anyhow!("usage: print <expr>"));
            }
            println!("{}", rec.print(&expr)?);
        }
        "backtrace" | "bt" => {
            for f in rec.inferior().backtrace()? {
                let func = f.function.as_deref().unwrap_or("??");
                let loc = match (&f.file, f.line) {
                    (Some(file), Some(line)) => format!(" at {file}:{line}"),
                    _ => String::new(),
                };
                println!("  #{} {} {func}{loc}", f.index, f.pc);
            }
        }
        "registers" | "regs" => println!("{}", format_registers(&rec.inferior().registers()?)),
        "where" | "w" => print_where(rec),
        "fidelity" => match rec.verify_fidelity(7)? {
            None => println!("replay fidelity verified: every sampled point matches"),
            Some(step) => println!("DIVERGENCE at execution point {step}"),
        },
        other => println!("unknown command: {other} (try 'help')"),
    }
    Ok(())
}

fn print_where(rec: &Recorder) {
    let step = rec.current_step();
    let total = rec.total_steps();
    let loc = rec.inferior().pc().ok().and_then(|pc| {
        rec.inferior()
            .source_at(pc)
            .map(|r| (pc, r.file.clone(), r.line))
    });
    match loc {
        Some((pc, file, line)) => {
            let base = file.rsplit('/').next().unwrap_or(&file);
            println!("[{step}/{total}] {pc} at {base}:{line}");
        }
        None => println!("[{step}/{total}]"),
    }
}

fn print_help() {
    println!(
        "reverse-execution commands:\n\
         \x20 reverse-stepi|rsi     step one instruction backward\n\
         \x20 reverse-step|rs       step one source line backward\n\
         \x20 reverse-continue|rc   run backward to the previous breakpoint\n\
         \x20 stepi|si              step one instruction forward\n\
         \x20 step|s / next|n       step one source line forward\n\
         \x20 continue|c            run forward to the next breakpoint\n\
         \x20 seek <step>           jump to an execution point\n\
         \x20 break|b file.c:line   set a reverse-execution breakpoint\n\
         \x20 print|p <expr>        evaluate an expression at the current point\n\
         \x20 backtrace|bt          print the call stack\n\
         \x20 registers|regs        print registers\n\
         \x20 where|w               show the current execution point\n\
         \x20 fidelity              verify replay fidelity across the recording\n\
         \x20 quit|q                exit"
    );
}

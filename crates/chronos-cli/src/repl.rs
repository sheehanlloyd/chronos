//! The interactive REPL of the forward debugger: process control (breakpoints,
//! stepping, registers, memory examine) plus source-level and variable
//! commands.

use crate::format::{format_examine, format_registers};
use anyhow::{anyhow, Context, Result};
use chronos_arch::{ModuleAddr, VirtAddr};
use chronos_core::{Inferior, StopReason};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;

/// Run the REPL against a freshly launched target.
pub fn run(target: &str, args: &[String]) -> Result<()> {
    let mut inf = Inferior::launch(target, args).with_context(|| format!("launching {target}"))?;
    println!(
        "chronos: launched {target} (pid {}), stopped at entry.",
        inf.pid()
    );
    println!("Type 'help' for commands.");

    let mut editor = DefaultEditor::new().context("initialising line editor")?;
    loop {
        match editor.readline("(chronos) ") {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let _ = editor.add_history_entry(line);
                match dispatch(&mut inf, line) {
                    Ok(Flow::Continue) => {}
                    Ok(Flow::Quit) => break,
                    Err(e) => println!("error: {e:#}"),
                }
            }
            Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => {
                println!("quit");
                break;
            }
            Err(e) => return Err(e).context("readline"),
        }
    }
    Ok(())
}

enum Flow {
    Continue,
    Quit,
}

fn dispatch(inf: &mut Inferior, line: &str) -> Result<Flow> {
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();

    match cmd {
        "quit" | "q" | "exit" => return Ok(Flow::Quit),
        "help" | "h" => print_help(),
        "break" | "b" => cmd_break(inf, &rest)?,
        "continue" | "c" => cmd_continue(inf)?,
        "stepi" | "si" => cmd_stepi(inf)?,
        "step" | "s" => cmd_step(inf, false)?,
        "next" | "n" => cmd_step(inf, true)?,
        "list" | "l" => cmd_list(inf, &rest)?,
        "backtrace" | "bt" | "where" => cmd_backtrace(inf)?,
        "frame" | "f" => cmd_frame(inf, &rest)?,
        "print" | "p" => cmd_print(inf, &rest)?,
        "registers" | "regs" => cmd_registers(inf)?,
        "info" | "i" => cmd_info(inf, &rest)?,
        "delete" | "d" => cmd_delete(inf, &rest)?,
        other if other.starts_with("x/") || other == "x" => cmd_examine(inf, other, &rest)?,
        other => println!("unknown command: {other} (try 'help')"),
    }
    Ok(Flow::Continue)
}

fn print_help() {
    println!(
        "commands:\n\
         \x20 break|b <loc>           set a breakpoint: file.c:42, function, 0x… or decimal\n\
         \x20 continue|c              run until the next stop\n\
         \x20 stepi|si                execute one instruction\n\
         \x20 step|s                  step one source line (into calls)\n\
         \x20 next|n                  step one source line (over calls)\n\
         \x20 list|l [file:line]      show source around the current or given line\n\
         \x20 backtrace|bt            print the call stack\n\
         \x20 frame|f <n>             select a stack frame for variable inspection\n\
         \x20 print|p <expr>          evaluate and print an expression\n\
         \x20 registers|regs          print all registers\n\
         \x20 info registers|i r      print all registers\n\
         \x20 info locals|i l          print locals in the selected frame\n\
         \x20 info args|i a            print arguments in the selected frame\n\
         \x20 info breakpoints|i b     list breakpoints\n\
         \x20 x/<n> <addr>            examine n 64-bit words at addr\n\
         \x20 delete|d <id>           remove a breakpoint\n\
         \x20 quit|q                  detach and exit"
    );
}

/// Parse an address operand: `0x…`/decimal literal, or a symbol name resolved via
/// the ELF symbol table and translated to a live address.
fn parse_addr(inf: &Inferior, operand: &str) -> Result<VirtAddr> {
    let operand = operand.trim_start_matches('*');
    if let Some(hex) = operand.strip_prefix("0x") {
        let raw = u64::from_str_radix(hex, 16).context("parsing hex address")?;
        return Ok(VirtAddr(raw));
    }
    if let Ok(dec) = operand.parse::<u64>() {
        return Ok(VirtAddr(dec));
    }
    // Treat as a symbol.
    match inf.elf().symbol(operand)? {
        Some(m) => Ok(inf.translator().to_virt(m)),
        None => Err(anyhow!(
            "no symbol named '{operand}' and not a numeric address"
        )),
    }
}

fn cmd_break(inf: &mut Inferior, rest: &[&str]) -> Result<()> {
    let operand = rest
        .first()
        .ok_or_else(|| anyhow!("usage: break <file.c:line|function|addr>"))?;

    // file.c:line — a source location.
    if let Some((file, line_str)) = operand.rsplit_once(':') {
        if let Ok(line) = line_str.parse::<u64>() {
            let (id, virt) = inf.set_breakpoint_source(file, line)?;
            println!("breakpoint {id} at {virt} ({file}:{line})");
            return Ok(());
        }
    }
    // A function name known to DWARF — place it after the prologue.
    if !operand.starts_with("0x")
        && operand.parse::<u64>().is_err()
        && inf.dwarf_info().subprogram_by_name(operand).is_some()
    {
        let (id, virt) = inf.set_breakpoint_function(operand)?;
        println!("breakpoint {id} at {virt} (in {operand})");
        return Ok(());
    }
    // Otherwise an address or ELF symbol.
    let virt = parse_addr(inf, operand)?;
    let module: ModuleAddr = inf.translator().to_module(virt);
    let id = inf.set_breakpoint_module(module, None)?;
    println!("breakpoint {id} at {virt}");
    Ok(())
}

fn cmd_step(inf: &mut Inferior, over: bool) -> Result<()> {
    if !inf.is_alive() {
        println!("target has exited");
        return Ok(());
    }
    let reason = if over {
        inf.next_line()?
    } else {
        inf.step_line()?
    };
    report_stop(inf, reason);
    Ok(())
}

fn cmd_list(inf: &Inferior, rest: &[&str]) -> Result<()> {
    // Determine the file and centre line: an explicit `file:line`, else the
    // current PC's source position.
    let (file, center) = if let Some(arg) = rest.first() {
        match arg
            .rsplit_once(':')
            .and_then(|(f, l)| l.parse::<u64>().ok().map(|n| (f, n)))
        {
            Some((f, n)) => (f.to_string(), n),
            None => return Err(anyhow!("usage: list [file.c:line]")),
        }
    } else {
        let pc = inf.pc()?;
        match inf.source_at(pc) {
            Some(row) => (row.file.clone(), row.line),
            None => return Err(anyhow!("no source line for the current PC")),
        }
    };
    print_source(&file, center);
    Ok(())
}

/// Print a window of source lines around `center`, trying the recorded path and
/// then the file basename relative to the examples directory.
fn print_source(file: &str, center: u64) {
    let text = std::fs::read_to_string(file).ok().or_else(|| {
        let base = file.rsplit('/').next().unwrap_or(file);
        std::fs::read_to_string(base).ok()
    });
    let Some(text) = text else {
        println!("(source unavailable: {file})");
        return;
    };
    let lines: Vec<&str> = text.lines().collect();
    for n in source_window(center, lines.len() as u64) {
        let marker = if n == center { "=>" } else { "  " };
        if let Some(l) = lines.get((n - 1) as usize) {
            println!("{marker} {n:>4}  {l}");
        }
    }
}

/// The line numbers `list` shows around `center` in a file of `line_count`
/// lines: three either side, clipped to the file. Empty when `center` is past
/// the end; `center` is whatever number the user typed.
fn source_window(center: u64, line_count: u64) -> std::ops::RangeInclusive<u64> {
    let start = center.saturating_sub(3).max(1);
    let end = center.saturating_add(3).min(line_count);
    start..=end
}

/// The most 64-bit words one `x/<n>` reads.
const MAX_EXAMINE_WORDS: usize = 4096;

/// The byte length of an `x/<n>` read, refusing a count the command will not
/// read in one go.
fn examine_len(words: usize) -> Result<usize> {
    if words > MAX_EXAMINE_WORDS {
        return Err(anyhow!(
            "x/<n> reads at most {MAX_EXAMINE_WORDS} words at a time"
        ));
    }
    Ok(words * 8)
}

fn cmd_continue(inf: &mut Inferior) -> Result<()> {
    if !inf.is_alive() {
        println!("target has exited");
        return Ok(());
    }
    let reason = inf.resume()?;
    report_stop(inf, reason);
    Ok(())
}

fn cmd_stepi(inf: &mut Inferior) -> Result<()> {
    if !inf.is_alive() {
        println!("target has exited");
        return Ok(());
    }
    let reason = inf.step_instruction()?;
    report_stop(inf, reason);
    Ok(())
}

fn cmd_registers(inf: &Inferior) -> Result<()> {
    let regs = inf.registers()?;
    println!("{}", format_registers(&regs));
    Ok(())
}

fn cmd_backtrace(inf: &Inferior) -> Result<()> {
    let frames = inf.backtrace()?;
    for f in &frames {
        let func = f.function.as_deref().unwrap_or("??");
        let loc = match (&f.file, f.line) {
            (Some(file), Some(line)) => format!(" at {file}:{line}"),
            _ => String::new(),
        };
        let sel = if f.index == inf.selected_frame() {
            "*"
        } else {
            " "
        };
        let pac = if f.pac_stripped {
            " [PAC stripped]"
        } else {
            ""
        };
        println!("{sel} #{} {} {func}{loc}{pac}", f.index, f.pc);
    }
    Ok(())
}

fn cmd_frame(inf: &mut Inferior, rest: &[&str]) -> Result<()> {
    if let Some(arg) = rest.first() {
        let n: usize = arg.parse().context("parsing frame index")?;
        inf.select_frame(n)?;
    }
    let frames = inf.backtrace()?;
    let n = inf.selected_frame();
    if let Some(f) = frames.get(n) {
        let func = f.function.as_deref().unwrap_or("??");
        let loc = match (&f.file, f.line) {
            (Some(file), Some(line)) => format!(" at {file}:{line}"),
            _ => String::new(),
        };
        println!("#{n} {} {func}{loc}", f.pc);
    }
    Ok(())
}

fn cmd_print(inf: &Inferior, rest: &[&str]) -> Result<()> {
    if rest.is_empty() {
        return Err(anyhow!("usage: print <expr>"));
    }
    let text = rest.join(" ");
    println!("{}", inf.print_expression(&text)?);
    Ok(())
}

fn cmd_info(inf: &Inferior, rest: &[&str]) -> Result<()> {
    match rest.first().copied() {
        Some("registers") | Some("reg") | Some("r") => cmd_registers(inf)?,
        Some("locals") | Some("l") => cmd_frame_vars(inf, false)?,
        Some("args") | Some("a") => cmd_frame_vars(inf, true)?,
        Some("breakpoints") | Some("break") | Some("b") => {
            let mut any = false;
            for bp in inf.breakpoints() {
                any = true;
                let loc = bp
                    .location
                    .as_ref()
                    .map(|l| format!(" {}:{}", l.file, l.line))
                    .unwrap_or_default();
                println!(
                    "  {} at {}{}  hits={}{}",
                    bp.id,
                    bp.virt,
                    loc,
                    bp.hits,
                    if bp.enabled { "" } else { " (disabled)" }
                );
            }
            if !any {
                println!("  no breakpoints");
            }
        }
        _ => println!("usage: info registers | locals | args | breakpoints"),
    }
    Ok(())
}

fn cmd_frame_vars(inf: &Inferior, params: bool) -> Result<()> {
    let vars = inf.frame_variables(params)?;
    if vars.is_empty() {
        println!("  (none)");
    }
    for (name, ty, value) in vars {
        println!("  {name}: {ty} = {value}");
    }
    Ok(())
}

fn cmd_delete(inf: &mut Inferior, rest: &[&str]) -> Result<()> {
    let id: u32 = rest
        .first()
        .ok_or_else(|| anyhow!("usage: delete <id>"))?
        .parse()
        .context("parsing breakpoint id")?;
    inf.remove_breakpoint(chronos_core::BreakpointId(id))?;
    println!("deleted breakpoint {id}");
    Ok(())
}

fn cmd_examine(inf: &Inferior, cmd: &str, rest: &[&str]) -> Result<()> {
    // Accept `x/<n> <addr>` or `x <addr>` (n defaults to 1).
    let n: usize = cmd
        .strip_prefix("x/")
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().context("parsing count in x/<n>"))
        .transpose()?
        .unwrap_or(1);
    let operand = rest.first().ok_or_else(|| anyhow!("usage: x/<n> <addr>"))?;
    let addr = parse_addr(inf, operand)?;
    let bytes = inf.read_mem(addr, examine_len(n)?)?;
    println!("{}", format_examine(addr.raw(), &bytes));
    Ok(())
}

/// Print a human description of where and why the target stopped.
fn report_stop(inf: &Inferior, reason: StopReason) {
    match reason {
        StopReason::Exited { code } => println!("[target exited with code {code}]"),
        StopReason::Terminated { signal } => println!("[target terminated by signal {signal}]"),
        StopReason::Breakpoint { addr } => {
            println!(
                "[breakpoint hit at {addr}]{}{}",
                where_suffix(inf, addr),
                source_suffix(inf, addr)
            );
        }
        StopReason::SingleStep => {
            if let Ok(pc) = inf.pc() {
                println!(
                    "[stopped at {pc}]{}{}",
                    where_suffix(inf, pc),
                    source_suffix(inf, pc)
                );
            }
        }
        StopReason::Signal { signal } => println!("[stopped by signal {signal}]"),
        StopReason::HwBreakpoint => println!("[hardware breakpoint]"),
        StopReason::SyscallStop => println!("[syscall stop]"),
        StopReason::PtraceEvent { event } => println!("[ptrace event {event:?}]"),
        StopReason::UnknownTrap { si_code } => println!("[trap si_code={si_code}]"),
    }
}

/// Best-effort " in <function>" suffix using the ELF symbol table.
fn where_suffix(inf: &Inferior, addr: VirtAddr) -> String {
    let module = inf.translator().to_module(addr);
    match inf.elf().symbol_containing(module) {
        Ok(Some(name)) => format!(" in {name}"),
        _ => String::new(),
    }
}

/// Best-effort " at file.c:line" suffix using the DWARF line table.
fn source_suffix(inf: &Inferior, addr: VirtAddr) -> String {
    match inf.source_at(addr) {
        Some(row) => format!(
            " at {}:{}",
            row.file.rsplit('/').next().unwrap_or(&row.file),
            row.line
        ),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_window_is_clipped_and_never_overflows() {
        assert_eq!(source_window(10, 100), 7..=13);
        assert_eq!(source_window(1, 100), 1..=4);
        assert_eq!(source_window(0, 100), 1..=3);
        assert_eq!(source_window(99, 100), 96..=100);
        // Past the end of the file, up to the largest number that parses.
        assert!(source_window(500, 100).is_empty());
        assert!(source_window(u64::MAX, 100).is_empty());
        assert!(source_window(u64::MAX - 1, u64::MAX).contains(&u64::MAX));
    }

    #[test]
    fn examine_count_is_bounded() {
        assert_eq!(examine_len(0).unwrap(), 0);
        assert_eq!(examine_len(1).unwrap(), 8);
        assert_eq!(
            examine_len(MAX_EXAMINE_WORDS).unwrap(),
            8 * MAX_EXAMINE_WORDS
        );
        assert!(examine_len(MAX_EXAMINE_WORDS + 1).is_err());
        assert!(examine_len(usize::MAX).is_err());
    }
}

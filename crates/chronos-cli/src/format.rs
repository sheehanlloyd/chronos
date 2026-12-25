//! Shared value formatting for the REPL and the one-shot commands.

use chronos_arch::UserRegs;

/// Format the full register file as gdb-like lines: x0..x30 two per row, then SP,
/// PC, and PSTATE with condition flags decoded.
pub fn format_registers(regs: &UserRegs) -> String {
    let mut out = String::new();
    for i in 0..16 {
        let lo = i * 2;
        if lo >= 31 {
            break;
        }
        let a = format!("x{lo:<2} = {:#018x}", regs.regs[lo]);
        if lo + 1 < 31 {
            out.push_str(&format!(
                "{a}    x{:<2} = {:#018x}\n",
                lo + 1,
                regs.regs[lo + 1]
            ));
        } else {
            out.push_str(&format!("{a}\n"));
        }
    }
    out.push_str(&format!("sp   = {:#018x}\n", regs.sp));
    out.push_str(&format!("pc   = {:#018x}\n", regs.pc));
    let f = regs.flags();
    out.push_str(&format!(
        "pstate = {:#018x}  {}  [D={} A={} I={} F={}]",
        regs.pstate,
        f.nzcv_string(),
        f.d() as u8,
        f.a() as u8,
        f.i() as u8,
        f.f() as u8
    ));
    out
}

/// Format `n` 64-bit words read as raw bytes starting at `addr`, gdb `x/`-style.
pub fn format_examine(addr: u64, bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut a = addr;
    for chunk in bytes.chunks(8) {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        out.push_str(&format!("{a:#018x}: {:#018x}\n", u64::from_le_bytes(word)));
        a = a.wrapping_add(8);
    }
    out.trim_end().to_string()
}

//! Stack unwinding: turning CFI rules plus live register/memory state into a call
//! stack of [`Frame`]s.
//!
//! For each frame the canonical frame address (CFA) is computed from the frame's
//! registers, saved registers are read from `[CFA + offset]`, and the return
//! address recovers the caller's PC. The CFA doubles as the frame base
//! (`DW_OP_call_frame_cfa`), so a `Frame` carries everything needed to read that
//! frame's locals. Return addresses are masked defensively for pointer
//! authentication even though the examples are built with `-mbranch-protection=none`.

use crate::error::{CoreError, Result};
use chronos_arch::{UserRegs, VirtAddr};
use chronos_dwarf::{CfaRule, RegRule};

/// The number of low bits of a virtual address that are real on a 48-bit VA
/// configuration. Anything above is a pointer-authentication code (PAC) and is
/// stripped from return addresses.
const VA_MASK: u64 = (1u64 << 48) - 1;

/// One stack frame.
#[derive(Clone, Debug)]
pub struct Frame {
    /// Program counter for this frame (a return address for non-innermost frames).
    pub pc: VirtAddr,
    /// Canonical frame address — also this frame's `DW_OP_call_frame_cfa` base.
    pub cfa: VirtAddr,
    /// The register file as it stood in this frame (recovered for callers).
    pub regs: UserRegs,
    /// Whether a PAC bit was present in the recovered return address.
    pub pac_stripped: bool,
}

/// Read one 64-bit little-endian word from the target.
pub trait MemReader {
    /// Read 8 bytes at `addr`.
    fn read_u64(&self, addr: VirtAddr) -> Result<u64>;
}

/// The value of DWARF register `reg` in `regs` (x0..30 = 0..30, SP = 31, PC = 32).
fn reg_value(regs: &UserRegs, reg: u16) -> Option<u64> {
    match reg {
        0..=30 => Some(regs.regs[reg as usize]),
        31 => Some(regs.sp),
        32 => Some(regs.pc),
        _ => None,
    }
}

fn set_reg(regs: &mut UserRegs, reg: u16, value: u64) {
    match reg {
        0..=30 => regs.regs[reg as usize] = value,
        31 => regs.sp = value,
        32 => regs.pc = value,
        _ => {}
    }
}

/// Look up an unwind row for a module PC.
pub trait RowSource {
    /// Resolve the unwind row for `module_pc`, or `None` if uncovered.
    fn row_for(&self, module_pc: u64) -> Result<Option<chronos_dwarf::UnwindRow>>;
    /// Translate a virtual address to a module address.
    fn to_module(&self, virt: VirtAddr) -> u64;
    /// Whether `module_pc` is inside `main` (a natural place to stop unwinding).
    fn is_main(&self, module_pc: u64) -> bool;
}

/// Walk the stack from `live` registers, producing frames outermost-last. Stops at
/// `main`, an uncovered PC, a null/again-seen return address, or `max_depth`.
pub fn unwind(
    live: &UserRegs,
    rows: &dyn RowSource,
    mem: &dyn MemReader,
    max_depth: usize,
) -> Result<Vec<Frame>> {
    let mut frames = Vec::new();
    let mut regs = *live;
    let mut seen_cfa: Option<u64> = None;

    for depth in 0..max_depth {
        let pc = VirtAddr(regs.pc);
        // For caller frames the PC is a return address; look up the call site by
        // subtracting one so we land within the calling instruction's range.
        let lookup = if depth == 0 {
            pc.raw()
        } else {
            pc.raw().wrapping_sub(1)
        };
        let module_pc = rows.to_module(VirtAddr(lookup));

        let Some(row) = rows.row_for(module_pc)? else {
            // No unwind info: record this frame and stop.
            frames.push(Frame {
                pc,
                cfa: VirtAddr(0),
                regs,
                pac_stripped: false,
            });
            break;
        };

        let cfa = match row.cfa {
            CfaRule::RegisterOffset { reg, offset } => {
                let base = reg_value(&regs, reg)
                    .ok_or_else(|| CoreError::Unexpected(format!("CFA register {reg} invalid")))?;
                VirtAddr((base as i64 + offset) as u64)
            }
            CfaRule::Expression => {
                return Err(CoreError::Unexpected(
                    "unsupported CFA expression in unwind".into(),
                ))
            }
        };

        // Guard against a stack that is not making progress.
        if let Some(prev) = seen_cfa {
            if cfa.raw() <= prev {
                frames.push(Frame {
                    pc,
                    cfa,
                    regs,
                    pac_stripped: false,
                });
                break;
            }
        }
        seen_cfa = Some(cfa.raw());

        // Recover the return address via the RA column's rule.
        let ra_rule = row.rule_for(row.ra_column).cloned();
        let raw_ret = match ra_rule {
            Some(RegRule::Offset(o)) => {
                Some(mem.read_u64(VirtAddr((cfa.raw() as i64 + o) as u64))?)
            }
            Some(RegRule::Register(r)) => reg_value(&regs, r),
            Some(RegRule::SameValue) => reg_value(&regs, row.ra_column),
            _ => reg_value(&regs, row.ra_column), // outermost: RA still live in x30
        };
        let (ret, pac) = match raw_ret {
            Some(r) => (r & VA_MASK, r & !VA_MASK != 0),
            None => (0, false),
        };

        let this_is_main = rows.is_main(module_pc);
        frames.push(Frame {
            pc,
            cfa,
            regs,
            pac_stripped: pac,
        });
        if this_is_main || ret == 0 {
            break;
        }

        // Build the caller's registers: apply every saved-register rule, then set
        // SP to the CFA and PC/LR to the return address.
        let mut caller = regs;
        for (reg, rule) in &row.rules {
            match rule {
                RegRule::Offset(o) => {
                    if let Ok(v) = mem.read_u64(VirtAddr((cfa.raw() as i64 + *o) as u64)) {
                        set_reg(&mut caller, *reg, v);
                    }
                }
                RegRule::Register(r) => {
                    if let Some(v) = reg_value(&regs, *r) {
                        set_reg(&mut caller, *reg, v);
                    }
                }
                _ => {}
            }
        }
        caller.sp = cfa.raw();
        caller.pc = ret;
        caller.regs[30] = ret;
        regs = caller;
    }

    Ok(frames)
}

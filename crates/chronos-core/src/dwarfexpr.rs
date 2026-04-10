//! A small evaluator for the subset of DWARF location expressions Chronos needs.
//!
//! Supported opcodes: `DW_OP_addr`, `DW_OP_fbreg`, `DW_OP_reg0..31`/`regx`,
//! `DW_OP_breg0..31`/`bregx`, `DW_OP_plus_uconst`, `DW_OP_stack_value`,
//! `DW_OP_constu`/`consts`, `DW_OP_lit0..31`, `DW_OP_plus`/`minus`/`deref`. An
//! unsupported opcode yields a clear error rather than a wrong value.

use crate::error::{CoreError, Result};
use chronos_arch::{UserRegs, VirtAddr};

/// The result of evaluating a location expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    /// The object lives in memory at this virtual address.
    Address(VirtAddr),
    /// The object's value is this (from `DW_OP_stack_value`).
    Value(u64),
    /// The object lives entirely in DWARF register `reg`.
    Register(u16),
}

/// The environment a location expression evaluates against: the frame's registers,
/// its frame base (CFA), a module→virtual translator, and a memory reader.
pub trait ExprEnv {
    /// The frame's registers.
    fn regs(&self) -> &UserRegs;
    /// The frame base (`DW_OP_call_frame_cfa` result) for this frame.
    fn frame_base(&self) -> u64;
    /// Translate a module-relative address (`DW_OP_addr` operand) to virtual.
    fn module_to_virt(&self, module_addr: u64) -> u64;
    /// Read 8 bytes for `DW_OP_deref`.
    fn read_u64(&self, addr: VirtAddr) -> Result<u64>;
}

fn reg_value(regs: &UserRegs, reg: u16) -> Result<u64> {
    match reg {
        0..=30 => Ok(regs.regs[reg as usize]),
        31 => Ok(regs.sp),
        32 => Ok(regs.pc),
        other => Err(CoreError::Unexpected(format!(
            "invalid DWARF register {other}"
        ))),
    }
}

fn read_uleb(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut result = 0u64;
    let mut shift = 0;
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        *pos += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    result
}

fn read_sleb(bytes: &[u8], pos: &mut usize) -> i64 {
    let mut result = 0i64;
    let mut shift = 0;
    let mut byte = 0u8;
    while *pos < bytes.len() {
        byte = bytes[*pos];
        *pos += 1;
        result |= ((byte & 0x7f) as i64) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if shift < 64 && (byte & 0x40) != 0 {
        result |= -1i64 << shift;
    }
    result
}

/// Evaluate a DWARF location expression to a [`Location`].
pub fn eval(expr: &[u8], env: &dyn ExprEnv) -> Result<Location> {
    let mut stack: Vec<u64> = Vec::new();
    let mut register: Option<u16> = None;
    let mut is_value = false;
    let mut pos = 0usize;

    while pos < expr.len() {
        let op = expr[pos];
        pos += 1;
        match op {
            // DW_OP_addr: 8-byte module address operand.
            0x03 => {
                if pos + 8 > expr.len() {
                    return Err(truncated());
                }
                // The bounds check above guarantees exactly 8 bytes, so try_into
                // into [u8; 8] cannot fail.
                let a = u64::from_le_bytes(expr[pos..pos + 8].try_into().unwrap());
                pos += 8;
                stack.push(env.module_to_virt(a));
            }
            // DW_OP_deref
            0x06 => {
                let a = stack.pop().ok_or_else(underflow)?;
                stack.push(env.read_u64(VirtAddr(a))?);
            }
            // DW_OP_constu / consts
            0x10 => {
                let v = read_uleb(expr, &mut pos);
                stack.push(v);
            }
            0x11 => {
                let v = read_sleb(expr, &mut pos);
                stack.push(v as u64);
            }
            // DW_OP_plus_uconst
            0x23 => {
                let v = read_uleb(expr, &mut pos);
                let top = stack.pop().ok_or_else(underflow)?;
                stack.push(top.wrapping_add(v));
            }
            // DW_OP_plus / minus
            0x22 => {
                let b = stack.pop().ok_or_else(underflow)?;
                let a = stack.pop().ok_or_else(underflow)?;
                stack.push(a.wrapping_add(b));
            }
            0x1c => {
                let b = stack.pop().ok_or_else(underflow)?;
                let a = stack.pop().ok_or_else(underflow)?;
                stack.push(a.wrapping_sub(b));
            }
            // DW_OP_lit0..=lit31
            0x30..=0x4f => stack.push((op - 0x30) as u64),
            // DW_OP_reg0..=reg31: value is entirely in a register.
            0x50..=0x6f => register = Some((op - 0x50) as u16),
            // DW_OP_breg0..=breg31: register + SLEB offset -> address.
            0x70..=0x8f => {
                let off = read_sleb(expr, &mut pos);
                let base = reg_value(env.regs(), (op - 0x70) as u16)?;
                stack.push((base as i64 + off) as u64);
            }
            // DW_OP_regx
            0x90 => register = Some(read_uleb(expr, &mut pos) as u16),
            // DW_OP_fbreg: frame base + SLEB offset.
            0x91 => {
                let off = read_sleb(expr, &mut pos);
                stack.push((env.frame_base() as i64 + off) as u64);
            }
            // DW_OP_bregx
            0x92 => {
                let reg = read_uleb(expr, &mut pos) as u16;
                let off = read_sleb(expr, &mut pos);
                let base = reg_value(env.regs(), reg)?;
                stack.push((base as i64 + off) as u64);
            }
            // DW_OP_stack_value: top of stack is the value itself.
            0x9f => is_value = true,
            other => {
                return Err(CoreError::Unexpected(format!(
                    "unsupported location expression: DW_OP {other:#04x}"
                )))
            }
        }
    }

    if let Some(reg) = register {
        return Ok(Location::Register(reg));
    }
    let top = stack
        .pop()
        .ok_or_else(|| CoreError::Unexpected("location expression produced no result".into()))?;
    if is_value {
        Ok(Location::Value(top))
    } else {
        Ok(Location::Address(VirtAddr(top)))
    }
}

fn underflow() -> CoreError {
    CoreError::Unexpected("DWARF expression stack underflow".into())
}
fn truncated() -> CoreError {
    CoreError::Unexpected("truncated DWARF expression".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeEnv {
        regs: UserRegs,
        cfa: u64,
    }
    impl ExprEnv for FakeEnv {
        fn regs(&self) -> &UserRegs {
            &self.regs
        }
        fn frame_base(&self) -> u64 {
            self.cfa
        }
        fn module_to_virt(&self, m: u64) -> u64 {
            m + 0x5555_0000
        }
        fn read_u64(&self, _addr: VirtAddr) -> Result<u64> {
            Ok(0xdead_beef)
        }
    }

    fn env() -> FakeEnv {
        let mut regs = UserRegs::default();
        regs.regs[1] = 0x1000;
        FakeEnv { regs, cfa: 0x8000 }
    }

    #[test]
    fn fbreg_is_frame_base_plus_offset() {
        // DW_OP_fbreg -20  (0x91, SLEB -20 = 0x6c)
        let loc = eval(&[0x91, 0x6c], &env()).unwrap();
        assert_eq!(loc, Location::Address(VirtAddr(0x8000 - 20)));
    }

    #[test]
    fn breg_and_regx_and_stack_value() {
        // DW_OP_breg1 +16  (0x71, SLEB 16 = 0x10)
        assert_eq!(
            eval(&[0x71, 0x10], &env()).unwrap(),
            Location::Address(VirtAddr(0x1010))
        );
        // DW_OP_reg5
        assert_eq!(eval(&[0x55], &env()).unwrap(), Location::Register(5));
        // DW_OP_constu 42, DW_OP_stack_value
        assert_eq!(
            eval(&[0x10, 42, 0x9f], &env()).unwrap(),
            Location::Value(42)
        );
    }

    #[test]
    fn addr_is_translated() {
        // DW_OP_addr 0x100
        let mut e = vec![0x03];
        e.extend_from_slice(&0x100u64.to_le_bytes());
        assert_eq!(
            eval(&e, &env()).unwrap(),
            Location::Address(VirtAddr(0x5555_0100))
        );
    }

    #[test]
    fn unsupported_opcode_errors_clearly() {
        // DW_OP_call4 (0x99) is not supported.
        let err = eval(&[0x99, 0, 0, 0, 0], &env()).unwrap_err();
        assert!(format!("{err}").contains("unsupported location expression"));
    }
}

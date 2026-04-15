//! Scanning executable memory for `MRS` reads of the generic timer registers.
//!
//! These reads (`CNTVCT_EL0` etc.) are userspace-visible and cannot be trapped
//! per-process from userspace on AArch64. Because Chronos single-steps during
//! recording and replay, it does not need to patch them with `BRK` (the approach a
//! non-single-stepped design would use): it recognises the instruction by decoding
//! it, records the value the hardware produced, and re-injects that value at the
//! same execution point on replay. This module is the pure decoder used for that;
//! the encodings were verified by assembly in spike 8.

use chronos_arch::encoding::decode_mrs_timer;
use chronos_arch::TimerReg;

/// A generic-timer read found in a code buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerRead {
    /// Module-relative address of the instruction.
    pub addr: u64,
    /// Which timer register is read.
    pub reg: TimerReg,
    /// Destination general-purpose register (0..=31).
    pub rt: u8,
}

/// Scan `code` (a run of 4-byte little-endian instructions starting at module
/// address `base`) and return every generic-timer `MRS` read found.
pub fn scan(code: &[u8], base: u64) -> Vec<TimerRead> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= code.len() {
        let word = u32::from_le_bytes([code[i], code[i + 1], code[i + 2], code[i + 3]]);
        if let Some((reg, rt)) = decode_mrs_timer(word) {
            out.push(TimerRead {
                addr: base + i as u64,
                reg,
                rt,
            });
        }
        i += 4;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_cntvct_read_among_other_instructions() {
        // nop, mrs x3 cntvct_el0 (0xd53be043), nop
        let mut code = Vec::new();
        code.extend_from_slice(&0xD503_201Fu32.to_le_bytes()); // nop
        code.extend_from_slice(&0xD53B_E043u32.to_le_bytes()); // mrs x3, cntvct_el0
        code.extend_from_slice(&0xD503_201Fu32.to_le_bytes()); // nop
        let reads = scan(&code, 0x1000);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].addr, 0x1004);
        assert_eq!(reads[0].reg, TimerReg::CntVct);
        assert_eq!(reads[0].rt, 3);
    }

    #[test]
    fn empty_when_no_timer_reads() {
        let code = 0xD503_201Fu32.to_le_bytes().to_vec();
        assert!(scan(&code, 0).is_empty());
    }
}

//! Instruction words and aligned-word patching.
//!
//! `ptrace` transfers a machine word (8 bytes) at a time, but AArch64 instructions
//! are 4 bytes. Patching one instruction is therefore a read-modify-write of the
//! containing aligned 8-byte word: take the peeked word, replace the correct
//! 4-byte half, and poke it back. This module is where that surgery lives, kept
//! pure so it can be exhaustively unit-tested without a process.

use std::fmt;

/// A single 4-byte AArch64 instruction.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstructionWord(pub u32);

impl InstructionWord {
    /// The raw 32-bit encoding.
    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

impl fmt::Debug for InstructionWord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InstructionWord({:#010x})", self.0)
    }
}

/// Which half of an aligned 8-byte machine word an instruction occupies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordHalf {
    /// The low four bytes (address offset 0 within the aligned word).
    Low,
    /// The high four bytes (address offset 4 within the aligned word).
    High,
}

impl WordHalf {
    /// Determine the half from a target address's offset within its 8-byte word.
    /// Any 4-byte-aligned address falls cleanly into one half; a misaligned
    /// address (offset 1..=3 or 5..=7) is not a valid instruction address and
    /// yields `None`.
    #[inline]
    pub const fn from_word_offset(offset: u64) -> Option<WordHalf> {
        match offset {
            0 => Some(WordHalf::Low),
            4 => Some(WordHalf::High),
            _ => None,
        }
    }
}

/// Extract the instruction occupying `half` of an aligned 8-byte `word`.
#[inline]
pub const fn extract(word: u64, half: WordHalf) -> InstructionWord {
    match half {
        WordHalf::Low => InstructionWord(word as u32),
        WordHalf::High => InstructionWord((word >> 32) as u32),
    }
}

/// Replace `half` of an aligned 8-byte `word` with `insn`, leaving the other half
/// untouched. This is the core of breakpoint insertion and removal.
#[inline]
pub const fn patch(word: u64, half: WordHalf, insn: InstructionWord) -> u64 {
    let insn = insn.0 as u64;
    match half {
        WordHalf::Low => (word & 0xFFFF_FFFF_0000_0000) | insn,
        WordHalf::High => (word & 0x0000_0000_FFFF_FFFF) | (insn << 32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIG: u64 = 0x1122_3344_5566_7788;

    #[test]
    fn patch_low_half_preserves_high() {
        let out = patch(ORIG, WordHalf::Low, InstructionWord(0xD420_0000));
        assert_eq!(out, 0x1122_3344_D420_0000);
        assert_eq!(extract(out, WordHalf::Low), InstructionWord(0xD420_0000));
        assert_eq!(extract(out, WordHalf::High), InstructionWord(0x1122_3344));
    }

    #[test]
    fn patch_high_half_preserves_low() {
        let out = patch(ORIG, WordHalf::High, InstructionWord(0xD420_0000));
        assert_eq!(out, 0xD420_0000_5566_7788);
        assert_eq!(extract(out, WordHalf::High), InstructionWord(0xD420_0000));
        assert_eq!(extract(out, WordHalf::Low), InstructionWord(0x5566_7788));
    }

    #[test]
    fn half_from_offset() {
        assert_eq!(WordHalf::from_word_offset(0), Some(WordHalf::Low));
        assert_eq!(WordHalf::from_word_offset(4), Some(WordHalf::High));
        assert_eq!(WordHalf::from_word_offset(2), None);
        assert_eq!(WordHalf::from_word_offset(7), None);
    }

    #[test]
    fn patch_then_extract_round_trips_both_halves() {
        for (half, other) in [
            (WordHalf::Low, WordHalf::High),
            (WordHalf::High, WordHalf::Low),
        ] {
            let patched = patch(ORIG, half, InstructionWord(0xAABB_CCDD));
            assert_eq!(extract(patched, half), InstructionWord(0xAABB_CCDD));
            // The other half is byte-identical to the original.
            assert_eq!(extract(patched, other), extract(ORIG, other));
        }
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Patching a half then extracting it returns exactly what went in, and the
        // untouched half is preserved bit-for-bit, at arbitrary word/instruction values.
        #[test]
        fn patch_extract_roundtrip(word in any::<u64>(), insn in any::<u32>(), high in any::<bool>()) {
            let half = if high { WordHalf::High } else { WordHalf::Low };
            let other = if high { WordHalf::Low } else { WordHalf::High };
            let patched = patch(word, half, InstructionWord(insn));
            prop_assert_eq!(extract(patched, half), InstructionWord(insn));
            prop_assert_eq!(extract(patched, other), extract(word, other));
        }
    }
}

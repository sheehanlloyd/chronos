//! AArch64 instruction encodings Chronos injects or scans for.
//!
//! Every constant and formula here was verified by assembling the instruction
//! locally, not taken from memory (see `docs/SPIKES.md` spike 8 for the MRS
//! encodings and `docs/AARCH64.md`). The destination register of an `MRS` sits in
//! the low five bits, so a single mask covers all 32 registers.

/// `BRK #0` — the software breakpoint. Stored little-endian as `00 00 20 D4`.
pub const BRK_WORD: u32 = 0xD420_0000;

/// `SVC #0` — supervisor call, used to inject syscalls (e.g. `clone` for a
/// checkpoint). Stored little-endian as `01 00 00 D4`.
pub const SVC_WORD: u32 = 0xD400_0001;

/// Whether `word` is an `svc` instruction (any immediate).
pub const fn is_svc(word: u32) -> bool {
    (word & 0xFFE0_001F) == 0xD400_0001
}

/// Whether `word` is a branch-with-link (a function call): `BL <imm>` or
/// `BLR <reg>`. Used by source-level `next` to step over calls by breakpointing the
/// return address. `BL` is the top-6-bit pattern `100101`; `BLR` is a fixed
/// encoding with the register in bits `[9:5]`.
pub const fn is_call(word: u32) -> bool {
    (word & 0xFC00_0000) == 0x9400_0000 || (word & 0xFFFF_FC1F) == 0xD63F_0000
}

/// The three generic-timer registers Chronos traps for deterministic replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerReg {
    /// `CNTFRQ_EL0` — timer frequency.
    CntFrq,
    /// `CNTPCT_EL0` — physical count.
    CntPct,
    /// `CNTVCT_EL0` — virtual count (the common `rdtsc`-equivalent).
    CntVct,
}

impl TimerReg {
    /// The `MRS` base encoding for this register with destination register 0.
    /// OR in the destination register number (0..=30) to get the full word.
    const fn base(self) -> u32 {
        match self {
            TimerReg::CntFrq => 0xD53B_E000,
            TimerReg::CntPct => 0xD53B_E020,
            TimerReg::CntVct => 0xD53B_E040,
        }
    }

    /// Human-readable register name, e.g. `"cntvct_el0"`.
    pub const fn name(self) -> &'static str {
        match self {
            TimerReg::CntFrq => "cntfrq_el0",
            TimerReg::CntPct => "cntpct_el0",
            TimerReg::CntVct => "cntvct_el0",
        }
    }
}

/// Encode `mrs x{rt}, <timer>`. `rt` must be in `0..=31`; values outside that
/// range are masked to five bits, which is exactly the instruction's field width.
pub const fn encode_mrs_timer(reg: TimerReg, rt: u8) -> u32 {
    reg.base() | (rt as u32 & 0x1f)
}

/// If `word` is an `MRS` read of one of the generic timer registers, return which
/// register and the destination register number. Returns `None` otherwise.
///
/// The match is exact on bits `[31:5]`; the low five bits carry the destination
/// register, so every one of the 32 encodings for a given timer is recognised.
pub const fn decode_mrs_timer(word: u32) -> Option<(TimerReg, u8)> {
    let rt = (word & 0x1f) as u8;
    let base = word & !0x1f;
    let reg = if base == TimerReg::CntFrq.base() {
        TimerReg::CntFrq
    } else if base == TimerReg::CntPct.base() {
        TimerReg::CntPct
    } else if base == TimerReg::CntVct.base() {
        TimerReg::CntVct
    } else {
        return None;
    };
    Some((reg, rt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_encodings() {
        assert_eq!(BRK_WORD, 0xD420_0000);
        assert_eq!(SVC_WORD, 0xD400_0001);
        assert_eq!(BRK_WORD.to_le_bytes(), [0x00, 0x00, 0x20, 0xD4]);
        assert_eq!(SVC_WORD.to_le_bytes(), [0x01, 0x00, 0x00, 0xD4]);
    }

    #[test]
    fn svc_decoding() {
        assert!(is_svc(0xD400_0001)); // svc #0
        assert!(is_svc(0xD400_0021)); // svc #1
        assert!(!is_svc(0xD420_0000)); // brk #0
        assert!(!is_svc(0xD400_0002)); // hvc #0
        assert!(!is_svc(0xD503_201F)); // nop
    }

    #[test]
    fn mrs_matches_assembler_across_all_registers() {
        // Values assembled and confirmed in spike 8 for a sample; here we assert the
        // formula holds for every one of the 32 destination registers and round-trips.
        for rt in 0u8..32 {
            for reg in [TimerReg::CntFrq, TimerReg::CntPct, TimerReg::CntVct] {
                let w = encode_mrs_timer(reg, rt);
                assert_eq!(decode_mrs_timer(w), Some((reg, rt)), "reg {reg:?} rt {rt}");
            }
        }
        // Spot checks against the objdump output in docs/SPIKES.md.
        assert_eq!(encode_mrs_timer(TimerReg::CntVct, 0), 0xD53B_E040);
        assert_eq!(encode_mrs_timer(TimerReg::CntVct, 30), 0xD53B_E05E);
        assert_eq!(encode_mrs_timer(TimerReg::CntPct, 15), 0xD53B_E02F);
        assert_eq!(encode_mrs_timer(TimerReg::CntFrq, 1), 0xD53B_E001);
    }

    #[test]
    fn call_detection() {
        // `bl 0x...` encodes as 0x94/0x97 top bits; `blr x0` = 0xD63F0000.
        assert!(is_call(0x9400_0008)); // bl +32
        assert!(is_call(0x97ff_ffe0)); // bl backward
        assert!(is_call(0xD63F_0000)); // blr x0
        assert!(is_call(0xD63F_0120)); // blr x9
                                       // Not calls: b (0x14...), ret (0xD65F03C0), nop, brk.
        assert!(!is_call(0x1400_0008)); // b (no link)
        assert!(!is_call(0xD65F_03C0)); // ret
        assert!(!is_call(0xD503_201F)); // nop
        assert!(!is_call(BRK_WORD));
    }

    #[test]
    fn non_timer_words_are_rejected() {
        assert_eq!(decode_mrs_timer(BRK_WORD), None);
        assert_eq!(decode_mrs_timer(SVC_WORD), None);
        assert_eq!(decode_mrs_timer(0xD503_201F /* nop */), None);
        // A neighbouring system register that is not a generic timer.
        assert_eq!(decode_mrs_timer(0xD53B_E060), None);
    }
}

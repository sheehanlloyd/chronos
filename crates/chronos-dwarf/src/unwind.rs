//! Call-frame-information (CFI) unwinding via `.eh_frame`.
//!
//! For a given module-relative PC this resolves the CFA rule and each saved
//! register's rule into an owned [`UnwindRow`]. The live register application —
//! computing the CFA from the frame's registers and reading saved registers from
//! the stack — happens in `chronos-core`, which has the process. CFI is what makes
//! `DW_AT_frame_base = DW_OP_call_frame_cfa` evaluable, so it must work before any
//! local variable can be read (spike 9 verified this end to end).

use crate::elf::ElfImage;
use crate::error::{DwarfError, Result};
use gimli::{
    BaseAddresses, CfaRule as GCfa, EhFrame, LittleEndian, RegisterRule as GReg, UnwindContext,
    UnwindSection,
};

/// How to compute the canonical frame address for a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CfaRule {
    /// CFA = value of register `reg` + `offset`.
    RegisterOffset {
        /// DWARF register number.
        reg: u16,
        /// Signed byte offset.
        offset: i64,
    },
    /// CFA is given by a DWARF expression (not expected at `-O0`; carried as bytes).
    Expression,
}

/// How to recover a saved register in the caller frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegRule {
    /// Not recoverable / not saved.
    Undefined,
    /// Unchanged from the callee.
    SameValue,
    /// Saved at `[CFA + offset]`.
    Offset(i64),
    /// Equals `CFA + offset` (value, not memory).
    ValOffset(i64),
    /// Held in another register.
    Register(u16),
    /// Anything Chronos does not model (expressions, architectural, ...).
    Unsupported,
}

/// The unwind rules that apply at one PC.
#[derive(Clone, Debug)]
pub struct UnwindRow {
    /// How to compute the CFA.
    pub cfa: CfaRule,
    /// The DWARF register number that holds the return address (normally 30).
    pub ra_column: u16,
    /// Register rules, as (register number, rule).
    pub rules: Vec<(u16, RegRule)>,
}

impl UnwindRow {
    /// The rule for a specific register, if recorded.
    pub fn rule_for(&self, reg: u16) -> Option<&RegRule> {
        self.rules
            .iter()
            .find(|(r, _)| *r == reg)
            .map(|(_, rule)| rule)
    }
}

/// Owns the `.eh_frame` bytes and its link-time address (needed for the pc-relative
/// pointer encodings the CIE uses).
pub struct UnwindInfo {
    eh_frame: Vec<u8>,
    section_addr: u64,
    present: bool,
}

impl UnwindInfo {
    /// Build from an ELF image. If there is no `.eh_frame`, unwinding is reported
    /// as unavailable rather than failing.
    pub fn build(elf: &ElfImage) -> Result<UnwindInfo> {
        use object::{Object, ObjectSection};
        let obj = elf.object()?;
        let (eh_frame, section_addr, present) = match obj.section_by_name(".eh_frame") {
            Some(sec) => {
                let data = sec.data().map_err(|source| DwarfError::Parse {
                    path: elf.path().to_string(),
                    source,
                })?;
                (data.to_vec(), sec.address(), true)
            }
            None => (Vec::new(), 0, false),
        };
        Ok(UnwindInfo {
            eh_frame,
            section_addr,
            present,
        })
    }

    /// Whether unwind information is available.
    pub fn is_present(&self) -> bool {
        self.present
    }

    /// Resolve the unwind row for a module-relative PC. `Ok(None)` means there is
    /// no unwind info covering that address (e.g. the outermost frame).
    pub fn row_for(&self, module_pc: u64) -> Result<Option<UnwindRow>> {
        if !self.present {
            return Ok(None);
        }
        let eh = EhFrame::new(&self.eh_frame, LittleEndian);
        let bases = BaseAddresses::default().set_eh_frame(self.section_addr);
        let mut ctx = UnwindContext::new();

        // The return-address column lives on the CIE; fetch the FDE to read it.
        let fde = match eh.fde_for_address(&bases, module_pc, EhFrame::cie_from_offset) {
            Ok(fde) => fde,
            Err(gimli::Error::NoUnwindInfoForAddress) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let ra_column = fde.cie().return_address_register().0;

        let row =
            match eh.unwind_info_for_address(&bases, &mut ctx, module_pc, EhFrame::cie_from_offset)
            {
                Ok(row) => row,
                Err(gimli::Error::NoUnwindInfoForAddress) => return Ok(None),
                Err(e) => return Err(e.into()),
            };

        let cfa = match row.cfa() {
            GCfa::RegisterAndOffset { register, offset } => CfaRule::RegisterOffset {
                reg: register.0,
                offset: *offset,
            },
            GCfa::Expression(_) => CfaRule::Expression,
        };

        let mut rules = Vec::new();
        for (reg, rule) in row.registers() {
            rules.push((reg.0, map_reg_rule(rule)));
        }

        Ok(Some(UnwindRow {
            cfa,
            ra_column,
            rules,
        }))
    }
}

fn map_reg_rule(rule: &GReg<usize>) -> RegRule {
    match rule {
        GReg::Undefined => RegRule::Undefined,
        GReg::SameValue => RegRule::SameValue,
        GReg::Offset(o) => RegRule::Offset(*o),
        GReg::ValOffset(o) => RegRule::ValOffset(*o),
        GReg::Register(r) => RegRule::Register(r.0),
        _ => RegRule::Unsupported,
    }
}

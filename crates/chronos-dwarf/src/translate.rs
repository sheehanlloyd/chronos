//! Load-base resolution and the **single** point of address translation.
//!
//! DWARF and ELF addresses are link-relative ([`ModuleAddr`]); the running process
//! places the module at a runtime base ([`VirtAddr`]). Every crossing between the
//! two spaces goes through an [`AddressTranslator`]. Nothing else in the workspace
//! adds or subtracts a load base by hand — that discipline is what keeps PIE
//! offset bugs, the most common silent failure in a debugger, out of the code.

use crate::elf::ElfImage;
use crate::error::{DwarfError, Result};
use crate::proc;
use chronos_arch::{ModuleAddr, Pid, VirtAddr};

/// Translates between a module's link-relative addresses and the live process's
/// virtual addresses for a single loaded module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressTranslator {
    base: u64,
}

impl AddressTranslator {
    /// Construct a translator for a known load base. `0` is correct for a non-PIE
    /// (ET_EXEC) module.
    pub fn new(base: u64) -> AddressTranslator {
        AddressTranslator { base }
    }

    /// The load base.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Module → virtual: add the load base.
    pub fn to_virt(&self, addr: ModuleAddr) -> VirtAddr {
        VirtAddr(addr.raw().wrapping_add(self.base))
    }

    /// Virtual → module: subtract the load base. A virtual address below the base
    /// (not part of this module) wraps; callers translate only addresses they know
    /// belong to this module.
    pub fn to_module(&self, addr: VirtAddr) -> ModuleAddr {
        ModuleAddr(addr.raw().wrapping_sub(self.base))
    }
}

/// Resolve the load base for `elf` as loaded in process `pid`.
///
/// For a PIE (ET_DYN) the base is `AT_ENTRY` from the auxiliary vector minus the
/// ELF `e_entry`, which does not depend on the layout of the maps file. For a non-PIE
/// (ET_EXEC) the base is `0`. In both cases the maps are read as a cross-check and
/// both values are logged.
pub fn resolve_load_base(pid: Pid, elf: &ElfImage) -> Result<AddressTranslator> {
    if !elf.is_pie() {
        tracing::debug!(target: "chronos::loadbase", pid = pid.as_raw(), "ET_EXEC: base 0");
        cross_check(pid, elf, 0);
        return Ok(AddressTranslator::new(0));
    }

    let at_entry = proc::read_at_entry(pid)?;
    let e_entry = elf.entry().raw();
    let base = at_entry
        .checked_sub(e_entry)
        .ok_or_else(|| DwarfError::LoadBase {
            pid,
            reason: format!("AT_ENTRY {at_entry:#x} < e_entry {e_entry:#x}"),
        })?;
    tracing::debug!(
        target: "chronos::loadbase",
        pid = pid.as_raw(),
        at_entry = format_args!("{at_entry:#x}"),
        e_entry = format_args!("{e_entry:#x}"),
        base = format_args!("{base:#x}"),
        "PIE: base = AT_ENTRY - e_entry"
    );
    cross_check(pid, elf, base);
    Ok(AddressTranslator::new(base))
}

/// Log the load base inferred from `/proc/pid/maps` alongside the authoritative
/// one, so a mismatch is visible in the trace without being fatal.
fn cross_check(pid: Pid, elf: &ElfImage, base: u64) {
    let Ok(maps) = proc::read_maps(pid) else {
        return;
    };
    // Find the first executable mapping backed by this binary. Its start minus its
    // file offset is the module's load base as maps sees it.
    let want = std::path::Path::new(elf.path())
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());
    let maps_base = maps
        .iter()
        .find(|m| {
            m.x && m
                .path
                .as_deref()
                .and_then(|p| std::path::Path::new(p).file_name())
                .and_then(|s| s.to_str())
                == want.as_deref()
        })
        .map(|m| m.start.wrapping_sub(m.offset));
    tracing::debug!(
        target: "chronos::loadbase",
        pid = pid.as_raw(),
        authoritative = format_args!("{base:#x}"),
        from_maps = ?maps_base.map(|b| format!("{b:#x}")),
        agrees = maps_base == Some(base),
        "load-base cross-check"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_round_trips() {
        let t = AddressTranslator::new(0xaaaa_0000);
        let m = ModuleAddr(0x760);
        let v = t.to_virt(m);
        assert_eq!(v, VirtAddr(0xaaaa_0760));
        assert_eq!(t.to_module(v), m);
    }

    #[test]
    fn non_pie_base_is_identity() {
        let t = AddressTranslator::new(0);
        assert_eq!(t.to_virt(ModuleAddr(0x400760)), VirtAddr(0x400760));
        assert_eq!(t.to_module(VirtAddr(0x400760)), ModuleAddr(0x400760));
    }
}

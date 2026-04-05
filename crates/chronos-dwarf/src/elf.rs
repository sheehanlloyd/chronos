//! ELF object loading.
//!
//! The binary is read into an owned buffer (not `mmap`ed): `memmap2::Mmap::map`
//! is `unsafe`, and Chronos confines all `unsafe` to `chronos-ptrace` (SPEC §7).
//! For debuggee binaries of this size the difference is immaterial, and keeping
//! the invariant intact is worth more; see `docs/DESIGN_NOTES.md`.

use crate::error::{DwarfError, Result};
use chronos_arch::ModuleAddr;

/// A loaded ELF image, owning its bytes so that DWARF sections and the entry
/// point can be read without a live process.
pub struct ElfImage {
    path: String,
    data: Vec<u8>,
    entry: u64,
    is_pie: bool,
}

impl ElfImage {
    /// Read and parse the ELF at `path`.
    pub fn load(path: &str) -> Result<ElfImage> {
        let data = std::fs::read(path).map_err(|source| DwarfError::Open {
            path: path.to_string(),
            source,
        })?;
        let (entry, is_pie) = {
            let obj = object::File::parse(&*data).map_err(|source| DwarfError::Parse {
                path: path.to_string(),
                source,
            })?;
            use object::{Object, ObjectKind};
            // ET_DYN (PIE, and shared objects) load at a runtime base; ET_EXEC loads
            // at its link address (base 0). object reports ET_DYN as `Dynamic`.
            let is_pie = matches!(obj.kind(), ObjectKind::Dynamic);
            (obj.entry(), is_pie)
        };
        tracing::debug!(target: "chronos::elf", path, entry = format_args!("{entry:#x}"), is_pie, "loaded ELF");
        Ok(ElfImage {
            path: path.to_string(),
            data,
            entry,
            is_pie,
        })
    }

    /// The ELF `e_entry`, as a module-relative address.
    pub fn entry(&self) -> ModuleAddr {
        ModuleAddr(self.entry)
    }

    /// Whether this is a position-independent executable (ET_DYN). PIE binaries
    /// load at a runtime base that must be added to every module address; non-PIE
    /// (ET_EXEC) binaries have a load base of zero.
    pub fn is_pie(&self) -> bool {
        self.is_pie
    }

    /// The path this image was loaded from.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The raw ELF bytes.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Re-parse the object for section access. Cheap (header parsing only); borrows
    /// this image's bytes.
    pub fn object(&self) -> Result<object::File<'_>> {
        object::File::parse(&*self.data).map_err(|source| DwarfError::Parse {
            path: self.path.clone(),
            source,
        })
    }

    /// The names of the dynamic functions this binary imports (undefined dynamic
    /// symbols). Used by the recorder to detect nondeterminism sources it cannot
    /// replay faithfully (e.g. `clock_gettime`, `fgets`) and refuse to record.
    pub fn imported_functions(&self) -> Result<Vec<String>> {
        use object::{Object, ObjectSymbol};
        let obj = self.object()?;
        let mut out = Vec::new();
        for sym in obj.dynamic_symbols() {
            if sym.is_undefined() {
                if let Ok(name) = sym.name() {
                    if !name.is_empty() {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Resolve a function/object symbol by exact name to its module-relative
    /// address. Returns `None` if no such symbol is present (e.g. stripped).
    pub fn symbol(&self, name: &str) -> Result<Option<ModuleAddr>> {
        use object::{Object, ObjectSymbol};
        let obj = self.object()?;
        for sym in obj.symbols() {
            if sym.name().map(|n| n == name).unwrap_or(false) {
                return Ok(Some(ModuleAddr(sym.address())));
            }
        }
        Ok(None)
    }

    /// The name of the function symbol whose range contains `addr`, if any.
    pub fn symbol_containing(&self, addr: ModuleAddr) -> Result<Option<String>> {
        use object::{Object, ObjectSymbol, SymbolKind};
        let obj = self.object()?;
        let mut best: Option<(u64, String)> = None;
        for sym in obj.symbols() {
            if sym.kind() != SymbolKind::Text {
                continue;
            }
            let start = sym.address();
            let size = sym.size();
            let contains = if size == 0 {
                start == addr.raw()
            } else {
                addr.raw() >= start && addr.raw() < start + size
            };
            if contains {
                if let Ok(name) = sym.name() {
                    let better = best.as_ref().map(|(s, _)| start >= *s).unwrap_or(true);
                    if better {
                        best = Some((start, name.to_string()));
                    }
                }
            }
        }
        Ok(best.map(|(_, n)| n))
    }

    /// The bytes of a named section, or `None` if absent. Used by the line-table,
    /// DIE, and CFI layers to hand sections to gimli.
    pub fn section(&self, name: &str) -> Result<Option<Vec<u8>>> {
        use object::{Object, ObjectSection};
        let obj = self.object()?;
        match obj.section_by_name(name) {
            Some(s) => {
                let data = s.data().map_err(|source| DwarfError::Parse {
                    path: self.path.clone(),
                    source,
                })?;
                Ok(Some(data.to_vec()))
            }
            None => Ok(None),
        }
    }
}

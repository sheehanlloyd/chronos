//! Shared gimli plumbing: load the DWARF sections of an [`ElfImage`] and run a
//! closure over a borrowed `gimli::Dwarf`.
//!
//! DWARF indices (line table, DIE index, type model) are built eagerly into owned
//! Rust structures, so the borrowed `gimli::Dwarf` only needs to live for the
//! duration of construction. That keeps the rest of the crate free of gimli
//! lifetimes and self-referential structs.

use crate::elf::ElfImage;
use crate::error::Result;
use gimli::{EndianSlice, RunTimeEndian};
use std::borrow::Cow;

/// The reader type used throughout: a little-endian slice (AArch64 is LE).
pub type Reader<'a> = EndianSlice<'a, RunTimeEndian>;

/// Load the DWARF sections from `elf` and invoke `f` with a borrowed `Dwarf`.
pub fn with_dwarf<T>(
    elf: &ElfImage,
    f: impl FnOnce(&gimli::Dwarf<Reader<'_>>, RunTimeEndian) -> Result<T>,
) -> Result<T> {
    let endian = RunTimeEndian::Little;
    // Load each section's bytes into an owned Cow. Missing sections become empty,
    // which gimli treats as "no data" — correct for optional DWARF sections.
    let load = |id: gimli::SectionId| -> std::result::Result<Cow<'static, [u8]>, gimli::Error> {
        match elf.section(id.name()) {
            Ok(Some(bytes)) => Ok(Cow::Owned(bytes)),
            _ => Ok(Cow::Owned(Vec::new())),
        }
    };
    let dwarf_sections = gimli::DwarfSections::load(load)?;
    let dwarf = dwarf_sections.borrow(|section| EndianSlice::new(section, endian));
    f(&dwarf, endian)
}

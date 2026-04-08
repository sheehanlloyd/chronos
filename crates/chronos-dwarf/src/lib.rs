//! ELF and DWARF parsing for Chronos: object loading, load-base resolution and
//! address translation, and (in later milestones) line tables, the DIE index,
//! the type model, CFI unwinding, and the DWARF location evaluator.
//!
//! # Responsibilities
//! - Load an ELF image into memory and expose its entry point, PIE-ness, and
//!   sections ([`elf`]).
//! - Resolve a module's runtime load base from the auxiliary vector and provide
//!   the single [`AddressTranslator`] through which all `ModuleAddr`↔`VirtAddr`
//!   conversion flows ([`translate`]).
//!
//! # Invariants
//! - Address translation happens only via [`AddressTranslator`]; no other code
//!   adds or subtracts a load base.
//! - This crate reads files (the binary, `/proc/<pid>`) but never issues `ptrace`,
//!   which keeps the DWARF logic unit-testable without a live process.

#![warn(missing_docs)]

pub mod die;
pub mod dwarf;
pub mod elf;
pub mod error;
pub mod line;
pub mod proc;
pub mod translate;
pub mod types;
pub mod unwind;

pub use die::{DwarfInfo, LocationExpr, Subprogram, Variable};
pub use elf::ElfImage;
pub use error::{DwarfError, Result};
pub use line::{LineRow, LineTable};
pub use translate::{resolve_load_base, AddressTranslator};
pub use types::{Encoding, Member, Type, TypeIndex, TypeKey};
pub use unwind::{CfaRule, RegRule, UnwindInfo, UnwindRow};

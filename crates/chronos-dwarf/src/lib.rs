//! ELF loading and address translation for Chronos.
//!
//! Later milestones add line tables, the DIE index, the type model, and CFI
//! unwinding on top of this foundation.

#![warn(missing_docs)]

pub mod elf;
pub mod error;
pub mod proc;
pub mod translate;

pub use elf::ElfImage;
pub use error::{DwarfError, Result};
pub use translate::{resolve_load_base, AddressTranslator};

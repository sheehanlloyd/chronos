//! Error type for ELF/DWARF loading and address resolution.

use chronos_arch::Pid;

/// Failures parsing an object file or resolving addresses against a live process.
#[derive(Debug, thiserror::Error)]
pub enum DwarfError {
    /// The object file could not be opened or memory-mapped.
    #[error("cannot open object {path}: {source}")]
    Open {
        /// Path that failed to open.
        path: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// The object file could not be parsed as ELF.
    #[error("cannot parse ELF {path}: {source}")]
    Parse {
        /// Path that failed to parse.
        path: String,
        /// Underlying object-crate error.
        source: object::Error,
    },

    /// The auxiliary vector could not be read or lacked `AT_ENTRY`.
    #[error("cannot resolve load base for pid {pid}: {reason}")]
    LoadBase {
        /// The target pid.
        pid: Pid,
        /// What specifically went wrong.
        reason: String,
    },

    /// A DWARF parsing/evaluation error from gimli.
    #[error("DWARF error: {0}")]
    Gimli(#[from] gimli::Error),

    /// A required ELF section was absent.
    #[error("missing section {0}")]
    MissingSection(&'static str),
}

/// Convenience alias for results from this crate.
pub type Result<T> = std::result::Result<T, DwarfError>;

//! Error type for the record/replay engine.

/// Failures during recording or reverse execution.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// An error from the debugger core.
    #[error(transparent)]
    Core(#[from] chronos_core::CoreError),

    /// An error from the ptrace layer.
    #[error(transparent)]
    Ptrace(#[from] chronos_ptrace::PtraceError),

    /// An error from the ELF/DWARF layer.
    #[error(transparent)]
    Dwarf(#[from] chronos_dwarf::DwarfError),

    /// Recording failed.
    #[error("recording failed: {0}")]
    Record(String),

    /// Recording was refused because the target's nondeterminism cannot be
    /// replayed faithfully (e.g. vDSO clock reads, unisolable file/external input).
    /// Chronos refuses rather than producing a recording that would diverge on
    /// replay (SPEC §6.4).
    #[error("cannot record faithfully: {0}")]
    Refused(String),

    /// Replay/reverse execution failed.
    #[error("replay failed: {0}")]
    Replay(String),
}

/// Convenience alias for results from this crate.
pub type Result<T> = std::result::Result<T, RecordError>;

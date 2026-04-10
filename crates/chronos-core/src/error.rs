//! Error type for the debugger core.

use chronos_arch::VirtAddr;

/// Failures from driving the inferior at the debugger level.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// An error from the ptrace layer.
    #[error(transparent)]
    Ptrace(#[from] chronos_ptrace::PtraceError),

    /// An error from the ELF/DWARF layer.
    #[error(transparent)]
    Dwarf(#[from] chronos_dwarf::DwarfError),

    /// An operation required the inferior to be stopped, but it was not.
    #[error("inferior is not stopped (state: {0})")]
    NotStopped(&'static str),

    /// An operation required a running inferior, but it had already exited.
    #[error("inferior has already exited")]
    Exited,

    /// A breakpoint was requested at an address already holding one.
    #[error("breakpoint already exists at {0}")]
    DuplicateBreakpoint(VirtAddr),

    /// A referenced breakpoint id does not exist.
    #[error("no breakpoint with id {0}")]
    NoSuchBreakpoint(u32),

    /// The wait loop observed an unexpected or unrecoverable state.
    #[error("unexpected inferior state: {0}")]
    Unexpected(String),
}

/// Convenience alias for results from this crate.
pub type Result<T> = std::result::Result<T, CoreError>;

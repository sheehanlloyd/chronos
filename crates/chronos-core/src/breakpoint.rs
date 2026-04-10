//! Software breakpoint bookkeeping.
//!
//! A breakpoint records the original instruction word it displaced so it can be
//! removed, plus its address in both spaces for reporting. Insertion and removal
//! themselves go through [`chronos_ptrace::Tracee::write_code`], the cache-coherent
//! `PTRACE_POKETEXT` path — writing a `BRK` any other way would leave the CPU
//! executing the stale original from the instruction cache (spike 3).

use chronos_arch::{InstructionWord, ModuleAddr, VirtAddr};

/// A stable identifier for a breakpoint, shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BreakpointId(pub u32);

impl std::fmt::Display for BreakpointId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A software breakpoint.
#[derive(Clone, Debug)]
pub struct Breakpoint {
    /// Stable id.
    pub id: BreakpointId,
    /// Address in the running process.
    pub virt: VirtAddr,
    /// Address relative to the module link base, for reporting and re-resolution.
    pub module: ModuleAddr,
    /// The original instruction word displaced by the `BRK`.
    pub original: InstructionWord,
    /// Whether the `BRK` is currently written into the target.
    pub inserted: bool,
    /// Whether the breakpoint is enabled (a disabled breakpoint is never inserted).
    pub enabled: bool,
    /// Number of times this breakpoint has been hit.
    pub hits: u64,
    /// Optional source location, filled in when set from a `file:line`.
    pub location: Option<SourceLocation>,
}

/// A resolved source location for a breakpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLocation {
    /// Source file name.
    pub file: String,
    /// 1-based line number.
    pub line: u64,
}

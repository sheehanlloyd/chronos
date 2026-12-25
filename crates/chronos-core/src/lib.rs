//! The Chronos debugger core: the inferior process model, software breakpoints,
//! stepping, stop classification, unwinding and expression evaluation.
//!
//! # Responsibilities
//! - Own a launched target and its address translator ([`Inferior`]).
//! - Insert and remove software breakpoints and implement the AArch64 step-over
//!   sequence ([`inferior`]).
//! - Classify each stop into a semantic [`StopReason`] using `siginfo`.
//!
//! # Invariants
//! - The PC at a breakpoint stop equals the breakpoint address; no off-by-four
//!   adjustment is ever applied (AArch64 does not advance past a `BRK`).
//! - All memory and register access is delegated to `chronos-ptrace`; this crate
//!   contains no `unsafe`.

#![warn(missing_docs)]

pub mod breakpoint;
pub mod dwarfexpr;
pub mod error;
pub mod expr;
pub mod inferior;
pub mod step;
pub mod stop;
pub mod unwind;
pub mod vars;

pub use breakpoint::{Breakpoint, BreakpointId, SourceLocation};
pub use error::{CoreError, Result};
pub use inferior::{classify_stop, step_tracee, Inferior, StackFrame};
pub use step::{is_svc_step_stop, take_pending_step_trap, PendingTrap, Stepped};
pub use stop::{classify_sigtrap, StopReason, TrapKind};

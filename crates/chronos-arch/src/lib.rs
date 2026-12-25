//! AArch64 architecture primitives for Chronos: the register model, address
//! newtypes, instruction encodings, and instruction-word patching.
//!
//! This crate is deliberately free of any process or `ptrace` dependency. Every
//! piece of AArch64-specific reasoning that can be expressed and tested without a
//! live inferior lives here, so that the architecture logic is reviewable in one
//! place and unit-testable in isolation. `chronos-ptrace` builds on these types
//! to talk to a real process.
//!
//! # Invariants
//! - All AArch64 instructions are exactly 4 bytes and 4-byte aligned. Every
//!   function in this crate that deals in instructions assumes and preserves this.
//! - [`ModuleAddr`] and [`VirtAddr`] are distinct types on purpose: mixing a
//!   link-relative address with a runtime virtual address is the single most
//!   common silent bug in a PIE-aware debugger, so the compiler is made to catch it.
//! - The [`UserRegs`] layout mirrors the kernel's `user_regs_struct` for
//!   `NT_PRSTATUS` exactly (272 bytes); see [`regs`].
#![warn(missing_docs)]

// A broken binary on the wrong platform is worse than a clear build failure.
// The check is on both the architecture and the operating system: macOS on
// Apple Silicon is AArch64 too, but has no Linux ptrace.
#[cfg(not(all(target_arch = "aarch64", target_os = "linux")))]
compile_error!(
    "Chronos needs Linux on AArch64 (ARM64) and cannot be built for this target; macOS on \
     Apple Silicon is not supported directly, so build and run Chronos inside a Linux ARM64 \
     virtual machine (see the Linux ARM64 VM section of README.md)."
);

pub mod addr;
pub mod encoding;
pub mod insn;
pub mod regs;

pub use addr::{ModuleAddr, Pid, VirtAddr};
pub use encoding::{TimerReg, BRK_WORD, SVC_WORD};
pub use insn::{InstructionWord, WordHalf};
pub use regs::{Pstate, UserRegs};

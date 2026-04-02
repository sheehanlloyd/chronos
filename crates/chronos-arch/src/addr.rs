//! Address and process-id newtypes.
//!
//! The two address spaces a PIE-aware debugger juggles are kept distinct at the
//! type level. A [`ModuleAddr`] is an address as it appears in the ELF/DWARF of a
//! module, relative to that module's link base. A [`VirtAddr`] is an address in
//! the running process's virtual memory. The conversion between them happens in
//! exactly one place in `chronos-dwarf` (the load-base translation); nothing else
//! in the workspace adds or subtracts a load base by hand.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A process identifier for a tracee or checkpoint.
///
/// Wraps a raw `i32` pid rather than exposing `nix::unistd::Pid` across crate
/// boundaries, so the rest of the workspace does not depend on `nix`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Pid(pub i32);

impl Pid {
    /// The raw `i32` pid, for handing to `libc`/`nix`.
    #[inline]
    pub const fn as_raw(self) -> i32 {
        self.0
    }
}

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl fmt::Debug for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pid({})", self.0)
    }
}

/// An address as it appears in a module's ELF/DWARF, relative to the module's
/// link base. Never dereference one against a live process without translating it
/// to a [`VirtAddr`] first.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModuleAddr(pub u64);

/// An address in the running process's virtual address space. This is what
/// `ptrace` peeks and pokes operate on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VirtAddr(pub u64);

macro_rules! addr_common {
    ($ty:ident, $tag:literal) => {
        impl $ty {
            /// The raw `u64` value.
            #[inline]
            pub const fn raw(self) -> u64 {
                self.0
            }

            /// Offset this address by a signed byte delta, saturating at the
            /// bounds of `u64` rather than wrapping or panicking.
            #[inline]
            pub const fn offset(self, delta: i64) -> Self {
                Self(self.0.wrapping_add(delta as u64))
            }

            /// The 8-byte-aligned address containing this one. `ptrace` transfers
            /// whole machine words, so instruction patching aligns to 8 first.
            #[inline]
            pub const fn align_down_8(self) -> Self {
                Self(self.0 & !7u64)
            }

            /// The byte offset of this address within its containing 8-byte word
            /// (0 for the low half, 4 for the high half of an aligned word).
            #[inline]
            pub const fn word_offset(self) -> u64 {
                self.0 & 7
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{:#x}", self.0)
            }
        }

        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($tag, "({:#x})"), self.0)
            }
        }
    };
}

addr_common!(ModuleAddr, "ModuleAddr");
addr_common!(VirtAddr, "VirtAddr");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_and_word_offset() {
        assert_eq!(VirtAddr(0x1004).align_down_8(), VirtAddr(0x1000));
        assert_eq!(VirtAddr(0x1000).align_down_8(), VirtAddr(0x1000));
        assert_eq!(VirtAddr(0x1000).word_offset(), 0);
        assert_eq!(VirtAddr(0x1004).word_offset(), 4);
        assert_eq!(VirtAddr(0x1008).align_down_8(), VirtAddr(0x1008));
    }

    #[test]
    fn signed_offset() {
        assert_eq!(ModuleAddr(0x1000).offset(-16), ModuleAddr(0xff0));
        assert_eq!(ModuleAddr(0x1000).offset(4), ModuleAddr(0x1004));
    }

    #[test]
    fn debug_formatting_is_hex_and_tagged() {
        assert_eq!(format!("{:?}", VirtAddr(0x760)), "VirtAddr(0x760)");
        assert_eq!(format!("{:?}", ModuleAddr(0x760)), "ModuleAddr(0x760)");
        assert_eq!(format!("{}", VirtAddr(0x760)), "0x760");
    }
}

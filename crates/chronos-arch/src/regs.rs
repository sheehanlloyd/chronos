//! The AArch64 user register model.
//!
//! [`UserRegs`] mirrors the kernel's `struct user_regs_struct` for the
//! `NT_PRSTATUS` regset exactly. `PTRACE_GETREGS`/`SETREGS` do not exist on
//! AArch64; registers are transferred with `PTRACE_GETREGSET`/`SETREGSET` and an
//! `iovec` pointing at a value of this type. The layout and size (272 bytes) were
//! confirmed empirically (see `docs/SPIKES.md`, spike 1).

use serde::{Deserialize, Serialize};

/// Number of general-purpose registers x0..x30.
pub const NUM_GPR: usize = 31;

/// The register file as the kernel lays it out for `NT_PRSTATUS`.
///
/// `regs[0..=30]` are x0..x30 (x29 = frame pointer, x30 = link register). Unlike
/// x86-64 there is no separate instruction-pointer register outside this struct:
/// [`UserRegs::pc`] is the program counter and it is directly writable.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct UserRegs {
    /// x0..x30.
    pub regs: [u64; NUM_GPR],
    /// Stack pointer.
    pub sp: u64,
    /// Program counter. Directly writable via `SETREGSET`.
    pub pc: u64,
    /// Processor state (condition flags and mode bits).
    pub pstate: u64,
}

// Compile-time proof the layout is exactly what the kernel expects. A short
// transfer (see chronos-ptrace) is treated as a hard error precisely because a
// wrong size here would silently corrupt every register read.
const _: () = assert!(std::mem::size_of::<UserRegs>() == 272);

impl Default for UserRegs {
    fn default() -> Self {
        Self {
            regs: [0; NUM_GPR],
            sp: 0,
            pc: 0,
            pstate: 0,
        }
    }
}

impl UserRegs {
    /// Read general-purpose register `x{n}` for `n` in `0..=30`. Returns `None`
    /// for an out-of-range index rather than panicking.
    #[inline]
    pub fn x(&self, n: usize) -> Option<u64> {
        self.regs.get(n).copied()
    }

    /// Set general-purpose register `x{n}`; returns `false` if `n` is out of range.
    #[inline]
    pub fn set_x(&mut self, n: usize, value: u64) -> bool {
        match self.regs.get_mut(n) {
            Some(slot) => {
                *slot = value;
                true
            }
            None => false,
        }
    }

    /// Frame pointer (x29).
    #[inline]
    pub fn fp(&self) -> u64 {
        self.regs[29]
    }

    /// Link register / return address (x30).
    #[inline]
    pub fn lr(&self) -> u64 {
        self.regs[30]
    }

    /// Syscall number register (x8) at a syscall-entry stop.
    #[inline]
    pub fn syscall_nr(&self) -> u64 {
        self.regs[8]
    }

    /// Syscall arguments, from x0..x5 in order.
    #[inline]
    pub fn syscall_args(&self) -> [u64; 6] {
        [
            self.regs[0],
            self.regs[1],
            self.regs[2],
            self.regs[3],
            self.regs[4],
            self.regs[5],
        ]
    }

    /// Syscall return value register (x0) at a syscall-exit stop.
    #[inline]
    pub fn ret(&self) -> u64 {
        self.regs[0]
    }

    /// The decoded processor-state flags.
    #[inline]
    pub fn flags(&self) -> Pstate {
        Pstate(self.pstate)
    }
}

/// Decoded AArch64 `PSTATE`. Only the fields Chronos surfaces are named; the raw
/// value is retained for exact display.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Pstate(pub u64);

impl Pstate {
    /// Negative condition flag (bit 31).
    pub fn n(self) -> bool {
        self.0 & (1 << 31) != 0
    }
    /// Zero condition flag (bit 30).
    pub fn z(self) -> bool {
        self.0 & (1 << 30) != 0
    }
    /// Carry condition flag (bit 29).
    pub fn c(self) -> bool {
        self.0 & (1 << 29) != 0
    }
    /// Overflow condition flag (bit 28).
    pub fn v(self) -> bool {
        self.0 & (1 << 28) != 0
    }
    /// Single-step bit SS (bit 21).
    pub fn ss(self) -> bool {
        self.0 & (1 << 21) != 0
    }
    /// Debug mask D (bit 9).
    pub fn d(self) -> bool {
        self.0 & (1 << 9) != 0
    }
    /// SError mask A (bit 8).
    pub fn a(self) -> bool {
        self.0 & (1 << 8) != 0
    }
    /// IRQ mask I (bit 7).
    pub fn i(self) -> bool {
        self.0 & (1 << 7) != 0
    }
    /// FIQ mask F (bit 6).
    pub fn f(self) -> bool {
        self.0 & (1 << 6) != 0
    }

    /// Render the condition flags compactly, e.g. `[ N Z C V ]` with only the set
    /// flags shown, matching the style debuggers use for a status line.
    pub fn nzcv_string(self) -> String {
        let mut s = String::from("[");
        for (name, set) in [
            ("N", self.n()),
            ("Z", self.z()),
            ("C", self.c()),
            ("V", self.v()),
        ] {
            if set {
                s.push(' ');
                s.push_str(name);
            }
        }
        s.push_str(" ]");
        s
    }
}

impl std::fmt::Debug for Pstate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pstate({:#010x} {})", self.0, self.nzcv_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_272_bytes() {
        assert_eq!(std::mem::size_of::<UserRegs>(), 272);
        assert_eq!(std::mem::align_of::<u64>(), 8);
    }

    #[test]
    fn named_registers_alias_the_right_slots() {
        let mut r = UserRegs::default();
        r.regs[29] = 0xf9;
        r.regs[30] = 0x1a;
        r.regs[8] = 220;
        r.regs[0] = 42;
        assert_eq!(r.fp(), 0xf9);
        assert_eq!(r.lr(), 0x1a);
        assert_eq!(r.syscall_nr(), 220);
        assert_eq!(r.ret(), 42);
        assert!(r.set_x(5, 7));
        assert_eq!(r.x(5), Some(7));
        assert_eq!(r.x(31), None);
        assert!(!r.set_x(31, 1));
    }

    #[test]
    fn pstate_flags_observed_value() {
        // 0x60000000 was observed at a SIGSTOP in spike 1: Z and C set, N and V clear.
        let p = Pstate(0x60000000);
        assert!(!p.n() && p.z() && p.c() && !p.v());
        assert_eq!(p.nzcv_string(), "[ Z C ]");
        let all = Pstate(0xf000_0000);
        assert_eq!(all.nzcv_string(), "[ N Z C V ]");
    }
}

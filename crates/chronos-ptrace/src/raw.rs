//! The raw `ptrace` boundary. Every `unsafe` interaction with the kernel's ptrace
//! syscall funnels through [`ptrace_raw`], which clears `errno`, performs the
//! request, traces it, and turns a failure into a [`PtraceError`]. Higher layers
//! build only on the safe wrappers above this.
//!
//! We call `libc::ptrace` directly rather than going through `nix` because the
//! AArch64 surface Chronos needs — `GETREGSET`/`SETREGSET` with `NT_PRSTATUS`, the
//! `NT_ARM_SYSTEM_CALL` regset for syscall cancellation, and `POKETEXT` for code
//! writes — is either not exposed or not uniform across `nix`'s versions. Keeping
//! the raw calls here confines all such `unsafe` to one small, audited module.

use crate::error::{PtraceError, Result};
use chronos_arch::{Pid, VirtAddr};
use std::io;

/// `NT_PRSTATUS` regset selector for the general-purpose register file.
pub const NT_PRSTATUS: libc::c_int = 1;
/// `NT_ARM_SYSTEM_CALL` regset selector. Writing `-1` to it at a syscall-entry
/// stop cancels the syscall — the AArch64 equivalent of rewriting `orig_rax`.
pub const NT_ARM_SYSTEM_CALL: libc::c_int = 0x404;

/// Perform one `ptrace` request.
///
/// Returns the raw `c_long` result on success. For PEEK requests, where `-1` is a
/// legitimate data value, correctness relies on clearing `errno` first and testing
/// it afterward, which this function does.
///
/// # Safety
/// `addr` and `data` must be valid for the specific `request`: for PEEK/POKE and
/// control requests they are integer-like operands; for GETREGSET/SETREGSET and
/// GETSIGINFO/GETEVENTMSG, `data` must point at a live, correctly-sized, and
/// (for the "get" side) writable buffer. Each caller documents which it passes.
unsafe fn ptrace_raw(
    op: &'static str,
    request: libc::c_uint,
    pid: Pid,
    addr: *mut libc::c_void,
    data: *mut libc::c_void,
) -> Result<libc::c_long> {
    // SAFETY: clearing errno is required to disambiguate a genuine -1 result of a
    // PEEK from an error return; __errno_location always returns a valid pointer.
    unsafe { *libc::__errno_location() = 0 };
    // SAFETY: ptrace is variadic; the (request, pid, addr, data) argument shape is
    // the documented Linux calling convention for every request Chronos issues.
    // The safety of `addr`/`data` for this particular request is the caller's
    // documented obligation (see the function's Safety section).
    let ret = unsafe { libc::ptrace(request, pid.as_raw(), addr, data) };
    let errno = io::Error::last_os_error();
    let raw_errno = errno.raw_os_error().unwrap_or(0);
    let failed = ret == -1 && raw_errno != 0;
    tracing::debug!(
        target: "chronos::ptrace",
        op,
        pid = pid.as_raw(),
        addr = ?addr,
        ret,
        errno = raw_errno,
        "ptrace request"
    );
    if failed {
        let addr_nt = if addr.is_null() {
            None
        } else {
            Some(VirtAddr(addr as u64))
        };
        return Err(PtraceError::Ptrace {
            op,
            pid,
            addr: addr_nt,
            source: errno,
        });
    }
    Ok(ret)
}

/// A control request with no meaningful address, optionally delivering a signal
/// (0 for none): `CONT`, `SINGLESTEP`, `SYSCALL`, `KILL`.
pub fn control(
    op: &'static str,
    request: libc::c_uint,
    pid: Pid,
    signal: libc::c_int,
) -> Result<()> {
    // SAFETY: control requests take integer operands, not pointers; addr is unused
    // (null) and data carries the signal number by value.
    unsafe {
        ptrace_raw(
            op,
            request,
            pid,
            std::ptr::null_mut(),
            signal as *mut libc::c_void,
        )
    }?;
    Ok(())
}

/// `PTRACE_TRACEME`, issued by the child before `exec`.
///
/// # Safety
/// Must be called in the freshly forked child, between `fork` and `exec`, where
/// only async-signal-safe operations are permitted.
pub unsafe fn traceme() -> libc::c_long {
    // SAFETY: TRACEME takes no address/data operands; caller guarantees the
    // post-fork context.
    unsafe {
        libc::ptrace(
            libc::PTRACE_TRACEME,
            0,
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        )
    }
}

/// `PTRACE_SETOPTIONS`.
pub fn set_options(pid: Pid, options: libc::c_int) -> Result<()> {
    // SAFETY: SETOPTIONS carries the option bitmask by value in `data`; addr unused.
    unsafe {
        ptrace_raw(
            "PTRACE_SETOPTIONS",
            libc::PTRACE_SETOPTIONS as libc::c_uint,
            pid,
            std::ptr::null_mut(),
            options as *mut libc::c_void,
        )
    }?;
    Ok(())
}

/// `PTRACE_PEEKTEXT`/`PEEKDATA` (identical on Linux): read one aligned word.
pub fn peek(pid: Pid, addr: VirtAddr) -> Result<u64> {
    // SAFETY: PEEK takes the target address in `addr` and no `data` buffer; the
    // returned word is the value. errno disambiguation happens in ptrace_raw.
    let v = unsafe {
        ptrace_raw(
            "PTRACE_PEEKTEXT",
            libc::PTRACE_PEEKTEXT as libc::c_uint,
            pid,
            addr.raw() as *mut libc::c_void,
            std::ptr::null_mut(),
        )
    }?;
    Ok(v as u64)
}

/// `PTRACE_POKETEXT`: write one aligned word to the text segment. This is the only
/// correct path for code writes on AArch64 (I-cache maintenance); see `write_code`.
pub fn poke(pid: Pid, addr: VirtAddr, word: u64) -> Result<()> {
    // SAFETY: POKE takes the address in `addr` and the word by value in `data`.
    unsafe {
        ptrace_raw(
            "PTRACE_POKETEXT",
            libc::PTRACE_POKETEXT as libc::c_uint,
            pid,
            addr.raw() as *mut libc::c_void,
            word as *mut libc::c_void,
        )
    }?;
    Ok(())
}

/// Transfer a register set to/from a caller-provided buffer via an `iovec`.
///
/// `get` selects direction. Returns the number of bytes the kernel reports moving
/// (from `iov_len` after the call), which callers must check against the struct
/// size — a short transfer means the layout is wrong.
///
/// # Safety
/// `buf` must point at `len` writable (for get) or readable (for set) bytes.
pub unsafe fn regset(
    op: &'static str,
    get: bool,
    pid: Pid,
    regset_kind: libc::c_int,
    buf: *mut u8,
    len: usize,
) -> Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buf as *mut libc::c_void,
        iov_len: len,
    };
    let request = if get {
        libc::PTRACE_GETREGSET
    } else {
        libc::PTRACE_SETREGSET
    } as libc::c_uint;
    // SAFETY: addr carries the regset selector by value (Linux convention); data
    // points at a live iovec whose base/len the caller has guaranteed valid.
    unsafe {
        ptrace_raw(
            op,
            request,
            pid,
            regset_kind as *mut libc::c_void,
            &mut iov as *mut libc::iovec as *mut libc::c_void,
        )
    }?;
    Ok(iov.iov_len)
}

/// `PTRACE_GETSIGINFO`: fetch the `siginfo_t` for the current stop.
pub fn get_siginfo(pid: Pid) -> Result<libc::siginfo_t> {
    let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: GETSIGINFO writes a siginfo_t through `data`; `si` is a live, owned,
    // correctly-sized, zero-initialised buffer.
    unsafe {
        ptrace_raw(
            "PTRACE_GETSIGINFO",
            libc::PTRACE_GETSIGINFO as libc::c_uint,
            pid,
            std::ptr::null_mut(),
            &mut si as *mut libc::siginfo_t as *mut libc::c_void,
        )
    }?;
    Ok(si)
}

/// `PTRACE_GETEVENTMSG`: fetch the message associated with a ptrace event (e.g.
/// the new child's pid at a fork/clone event).
pub fn get_eventmsg(pid: Pid) -> Result<u64> {
    let mut msg: libc::c_ulong = 0;
    // SAFETY: GETEVENTMSG writes an unsigned long through `data`; `msg` is a live,
    // owned buffer of the right type.
    unsafe {
        ptrace_raw(
            "PTRACE_GETEVENTMSG",
            libc::PTRACE_GETEVENTMSG as libc::c_uint,
            pid,
            std::ptr::null_mut(),
            &mut msg as *mut libc::c_ulong as *mut libc::c_void,
        )
    }?;
    Ok(msg as u64)
}

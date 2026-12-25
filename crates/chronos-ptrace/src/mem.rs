//! Tracee memory access.
//!
//! Data reads and writes go through `process_vm_readv`/`writev` for speed, with a
//! `PTRACE_PEEKDATA` word-at-a-time fallback for reads when the bulk path fails.
//! Code writes are different and deliberately separated: on AArch64 the
//! instruction and data caches are not coherent, and `process_vm_writev` performs
//! no I-cache maintenance, so a breakpoint written that way can be visible in
//! memory yet never trap. `write_code` therefore uses `PTRACE_POKETEXT`, whose
//! kernel path does the maintenance. The two are distinct functions on purpose so
//! the distinction cannot be lost.

use crate::error::{PtraceError, Result};
use crate::raw;
use chronos_arch::insn::{self, WordHalf};
use chronos_arch::{InstructionWord, Pid, VirtAddr};
use std::io;

/// Read `len` bytes from the tracee starting at `addr`.
///
/// Tries `process_vm_readv` first; on any failure (which includes crossing an
/// unreadable page boundary) it falls back to reading aligned words with
/// `PTRACE_PEEKDATA`, which succeeds page-by-page and gives a precise error.
pub fn read_mem(pid: Pid, addr: VirtAddr, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    if len == 0 {
        return Ok(buf);
    }
    let local = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: len,
    };
    let remote = libc::iovec {
        iov_base: addr.raw() as *mut libc::c_void,
        iov_len: len,
    };
    // SAFETY: both iovecs describe live buffers — `buf` is owned and `len` long,
    // and the remote descriptor is passed by value; process_vm_readv only reads
    // the descriptors and writes into `buf`.
    let n = unsafe { libc::process_vm_readv(pid.as_raw(), &local, 1, &remote, 1, 0) };
    if n == len as isize {
        return Ok(buf);
    }
    // Fall back to PEEKDATA for the whole range: robust across the cases where the
    // bulk call short-transfers or fails outright.
    read_mem_peek(pid, addr, len)
}

/// Word-at-a-time read via `PTRACE_PEEKDATA`. Reads the aligned words spanning the
/// requested range and copies out the requested slice.
fn read_mem_peek(pid: Pid, addr: VirtAddr, len: usize) -> Result<Vec<u8>> {
    let start = addr.raw();
    // A range that runs past the top of the address space, or whose last word
    // would, cannot be read.
    let aligned_end = start
        .checked_add(len as u64)
        .and_then(|end| end.checked_add(7))
        .map(|end| end & !7)
        .ok_or(PtraceError::ShortMemTransfer {
            pid,
            addr,
            got: 0,
            want: len,
        })?;
    let aligned_start = start & !7;
    let mut bytes = Vec::with_capacity((aligned_end - aligned_start) as usize);
    let mut a = aligned_start;
    while a < aligned_end {
        let word = raw::peek(pid, VirtAddr(a))?;
        bytes.extend_from_slice(&word.to_ne_bytes());
        a += 8;
    }
    let offset = (start - aligned_start) as usize;
    Ok(bytes[offset..offset + len].to_vec())
}

/// Write `data` into the tracee's memory at `addr`. For data pages only; never use
/// this for instructions (see [`write_code`]).
pub fn write_data(pid: Pid, addr: VirtAddr, data: &[u8]) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let local = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let remote = libc::iovec {
        iov_base: addr.raw() as *mut libc::c_void,
        iov_len: data.len(),
    };
    // SAFETY: `local` describes the caller's `data` slice (read-only to the
    // kernel); `remote` is passed by value; process_vm_writev writes into the
    // tracee, not into our address space.
    let n = unsafe { libc::process_vm_writev(pid.as_raw(), &local, 1, &remote, 1, 0) };
    if n == data.len() as isize {
        return Ok(());
    }
    if n < 0 {
        // Fall back to POKEDATA word-by-word for the aligned case; if that also
        // fails the error propagates with context.
        return write_data_poke(pid, addr, data);
    }
    Err(PtraceError::ShortMemTransfer {
        pid,
        addr,
        got: n.max(0) as usize,
        want: data.len(),
    })
}

/// Word-at-a-time data write via peek/modify/poke, used when the bulk path fails.
fn write_data_poke(pid: Pid, addr: VirtAddr, data: &[u8]) -> Result<()> {
    let mut off = 0usize;
    while off < data.len() {
        let cur = VirtAddr(addr.raw() + off as u64);
        let aligned = cur.align_down_8();
        let mut word = raw::peek(pid, aligned)?.to_ne_bytes();
        let within = (cur.raw() - aligned.raw()) as usize;
        let n = (8 - within).min(data.len() - off);
        word[within..within + n].copy_from_slice(&data[off..off + n]);
        raw::poke(pid, aligned, u64::from_ne_bytes(word))?;
        off += n;
    }
    Ok(())
}

/// Read the single 4-byte instruction word at `addr` (which must be 4-byte
/// aligned). Returns the current instruction, e.g. to save the original before
/// inserting a breakpoint.
pub fn read_instruction(pid: Pid, addr: VirtAddr) -> Result<InstructionWord> {
    let half = word_half(pid, addr)?;
    let word = raw::peek(pid, addr.align_down_8())?;
    Ok(insn::extract(word, half))
}

/// Write a single 4-byte instruction word at `addr` using `PTRACE_POKETEXT`, the
/// only cache-coherent code-write path on AArch64. Performs the read-modify-write
/// of the containing aligned 8-byte word so the neighbouring instruction is
/// preserved.
pub fn write_code(pid: Pid, addr: VirtAddr, new: InstructionWord) -> Result<()> {
    let half = word_half(pid, addr)?;
    let aligned = addr.align_down_8();
    let word = raw::peek(pid, aligned)?;
    let patched = insn::patch(word, half, new);
    raw::poke(pid, aligned, patched)
}

/// Resolve which half of its aligned word `addr` occupies, rejecting a misaligned
/// instruction address as an error rather than silently mis-patching.
fn word_half(pid: Pid, addr: VirtAddr) -> Result<WordHalf> {
    WordHalf::from_word_offset(addr.word_offset()).ok_or_else(|| PtraceError::Ptrace {
        op: "instruction-alignment",
        pid,
        addr: Some(addr),
        source: io::Error::from_raw_os_error(libc::EINVAL),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_past_the_top_of_the_address_space_is_an_error() {
        // Rejected before any ptrace request, so no process is needed.
        for (addr, len) in [(u64::MAX - 6, 8usize), (u64::MAX, 1), (u64::MAX - 3, 8)] {
            assert!(matches!(
                read_mem_peek(Pid(1), VirtAddr(addr), len),
                Err(PtraceError::ShortMemTransfer { got: 0, .. })
            ));
        }
    }
}

# Phase 0 spikes — empirical results

**Historical record.** These are the notes of one-off experiments made before
the debugger was written, on the development machine of the time. The spike
programs are not in the repository and the experiments are not repeated by the
test suite or CI. "Confirms SPEC" refers to the original design document
(`SPEC.md`). Two conclusions below did not carry through to what ships:
spike 6 (file offsets can be restored) and spike 7 (the vDSO can be patched)
describe mechanisms that were shown possible and are **not implemented**;
targets that need them are refused or unsupported. See `docs/STATUS.md`.

Facts Chronos relies on were checked against this kernel before the debugger
itself was written. Early checks were small throwaway C programs; the gimli
CFA and crate-API checks were a short Rust probe whose results are folded into
`docs/AARCH64.md` and `docs/ARCHITECTURE.md`.

Platform: `Linux aarch64`, kernel 6.8.0, glibc, gcc.

## Spike 1 — Register access (NT_PRSTATUS)  ✓ confirms SPEC
```
sizeof(struct user_regs_struct) = 272
GETREGSET ret=0 iov_len_after=272
GETREGSET(oversized 512) ret=0 iov_len_after=272      # kernel clamps to what it wrote
SETREGSET(pc+=8) ret=0 ; pc readback matches = YES     # PC directly writable, round-trips
```
Layout `regs[31] + sp + pc + pstate` = 272 bytes is exact. The kernel writes the true
transferred length back into `iov_len`, so a short transfer is a hard error signal.
`pstate` observed `0x60000000` at a SIGSTOP.

## Spike 2 — Breakpoint semantics (BRK #0)  ✓ confirms SPEC
```
BRK word 0xD4200000 patched at target_fn
stop signal=5 (SIGTRAP) ; si_code=1 (TRAP_BRKPT)
pc == brk_addr  ->  PC POINTS AT THE BRK (no advance)
after restore+cont: exit code 7 (normal)
```
`si_code == TRAP_BRKPT (1)`, and **the PC is not advanced** — it points at the BRK.
No x86-style rewind. `si_addr` also equals the BRK address.

## Spike 3 — I-cache coherency  ✓ design confirmed, ⚠ one surprise
```
A0 process_vm_writev -> r-x text : ret=-1 errno=14 (EFAULT)   # cannot write code pages at all
A  process_vm_writev -> rwx text : write VISIBLE in memory, and it TRAPPED
B  PTRACE_POKETEXT   -> r-x text : TRAPPED reliably
```
Two facts matter for the design and both point the same way:
1. `process_vm_writev` **cannot even write** a normal r-x text page — it returns EFAULT.
   So it is unusable for breakpoints regardless of cache behaviour.
2. `PTRACE_POKETEXT` traps reliably. This is the code-write path Chronos uses.

**Surprise vs SPEC:** SPEC predicts that a `process_vm_writev` code write succeeds in
memory but the CPU keeps executing the stale I-cache copy (silent no-trap). On *this*
kernel/CPU, after forcing the page to rwx via the child's own `mprotect`, the write was
visible **and it trapped**. The predicted silent staleness did not reproduce in this
test — possibly because the single warm-up call did not keep the line resident, or this
core performs the maintenance. This does **not** change the design: the type-level
`write_code()` (POKETEXT) vs `write_data()` distinction stays, because (a) POKETEXT is
the only path that works on real r-x pages, and (b) relying on I-cache behaviour that
varies by core would itself be the bug. Documented honestly in `docs/AARCH64.md`.

## Spike 4 — Syscall cancellation (NT_ARM_SYSTEM_CALL)  ✓ confirms SPEC — highest-risk item
```
entry stop: x8=64 (SYS_write) x0=1 x2=6  -> write NT_ARM_SYSTEM_CALL = -1
SETREGSET NT_ARM_SYSTEM_CALL ret=0
exit stop: x0=1 (kernel left original x0; NOT -ENOSYS here) -> we overwrite x0=6
pipe: NO OUTPUT  -> cancellation worked
child: write returned 6 (our faked value)
```
Writing `-1` to the `NT_ARM_SYSTEM_CALL` regset (value `0x404`) at the **entry** stop
cancels the syscall. **No bytes reached the pipe.** The replay engine is viable.
Note: at the exit stop the cancelled call left `x0` = the original first argument (1),
not `-ENOSYS`; either way we overwrite `x0` with the recorded return, so it is moot.

## Spike 5 — Checkpoint via clone injection  ✓ confirms SPEC
```
patched SVC #0 (0xD4000001) at PC; x8=220 (clone) x0=17 (SIGCHLD) x1..x4=0
single-step -> PTRACE_EVENT_FORK, new child pid=8648
after step: x0 == 8648 == event pid  -> clone injection WORKED
snapshot: waitpid returns it stopped, signal 19 (SIGSTOP), /proc state 't' (traced)
restored regs + instruction word -> tracee exits 42 (normal)
```
`x1=0` (null stack) gives a COW copy sharing the parent's SP. With
`PTRACE_O_TRACEFORK` the snapshot auto-attaches and stays stopped — a usable checkpoint.
A negative `x0` would be an errno.

## Spike 6 — fd offset sharing across a checkpoint  ✓ confirms SPEC hazard + fix
```
tracee fd 3 pos=8 ; clone-injected snapshot pos=8
tracee reads 8 more -> snapshot fdinfo pos=16   -> OFFSETS ARE SHARED (the hazard)
injected lseek(fd,8,SEEK_SET) into snapshot -> pos=8  -> restore works
```
Confirms the shared open-file-description hazard exactly, and that reading
`/proc/<pid>/fdinfo/<fd>` + an injected `lseek` restores an isolated offset on the
snapshot. `SYS_lseek = 62` on arm64.

## Spike 7 — vDSO patching  ✓ WORKS (the item most likely to be intractable)
```
[vdso] at ...000-...1000 (one page, r-xp)
readelf on the dumped image: __kernel_clock_gettime @ value 0x7d0 (link base 0)
POKETEXT BRK at vdso_base + 0x7d0 -> ret=0
child clock_gettime() -> TRAPPED at that address, si_code=1, pc matches
```
The AArch64 vDSO **can** be patched with a BRK and glibc's `clock_gettime` really does
enter the patched symbol, so it traps under ptrace. Symbol values are offsets from the
vDSO mapping base. This means vDSO clock nondeterminism can be handled by trapping rather
than by refusing to record — the SPEC's preferred outcome.

## Spike 8 — MRS generic-timer encodings  ✓ confirms SPEC, all 18 checked
Assembled `mrs xN, {cntvct,cntpct,cntfrq}_el0` for N ∈ {0,1,2,5,15,30} and compared to
the formulas. Every one matched:
```
cntfrq_el0 -> 0xD53BE000 | N
cntpct_el0 -> 0xD53BE020 | N
cntvct_el0 -> 0xD53BE040 | N
```
e.g. `mrs x30, cntvct_el0 = 0xd53be05e`, `mrs x15, cntpct_el0 = 0xd53be02f`. The
destination register is the low 5 bits; all 32 are therefore covered by the same mask.

## Summary

All eight local spikes matched the AArch64 assumptions in `SPEC.md`. The one
surprise (spike 3: I-cache staleness not reproducing as expected) is documented
and does not change the design, which already routes code writes through
`PTRACE_POKETEXT`. The two highest-risk items — syscall cancellation (spike 4)
and vDSO patching (spike 7) — both worked on this kernel as experiments. Neither
is used by the shipped replay engine.

# AArch64 architecture notes

The facts here were checked during the original development on one machine
(Linux `aarch64`, kernel 6.8, glibc, gcc) — by running `ptrace` against a live child
(the spikes in `docs/SPIKES.md`) or by assembling instructions and reading the
encoding back with `objdump`. Where the machine disagreed with an assumption, the
machine wins and the discrepancy is recorded. The spikes were one-off experiments
and are not part of the test suite; the facts the code depends on (register layout
size, instruction encodings, breakpoint PC, step-over) are also covered by unit and
integration tests, whose runs are listed in `docs/EVIDENCE.md`. Other kernels have
not been tried.

## Register model and `NT_PRSTATUS`

`PTRACE_GETREGS`/`PTRACE_SETREGS` **do not exist** on AArch64. Registers are
transferred with `PTRACE_GETREGSET`/`SETREGSET` and a `struct iovec` pointing at a
`user_regs_struct`:

```c
struct user_regs_struct {
    __u64 regs[31];   /* x0 .. x30 */
    __u64 sp;
    __u64 pc;
    __u64 pstate;
};                    /* 272 bytes */
```

Chronos mirrors this exactly in `chronos_arch::UserRegs` with a compile-time
`assert!(size_of::<UserRegs>() == 272)`. Spike 1 confirmed: the kernel writes the
number of bytes actually transferred back into `iov_len`, and a request with an
oversized buffer (512) still comes back as 272. Chronos sets `iov_len` before each
call and treats a short transfer as a hard error (`ShortRegsetTransfer`), because a
wrong struct layout is otherwise silent register corruption.

Register conventions relied on throughout: x29 = frame pointer, x30 = link register
(return address), x8 = syscall number, x0–x5 = syscall arguments, x0 = syscall
return. There is no separate instruction pointer: `pc` is a field in the struct and
is **directly writable** via `SETREGSET`, which simplifies checkpoint restore and
counter emulation relative to x86.

`PSTATE`: NZCV are bits 31–28; Chronos also decodes SS (21), and the DAIF masks
D/A/I/F (9/8/7/6). At a `SIGSTOP` the observed value was `0x60000000` (Z and C set).

## Software breakpoints: `BRK`, and no PC rewind

The software breakpoint is `BRK #0`, encoding `0xD4200000`, stored little-endian as
`00 00 20 D4`. All instructions are exactly 4 bytes and 4-byte aligned, so a
breakpoint replaces one aligned instruction word — there is no variable-length or
straddling problem. `ptrace` transfers 8-byte words, so patching is a
read-modify-write of the containing aligned word: peek, replace the correct 4-byte
half, poke. `chronos_arch::insn` does this purely and is exhaustively unit-tested on
both halves.

**The PC does not advance past a trapping `BRK`.** Spike 2 confirmed it directly:
at the trap, `si_code == TRAP_BRKPT (1)`, `si_addr` equals the `BRK` address, and
`pc` equals the `BRK` address exactly. This is a significant difference from x86,
where `RIP` ends up one byte past `INT3` and must be rewound. **Chronos subtracts
nothing from the PC.** The step-over sequence is therefore: restore the original
word (via the code-write path), `PTRACE_SINGLESTEP`, wait, re-insert the `BRK`,
`PTRACE_CONT` — with no PC fixup. An integration test asserts the PC at a breakpoint
stop equals the breakpoint address exactly.

`SIGTRAP` disambiguation uses `si_code`: `TRAP_BRKPT (1)` = breakpoint,
`TRAP_TRACE (2)` = completed single-step, `TRAP_HWBKPT (4)` = hardware
breakpoint/watchpoint; syscall stops are `SIGTRAP | 0x80` (with `TRACESYSGOOD`); and
ptrace-event stops carry the event in bits [23:16] of the wait status. The x86
`SI_KERNEL` quirk was **not** observed; a `BRK` reports `TRAP_BRKPT`, as documented.

## Instruction-cache coherency: code writes go through `PTRACE_POKETEXT`

On AArch64 the instruction and data caches are not coherent, and this is a real
concern the kernel's ptrace write path handles but `process_vm_writev` does not.
Spike 3 established two facts that both point the same way:

1. `process_vm_writev` **cannot even write** a normal `r-x` text page — it returns
   `EFAULT`. So it is unusable for breakpoints regardless of caching.
2. `PTRACE_POKETEXT` writes code reliably and traps.

Chronos encodes this as a type-level distinction: `write_data` (bulk, via
`process_vm_writev`) versus `write_code` (via `PTRACE_POKETEXT`), documented so it
cannot be gotten wrong. **Surprise, recorded honestly:** the SPEC predicts that a
`process_vm_writev` code write succeeds in memory but the CPU keeps executing the
stale I-cache copy (a silent no-trap). On this core, after the child `mprotect`ed
its text page to `rwx`, the write was visible *and it trapped* — the predicted
silent staleness did not reproduce. This does not change the design (POKETEXT is the
only path that works on real `r-x` pages, and relying on core-specific cache
behaviour would itself be the bug), but it is the kind of machine-versus-document
disagreement worth writing down.

## Syscall cancellation: `NT_ARM_SYSTEM_CALL`

Changing a syscall number on AArch64 is **not** done by writing `x8` at the entry
stop — the kernel has already latched the number by then. It is done with
`PTRACE_SETREGSET` on the `NT_ARM_SYSTEM_CALL` regset (value `0x404`), which takes a
single `int`; writing `-1` cancels the syscall. Spike 4 confirmed a cancelled
`write(1, "HELLO!", 6)` produced no output, and that at the exit stop the kernel left
`x0` at the original first argument (not `-ENOSYS`) — either way Chronos overwrites
`x0` with the intended return. This is the mechanism a nullifying replay would use.
Chronos's replay does not use it: it re-executes every system call, side effects
included (see `docs/REPLAY.md`). The primitive (`Tracee::cancel_syscall`) is present
and unused by the engine.

## Checkpoints: there is no `fork`, only `clone`

AArch64 has no `fork` syscall. Chronos snapshots the target by injecting a `clone`
into it: save registers and the instruction word at PC, patch `SVC #0`
(`0xD4000001`), set `x8 = 220` (`SYS_clone`), single-step, read the child pid from
`x0`, restore. Spike 5 confirmed the child is a usable copy-on-write snapshot that
`PTRACE_O_TRACECLONE`/`TRACEFORK` auto-attaches and leaves stopped. Three things
learned while building (see `docs/REPLAY.md`): the child must have its registers and
instruction word restored to the pre-injection snapshot (it otherwise starts at the
`clone` return with the injection's registers); the clone uses exit signal 0 so that
reaping replay processes does not send `SIGCHLD` to a checkpoint; and it uses
`CLONE_PARENT` so that every checkpoint is a direct child of the debugger, which can
then reap it completely.

## Generic-timer reads (`MRS`) — verified encodings

The generic timer registers are readable from userspace and cannot be trapped
per-process from userspace, so replay handles them explicitly. The encodings, with
the destination register in the low five bits, were verified by assembling
`mrs xN, <reg>` for N ∈ {0,1,2,5,15,30} and comparing (spike 8, all 18 matched):

| Register     | Encoding            |
|--------------|---------------------|
| `cntfrq_el0` | `0xD53BE000 \| N`   |
| `cntpct_el0` | `0xD53BE020 \| N`   |
| `cntvct_el0` | `0xD53BE040 \| N`   |

e.g. `mrs x30, cntvct_el0 = 0xD53BE05E`, `mrs x15, cntpct_el0 = 0xD53BE02F`.
`chronos_arch::encoding` encodes/decodes these and is unit-tested over all 32
destination registers.

## DWARF register numbering and CFI

For unwinding: x0–x30 are DWARF registers 0–30, SP is 31, PC is 32. The
return-address column is 30 (x30/LR); Chronos reads it from the CIE
(`fde.cie().return_address_register()`) rather than assuming. At `-O0` the CFA is a
register-plus-offset rule (`sp+N` or `x29+N`) and saved registers use `Offset(n)`
rules read from `[CFA + n]`. `DW_AT_frame_base` on a subprogram is
`DW_OP_call_frame_cfa`, so CFI must work before any local can be read — which is why
unwinding and variable inspection are the same milestone. This was validated live in
spike 9: at an instruction inside `recurse`, CFA = `sp + 48`, and reading the
parameter `n` via `DW_OP_fbreg` against the CFA returned the correct value.

Note that `DW_AT_encoding` is reported by gimli as an `Encoding(DwAte)` attribute
value (not a raw integer), and single-location expressions arrive as either
`Exprloc` or `Block` forms — both were found the hard way while building the DIE
index.

## Pointer authentication (PAC)

If a target is built with branch protection, return addresses carry PAC signature
bits in the high address bits and must be stripped before use. The examples are
compiled with `-mbranch-protection=none` so none are present, but the unwinder masks
return addresses to the low 48 bits defensively and records whether any high bit was
set (`pac_stripped` on each frame). `main`'s FDE also contains a
`DW_CFA_AARCH64_negate_ra_state` pseudo-op; gimli parses it and the unwinder
tolerates it.

## vDSO

The AArch64 vDSO exports `__kernel_clock_gettime` and friends, which run entirely in
userspace and internally read `cntvct_el0`. Spike 7 confirmed the vDSO page can be
patched with a `BRK` and that glibc's `clock_gettime` really does enter the patched
symbol (so it traps under `ptrace`). Chronos does not implement that patching, and
vDSO clock calls are **not supported**: a target that imports `clock_gettime`,
`gettimeofday`, `time` or a related function is refused before it is started.
Single-stepping into the vDSO does catch its `MRS` read, but the vDSO also loads
values from the kernel's timekeeping page, which change over real time and are not
recorded, so injecting the counter alone would not reproduce the result. An earlier
version of this page said the single-step mechanism made vDSO handling unnecessary;
that was wrong.

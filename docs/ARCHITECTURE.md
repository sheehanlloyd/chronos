# Architecture

Chronos is a Cargo workspace of seven crates. The split is not decoration: it is
what makes the DWARF and replay layers unit-testable without a live process, and
it confines every dangerous or architecture-specific piece of reasoning to one
reviewable place.

## Crate dependency graph

```
                       ┌───────────────────┐
                       │   chronos-arch    │  AArch64 facts: encodings, register
                       │  (no unsafe, no   │  model, addr newtypes, word patching.
                       │   process, leaf)  │  Unit-testable with no process.
                       └────────┬──────────┘
                     ┌──────────┴───────────┐
          ┌──────────▼─────────┐  ┌─────────▼──────────┐
          │   chronos-ptrace   │  │   chronos-dwarf    │  ELF + DWARF: lines, DIEs,
          │  ALL unsafe lives  │◄─┤  (files only,      │  types, CFI, load base,
          │  here (raw.rs +    │  │   never ptrace)    │  the AddressTranslator.
          │  launch child)     │  └─────────┬──────────┘
          └──────────┬─────────┘            │
                     └──────────┬───────────┘
                       ┌────────▼──────────┐
                       │   chronos-core    │  Inferior: breakpoints, step-over,
                       │                   │  stop classify, unwinding, DWARF
                       └────────┬──────────┘  expr eval, print/backtrace.
                       ┌────────▼──────────┐
                       │  chronos-record   │  Recorder: execution points,
                       │                   │  checkpoints, replay, reverse ops.
                       └────────┬──────────┘
              ┌─────────────────┴──┐    ┌────────────────────┐
              │    chronos-cli     │───►│   chronos-server   │  HTTP/WS API +
              │  REPL binary       │    │  (standalone; mock │  embedded UI.
              └────────────────────┘    │   backend today)   │
                                        └────────────────────┘
```

The graph is acyclic by construction: `arch` is a leaf; `ptrace` and `dwarf`
depend only on `arch` (plus `libc` / `gimli` / `object`); `core` composes the
two; `record` sits on `core`; the CLI and server sit on top. `chronos-server`
deliberately depends on no internal crate — it is written against its own
`DebugBackend` trait so the whole web layer is testable with a mock.

## Data flow

At launch, `chronos-ptrace::Tracee::launch` forks, disables ASLR
(`personality(ADDR_NO_RANDOMIZE)`), calls `PTRACE_TRACEME`, and execs the
target. `chronos-dwarf` loads the same ELF from disk, resolves the load base
from `/proc/<pid>/auxv` (`AT_ENTRY − e_entry`), and hands `chronos-core` an
`AddressTranslator`. From then on:

- **User → process:** a `break file.c:42` goes through the line table to a
  `ModuleAddr`, through the translator to a `VirtAddr`, and through
  `Tracee::write_code` (cache-coherent `PTRACE_POKETEXT`) as a `BRK` word.
- **Process → user:** a stop comes back as a raw `wait` status, is decoded in
  `chronos-ptrace::wait` into a `WaitOutcome`, classified in `chronos-core`
  (via `siginfo.si_code`) into a `StopReason`, then resolved back through the
  translator and the DWARF indices into function, file, and line.
- **Recording:** `chronos-record::Recorder` single-steps the `Inferior` from
  `main`, counting steps (the execution-point clock), forking a checkpoint
  every 64 steps and capturing generic-timer `MRS` values. Reverse operations
  re-fork the nearest checkpoint at or before the target point and replay
  forward, re-injecting the recorded timer values.

## Why chronos-arch is a separate crate

Almost every debugger reference targets x86-64; this project's correctness
rests on a handful of AArch64 facts (BRK `0xD4200000`, SVC `0xD4000001`, the
MRS timer encodings, the 272-byte `NT_PRSTATUS` layout, 4-byte aligned
instruction words). Isolating them in one leaf crate makes the AArch64
reasoning reviewable in a single place and unit-testable with **no process at
all** — the MRS encoder/decoder is tested across all 32 destination registers,
and the 8-byte-word patching is tested at both halves, as pure functions.

## Where `unsafe` lives

All `unsafe` in the workspace is confined to `chronos-ptrace` (the single
audited ptrace boundary in `raw.rs`, the regset iovec calls, and the
async-signal-safe child side of `launch`), each block carrying a `// SAFETY:`
comment. Everything above it — including all of `chronos-core` and
`chronos-record` — is safe Rust. This is also why `chronos-dwarf` reads the
ELF into an owned buffer rather than `mmap`ing it (see `DESIGN_NOTES.md`).

## Newtype discipline

Unit-bearing values are types, not bare integers: `ModuleAddr` (link-relative,
as in ELF/DWARF) vs `VirtAddr` (live process) — mixing them is the classic
silent PIE bug, and the compiler now catches it; `Pid`; `InstructionWord` (a
4-byte AArch64 instruction); `BreakpointId`; `ExecutionPoint` (totally
ordered). Conversion between the two address spaces happens in exactly one
place, `chronos_dwarf::translate::AddressTranslator` — nothing else in the
workspace adds or subtracts a load base.

## Key types

| Type | Crate | Role |
|---|---|---|
| `Tracee` | chronos-ptrace | A ptrace-stopped process: regs via `GETREGSET`/`SETREGSET` (short transfers rejected), split `write_data`/`write_code`, `cancel_syscall` (NT_ARM_SYSTEM_CALL), `checkpoint()` via clone injection. Kills and reaps on drop. |
| `Inferior` | chronos-core | A launched target plus its ELF, translator, line table, DWARF index, and breakpoints; implements the no-PC-fixup step-over sequence, backtraces, and `print`. |
| `StackFrame` | chronos-core | One unwound frame: pc, CFA (which doubles as `DW_OP_call_frame_cfa`), recovered registers, resolved function/file/line, PAC-strip flag. |
| `DwarfInfo` / `TypeIndex` | chronos-dwarf | The DIE index (subprograms, params/locals with scope ranges, raw location expressions) and the resolved type table. |
| `AddressTranslator` | chronos-dwarf | The single ModuleAddr↔VirtAddr crossing point. |
| `Recorder` | chronos-record | Owns a recorded run: checkpoints, MRS trace, per-step state digests; `reverse_stepi`/`reverse_step`/`reverse_continue`/`seek`, and `verify_fidelity` (the replay-fidelity harness primitive). |
| `ExecutionPoint` | chronos-record | A totally-ordered step ordinal since the start of recording. |

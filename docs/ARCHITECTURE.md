# Architecture

Chronos is a Cargo workspace. Seven crates under `crates/` make up the
debugger; three more members hold test support and evidence tooling (`tests/`
is `chronos-tests`, `fuzz/` is `chronos-fuzz`, `bench/` is `chronos-bench`;
see [EVIDENCE.md](EVIDENCE.md)). The split of the debugger crates lets the
DWARF layer be unit-tested without a live process and keeps the `unsafe` and
the architecture-specific code each in one place.

This page describes structure. What the engine promises is in
[ENGINE_CONTRACT.md](ENGINE_CONTRACT.md); the wire contract of the web UI is
in [UI_API.md](UI_API.md).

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
              │  REPL binary       │    │  (DebugBackend;    │  embedded UI.
              └────────────────────┘    │   mock or live)    │
                                        └────────────────────┘
```

The graph is acyclic by construction: `arch` is a leaf; `ptrace` and `dwarf`
depend only on `arch` (plus `libc` / `gimli` / `object`); `core` composes the
two; `record` sits on `core`; the CLI and server sit on top. `chronos-server`
depends on no other Chronos crate. It is written against its own
`DebugBackend` trait, so the web layer is tested with a mock backend on any
host; `chronos-cli` provides the live backend. Both the `chronos replay` REPL
and that live backend go through one type, `chronos_cli::session::Session`, so
they report the same position, stop reason, breakpoints and values.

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
- **Recording:** `chronos-record::Recorder` single-steps the target from
  `main`, counting steps (the execution-point clock), cloning a checkpoint
  every 64 steps, keeping the registers of every step and the values of
  generic-timer `MRS` reads. Every later move clones the nearest checkpoint at
  or before the target point, single-steps the clone forward (re-executing
  system calls and re-injecting the recorded timer values), compares its
  registers with the ones recorded for that step, and only then makes it the
  session's process. Breakpoints in a recording are addresses compared with
  the recorded PCs; nothing is patched. See [REPLAY.md](REPLAY.md).

## Why chronos-arch is a separate crate

Almost every debugger reference targets x86-64; this project
rests on a handful of AArch64 facts (BRK `0xD4200000`, SVC `0xD4000001`, the
MRS timer encodings, the 272-byte `NT_PRSTATUS` layout, 4-byte aligned
instruction words). Isolating them in one leaf crate makes the AArch64
reasoning reviewable in a single place and unit-testable with **no process at
all** — the MRS encoder/decoder is tested across all 32 destination registers,
and the 8-byte-word patching is tested at both halves, as pure functions.

## Where `unsafe` lives

In the debugger crates, `unsafe` is confined to `chronos-ptrace` (the ptrace
boundary in `raw.rs`, the regset iovec calls, memory access, waiting, and the
child side of `launch`), each block carrying a `// SAFETY:` comment. The
other six crates' sources contain none. This is also why `chronos-dwarf`
reads the ELF into an owned buffer rather than `mmap`ing it (see
`DESIGN_NOTES.md`). Outside the debugger, the test-support crate, the
benchmark harness and two integration tests make a few direct `libc` calls
(`kill`, `waitpid` and similar) in `unsafe` blocks.

## Newtype discipline

Unit-bearing values are types, not bare integers: `ModuleAddr` (link-relative,
as in ELF/DWARF) vs `VirtAddr` (live process) — mixing them is a classic
PIE bug that the type system now rejects; `Pid`; `InstructionWord` (a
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
| `Recorder` | chronos-record | Owns a recorded run: checkpoints, timer-read trace, per-step register observations (a digest only beyond a memory budget), breakpoints. `seek`, `stepi`/`reverse_stepi`, line steps and continue in both directions, and `verify` (compare replay with the first run at selected points). |
| `Observation` | chronos-record | The registers compared between the first run and a replay: x0–x30, SP, PC, NZCV. |
| `RecordError` | chronos-record | Typed failures: `Refused`, `Unsupported`, `Divergence`, `OutOfRange`, `NoLiveState`, budget errors and others. |
| `ExecutionPoint` | chronos-record | A totally-ordered step ordinal since the start of recording. |
| `Session` | chronos-cli | A recording plus its readable source files; the one implementation of position, moves, breakpoints and reads used by both the REPL and the web backend. |
| `DebugBackend` | chronos-server | The trait the HTTP/WebSocket server talks to; implemented by `MockBackend` and by `chronos-cli`'s `RecorderBackend`. |

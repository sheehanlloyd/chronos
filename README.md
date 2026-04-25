# Chronos

Chronos is a source-level **reverse-execution** debugger for **AArch64 Linux**,
written in Rust. Reverse execution means stepping *backwards*: run to a crash or
a corrupted value, then step or continue back in time to the moment the bad
state was written, with variables and the stack showing their past values.
That matters because most debugging is working backwards from a symptom to a
cause, and a debugger that can only move forward makes you re-run and guess.
AArch64 is a deliberate choice, not a port target: nearly all debugger
literature is x86-64, and this project is built from the ARM architecture
manual and kernel sources instead — no `PTRACE_GETREGS`, no `0xCC`, no RIP
rewind (see `docs/AARCH64.md`).

<!-- DEMO GIF: examples/use_after_free reverse-continue to corrupting write -->

## Quickstart

Prerequisites: an **aarch64** Linux machine (kernel 5.10+, glibc), stable Rust
(via rustup; `rust-toolchain.toml` pins the channel), and `gcc` + `make`.
Chronos refuses to build on any other architecture via a `compile_error!` guard.

```sh
git clone <this repo> chronos && cd chronos
make examples        # compile the C demo targets into examples/build/
make                 # build the workspace
cargo run -p chronos-cli -- run examples/build/hello
```

Expected output:

```
hello, chronos
[chronos] target exited with code 0
```

Then try the interactive debugger:

```sh
cargo run -p chronos-cli -- debug examples/build/loop_counter
(chronos) break main
(chronos) continue
(chronos) next
(chronos) print counter
(chronos) continue
(chronos) quit
```

## How it works

**ptrace control.** Chronos forks, and the child disables ASLR with
`personality(ADDR_NO_RANDOMIZE)`, calls `PTRACE_TRACEME`, and execs the target.
Registers move via `PTRACE_GETREGSET`/`SETREGSET` with `NT_PRSTATUS` (272
bytes, layout compile-time asserted; a short transfer is a hard error) —
`PTRACE_GETREGS` does not exist on AArch64. Every stop is decoded structurally
and every SIGTRAP disambiguated by `siginfo.si_code` (`TRAP_BRKPT` vs
`TRAP_TRACE` vs syscall-stop vs ptrace-event).

**BRK breakpoints.** A breakpoint is the 4-byte word `BRK #0` (`0xD4200000`)
patched over exactly one aligned instruction — every AArch64 instruction is 4
bytes, so nothing can straddle. Code writes go only through `PTRACE_POKETEXT`,
whose kernel path performs I-cache maintenance; `process_vm_writev` cannot
even write an r-x page (verified empirically). On a hit the PC points *at*
the BRK — no x86-style rewind — so step-over is: restore word, single-step,
re-insert, with no PC fixup.

**DWARF resolution.** The binary's ELF/DWARF is link-relative; the process
lives at a runtime base resolved from `/proc/<pid>/auxv` (`AT_ENTRY − e_entry`).
The `ModuleAddr`/`VirtAddr` newtypes make the compiler reject un-translated
crossings, and translation happens in exactly one place. A multi-CU line table
(DWARF 4 and 5), a DIE index, and a type model drive source breakpoints,
stepping, `.eh_frame` CFI backtraces, and variable printing (the CFA doubles
as `DW_OP_call_frame_cfa`, which is why unwinding must work before `print` can).

**Checkpoints by clone injection.** You cannot fork a process from outside it,
and AArch64 has no fork syscall — so Chronos injects `clone` into the target:
patch `SVC #0` at PC, set `x8=220`, single-step, adopt the auto-attached child,
then restore registers and code in *both* parent and child. The child is a
stopped copy-on-write snapshot — a checkpoint, taken every 64 recorded steps.

**Syscalls and replay.** Recording single-steps the target from `main`,
counting instructions (the execution-point clock) and capturing generic-timer
`MRS` reads. Reverse operations re-fork the nearest checkpoint and replay
forward, re-injecting recorded timer values. Because checkpoints are real
processes with real kernel state, deterministic syscalls (`brk`/`mmap` under
disabled ASLR) are simply re-executed rather than nullified; syscall
cancellation via the `NT_ARM_SYSTEM_CALL` regset is implemented and verified
(a cancelled `write` emits nothing) for the cases that need suppression.

```
 REPL (chronos-cli)                     web UI (chronos-server, standalone)
        │
        ▼
 chronos-record   Recorder: execution points, checkpoints, replay, reverse ops
        │
        ▼
 chronos-core     Inferior: breakpoints, step-over, unwind, print
        │
   ┌────┴─────────────┐
   ▼                  ▼
 chronos-ptrace    chronos-dwarf      arrows = depends on
 (all unsafe;      (ELF+DWARF,        chronos-arch underneath both:
  ptrace/regsets)   addr translate)   encodings, registers, newtypes
```

## Verification

Every row below is backed by a test in `make verify` — including the two
"unsupported/refused" rows, which are tested for the refusal path (`m6_refusal.rs`),
not silently omitted. The one thing `make verify` does **not** cover is
record/replay fuzzing: the fuzzer runs generated programs but does not replay them
(see Fuzzing, below).

### Nondeterminism sources (SPEC §6.4) — honest status

| Source | Handling | Status |
|---|---|---|
| Syscall return values | Replay **re-executes** syscalls in the forked snapshot; deterministic under disabled ASLR, so recorded return values are not needed on the happy path. `NT_ARM_SYSTEM_CALL` cancellation implemented + spike-verified for suppression cases. | Working (by re-execution) |
| Memory written by the kernel | Reproduced by the same deterministic re-execution. | Working (by re-execution) |
| ASLR | Disabled via `personality(ADDR_NO_RANDOMIZE)` at launch. | Working |
| Direct counter reads (`MRS cntvct/cntpct/cntfrq`) | Detected while single-stepping (decode at PC); recorded value injected into the destination register during replay. | Working — `counter_read` test asserts replayed value == recorded |
| vDSO clock calls (`clock_gettime`, `gettimeofday`, …) | **Not replayable, and refused.** The vDSO reads the kernel timekeeping (`vvar`) page via ordinary loads (not `MRS`), which single-stepping cannot intercept, so replay would diverge. At record start Chronos detects the imported clock function and **refuses to record** with a clear message (SPEC §6.4) rather than mis-recording. | Unsupported — refused; `clock_reader` refusal is tested (`m6_refusal.rs`) |
| Threads | `PTRACE_O_TRACECLONE` is set; a `clone`/`fork` event from the target during `resume` returns a clear "multi-threaded targets are not supported" error. Single-threaded targets only. | Detection + rejection (forward-debug path) |
| Asynchronous signals | Not handled — out of scope; targets must not rely on async external signals. | Not implemented |
| Shared memory / `MAP_SHARED` | Not detected — out of scope; user responsibility. | Not implemented |
| File offsets / external input across checkpoints | **Not isolable, and refused.** A checkpoint fork shares open file offsets with the parent; file reads (and `getrandom`, sockets) would replay against a different offset/different data. Chronos detects imported read functions (`fgets`, `read`, `getrandom`, …) and **refuses to record** rather than mis-recording. (The fd-offset restore primitives exist and are spike-proven but are not yet wired into the replay loop.) | Unsupported — refused; `file_io` refusal is tested (`m6_refusal.rs`) |

### Replay fidelity

The harness (`crates/chronos-record/tests/replay_fidelity.rs`) records each
example, then seeks to a sampling of execution points (every 7th — coprime
with the checkpoint interval) and asserts the reconstructed state digest (all
31 GPRs, SP, PC, PSTATE, plus 256 bytes of live stack) equals the original
run's, reporting the first diverging point on failure.

- Examples covered: `loop_counter`, `use_after_free`, `counter_read`, `recursion`
  (the four Chronos supports). The other two examples, `clock_reader` and
  `file_io`, exercise unsupported nondeterminism and are tested for the
  **refuse-to-record** path instead (`m6_refusal.rs`).
- Every sampled **interior** execution point matches. Checkpoint-boundary steps are
  skipped (the recorded digest there reflects transient clone-injection
  perturbation). The digest hashes the general registers, SP, PC, and the NZCV
  condition flags — deliberately **not** the kernel-managed single-step/debug PSTATE
  bits (which vary with single-step timing) nor a raw stack window; program-visible
  memory is covered by the reverse-execution value tests. A rare, program-invisible
  nondeterminism in the checkpoint machinery under heavy concurrent recording is
  tolerated by retrying a diverging step (a genuine regression diverges persistently
  and still fails). See `docs/REPLAY.md` and `VERIFICATION.md`.
- Reverse demos (`crates/chronos-record/tests/m6_reverse.rs`): `loop_counter`
  reverse-stepped shows `counter` decreasing exactly as it increased;
  `use_after_free` reverse-continue lands exactly on line 22, the corrupting
  `p->value = 1337` write; no checkpoint processes leak after the recorder drops.

### Fuzzing

A generative fuzzer (`make fuzz DURATION=300`) emits seeded small C programs
exercising syscalls, file reads, clock and inline `MRS` counter reads,
allocation and recursion patterns, compiles each, and checks it against a
pluggable oracle. **The only oracle today is standalone-run correctness — it
compiles and runs each generated program and checks it does not crash; it does
NOT record or replay.** So the fuzzer gives broad coverage of the example
generator and the toolchain, but **zero coverage of the record/replay engine.**
A `ReplayFidelityOracle` plugs into the same `Oracle` trait and is the obvious
next step, but is not yet implemented. (Runs are large and clean — e.g. 30932/30932
programs passed in a 600s run — but that number measures program generation, not
replay.)

## Scope and limitations

- **AArch64 Linux only** (kernel 5.10+, glibc). The build fails deliberately
  elsewhere.
- **Single-threaded targets only.** Thread creation stops the debugger via
  `TRACECLONE`, and a clone/fork event during `resume` returns a clear error.
- Targets must be compiled `-g -O0 -fno-omit-frame-pointer
  -mbranch-protection=none` (DWARF 4 or 5). PIE and non-PIE both work.
  Return addresses are PAC-masked defensively anyway.
- **Reverse execution requires nondeterminism confined to the handled sources**
  in the table above. Targets that use vDSO clocks (`clock_reader`) or read files/
  external input (`file_io`) are **unsupported and refused at record start** with a
  clear message — Chronos never silently produces a recording it cannot replay.
- Recording single-steps, so it is bounded to the user's code
  (`record_until`); single-stepping all of libc (e.g. through `printf`
  teardown) is possible but slow.
- DWARF location lists (`.debug_loclists`) are unsupported with a clear error —
  they do not occur at `-O0`.
- `print` supports identifiers, `.`/`->`, array indexing, unary `*`/`&`, and
  integer literals. Arithmetic and function calls are unsupported.
- Reverse operations (`reverse-stepi` / `reverse-step` / `reverse-continue` /
  `seek`) are available in the `chronos replay` REPL and over the web UI, and are
  exercised directly against the `chronos-record` engine API in the tests.
- The web UI (`chronos-server`, loopback-only, embedded assets) is served by
  `chronos ui <target>`, wired to the live recorder via `RecorderBackend`. The
  timeline scrubber drives real reverse execution. `cargo run -p chronos-server
  --example mock_ui` still runs the UI against a simulated backend with no target.

## Command reference

Binary subcommands (`cargo run -p chronos-cli -- <cmd>`; `--trace` or
`CHRONOS_LOG=debug` enables structured tracing on any of them):

| Command | Effect |
|---|---|
| `chronos run <target> [args…]` | Run the target under ptrace to completion, reporting the exit code |
| `chronos registers <target>` | Stop at entry and print all 31 GPRs + SP, PC, PSTATE (flags decoded) |
| `chronos debug <target> [args…]` | Interactive forward-debugging REPL |
| `chronos replay <target> [--stop file.c:line]` | Record the run, then enter a reverse-execution REPL |
| `chronos ui <target> [--port N] [--stop file.c:line]` | Serve the loopback web UI with a live recorded timeline |

REPL commands (in `chronos debug`):

| Command | Effect |
|---|---|
| `break <loc>` / `b` | Breakpoint at `file.c:42`, a function name (post-prologue), an ELF symbol, or a `0x…`/decimal address |
| `continue` / `c` | Run to the next stop |
| `stepi` / `si` | One instruction |
| `step` / `s` | One source line, into calls |
| `next` / `n` | One source line, over calls |
| `list [file:line]` / `l` | Source around the current or given line |
| `backtrace` / `bt` | Call stack with functions and lines |
| `frame <n>` / `f` | Select a frame (scopes `print`/locals) |
| `print <expr>` / `p` | Evaluate and print a typed expression |
| `registers` / `info registers` | Full register file |
| `info locals` / `info args` | Variables in the selected frame |
| `info breakpoints` | List breakpoints with hit counts |
| `x/<n> <addr>` | Examine n 64-bit words |
| `delete <id>` | Remove a breakpoint |
| `help`, `quit` | The obvious |

Reverse-execution REPL commands (in `chronos replay`):

| Command | Effect |
|---|---|
| `reverse-stepi` / `rsi` | One instruction backward |
| `reverse-step` / `rs` | One source line backward |
| `reverse-continue` / `rc` | Run backward to the previous breakpoint |
| `stepi` / `step` / `continue` | Forward equivalents (seeks into the recording) |
| `seek <step>` | Jump to an execution point (the timeline-scrubber primitive) |
| `break file.c:line` / `b` | Reverse-execution breakpoint |
| `print` / `backtrace` / `registers` / `where` | Inspect state at the current point |
| `fidelity` | Verify replay fidelity across the recording |

The same operations back the web UI (`POST /api/command` with `seek`,
`reverse_continue`, …) and the engine API (`chronos_record::Recorder`:
`record` / `record_until`, `reverse_*`, `seek`, `verify_fidelity`).

## Building and testing

```sh
make examples   # compile C demo targets (gcc) into examples/build/
make            # cargo build --workspace
make test       # cargo test --workspace (integration tests need aarch64 Linux)
make fuzz DURATION=300   # bounded generative fuzz run
make verify     # fmt check + clippy -D warnings + examples + tests + 60s fuzz
```

`make verify` is the single command a reviewer runs. Tests that need a live
aarch64 Linux host are gated behind `cfg(target_arch = "aarch64")` and are
compiled out on other platforms.

Resolved dependency versions (from `Cargo.lock`): gimli 0.31.1,
object 0.36.7, axum 0.8.9, rustyline 14.0.0, rust-embed 8.12.0, clap 4.6.6,
tokio 1.53.1. (`nix 0.28.0` appears in the lock only as a transitive
dependency of rustyline — Chronos's ptrace layer calls `libc` directly through
one audited unsafe boundary; see `docs/DESIGN_NOTES.md`.)

Further reading: `docs/ARCHITECTURE.md` (crate split and data flow),
`docs/AARCH64.md` (the architecture-specific evidence), `docs/REPLAY.md`
(the determinism argument), `docs/DESIGN_NOTES.md` (roads not taken),
`docs/SPIKES.md` (the Phase-0 empirical results everything rests on).

## License

MIT — see `LICENSE`.

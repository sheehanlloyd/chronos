# Evidence

Draft. This page describes how claims about Chronos are checked: which
tools exist, what each one actually looks at, and what none of them look
at. It describes tooling, not results. Nothing here is a performance or
correctness claim.

Status of the tooling: the fixtures, generators, comparison code, report
formats and command-line tools exist and are tested on their own. The
parts that drive the recorder go through one small interface
(`chronos_tests::engine`). No recorder is attached to that interface
yet, so every tool that needs one reports "engine oracle not wired" and
exits with a distinct code. That outcome is never counted as a pass.

## The engine interface

`tests/src/engine.rs` defines two traits, `Engine` and `Session`, with
exactly the operations the evidence tooling needs: record a program
(optionally stopping at a source line), seek to a step, add breakpoints,
continue forward or backward to a breakpoint with a hit / no-hit result,
print an expression, read registers, verify a recording strictly, arm a
deliberate fault, report statistics, and close.

`attached_engine()` in the same file is the single place where a real
engine gets plugged in. Until then it returns a placeholder whose
`record` fails with `EngineError::NotWired`. A scripted fake engine
(`engine::fake`) lets the tooling itself be tested without a debugger.

## Observation fixture: `obs_state`

`examples/obs_state.c` is a small deterministic program with no input,
clock, randomness, threads or signals. It updates a global
(`obs_global`), a stack local (`obs_local`) and a heap object (`node`)
at source lines marked `/* POINT: name */`, and calls a hand-written
leaf function, `obs_probe`, whose `obs_probe_*` labels sit right after
flag-setting instructions.

What is expected at each point is in
`tests/fixtures/obs_state.expect.json`. The values hold on arrival at
the marked line (or label address), before the instruction there runs.

| Point | What changed since the previous point |
|---|---|
| `start` | nothing yet: `obs_global` 7, `obs_local` 3, no heap object |
| `heap_ready` | `node` allocated: id 1, delta -5, acc 4096 |
| `global_updated` | `obs_global` 42 |
| `local_updated` | `obs_local` 28 |
| `heap_updated` | `node`: id 2, delta -7, acc 4351 |
| `loop_body` | reached 48 times; every variable changes each time, `i` counts 0 to 47 |
| `loop_done` | values after the loop |
| `overflow_checked` | `obs_global` after a checked signed overflow |
| `probe_done` | `obs_local` after the register/flag probe |
| `end` | final values; recordings stop here, before any output |

| Symbol | x9 | x10 | x11 | N Z C V |
|---|---|---|---|---|
| `obs_probe_z` | 5 | 5 | | 0 1 1 0 |
| `obs_probe_n` | 3 | 5 | | 1 0 0 0 |
| `obs_probe_c` | 7 | 5 | | 0 0 1 0 |
| `obs_probe_v` | 0x7fffffffffffffff | 1 | 0x8000000000000000 | 1 0 0 1 |
| `obs_probe_const` | 0x1122334455667788 | 0xc0ffee | | 1 0 0 1 |

The table is kept honest three ways, none of which involve Chronos:

1. A model of the program in Rust (`obs::obs_state_model`) must
   reproduce the committed JSON byte for byte.
2. A build with `-DOBS_TRACE` prints the state at every arrival; the
   test `b2_obs_state` compares that output with the table.
3. `tests/tools/obs_state_gdb_check.py` has GDB stop at every point and
   symbol on AArch64 and compares variables, registers and flags.

The program also checks itself: a clean run prints `obs_state ok` and
exits 0; a wrong value exits with a code from 100 up.

### Deliberate mismatches

A comparison that cannot fail is not evidence. Every observed field has
a mutation (`obs::Mutation`) that changes exactly that field, and the
comparison must report it and nothing else:

| Field | Mutation |
|---|---|
| each printed variable: `obs_global`, `obs_local`, `obs_marker`, `node->id`, `node->delta`, `node->acc`, `i` | the number is replaced by the number plus one |
| each register: `x9`, `x10`, `x11` | the low bit is flipped |
| each flag: N, Z, C, V | the flag is inverted |

`fixture_check::prove_mismatches_are_caught` applies them through the
engine's fault hook (`Fault::Misreport`): the engine is told to
misreport the field, the fixture is recorded and checked, and the check
has to fail and name that field. `Fault::CorruptReplay` does the same
for strict verification: the replay is disturbed at a chosen step and
verification has to fail at that step.

### What is not observed

The observation tests compare only what is listed above. They say
nothing about:

- floating-point and SIMD registers (V0-V31, FPCR, FPSR);
- thread-local storage and system registers (TPIDR_EL0 and others);
- general registers other than the ones listed per symbol point;
- memory outside the named variables: the rest of the stack, the heap
  and the data segment;
- kernel-side state: file descriptor offsets, signal state, memory
  mappings.

Whether strict verification covers any of these depends on what the
engine compares at each step; that belongs in the engine's own
documentation and is not established by these tests.

## Generated programs: two lanes

`chronos-fuzz` has two lanes that must not be confused.

**Smoke lane** (`--lane smoke`, the default). Generates programs that
use clocks, random bytes, file reads and more, compiles them and runs
them. It shows that the generator and the compiler flags work. It never
records or replays, and much of what it emits is outside what the
recorder accepts. Its report says so.

**Replay lane** (`--lane replay`). Generates only bounded, controlled
programs the recorder is meant to support: unsigned or checked
arithmetic, bounded loops and recursion, small arrays with in-range
indices, small heap blocks freed once, and optional direct timer reads
whose value is kept out of the checksum. The generator computes the
expected checksum at two to four marked lines, the final checksum, the
exit code and the output. For each seed the lane then:

1. compiles the program with the flags `examples/` uses;
2. runs it and compares exit code and output with the prediction;
3. records it, stopping at the final mark;
4. goes to each marked line and compares the printed checksum;
5. runs strict verification.

Steps 3 to 5 need the engine. A failure at any step writes an artifact
directory (`replay-seed-<seed>/`) with the generated source, the seed,
the failing stage and reason, the first differing step, expected and
actual fields, the compiler command, version, target and flags, the
rustc version, the git commit and the command that reruns the seed.

Lane results: exit code 0 means every requested stage passed, 1 means
something failed, 2 means the engine stages could not run. Running with
`--standalone-only` stops after step 2 and the report states that replay
was not exercised.

The required lane runs a fixed list of twelve curated seeds that
together contain every kind of generated snippet; the report prints the
coverage. Broader runs use `--seed-range` or `--duration`.

Known-bad self-tests (`--known-bad`) break a run on purpose and pass
only if every case fails at the stage that should catch it:

| Mode | Defect | Caught by |
|---|---|---|
| `standalone` | the wrong output and exit code are predicted | standalone run |
| `expected-mark` | the wrong value is expected at the first mark | observe |
| `observation` | the engine misreports the checksum | observe |
| `replay` | the replay is disturbed halfway | verify |

Limits of the replay lane: it checks one variable at a handful of lines
per program plus whatever strict verification covers. The generated
programs are a narrow class by design; passing says nothing about
programs outside it.

## Benchmark harness

`chronos-bench` measures recording wall time and steps per second, seek
latency over a seeded set of target steps, reverse-continue latency to a
sparse and a dense breakpoint, the number of retained checkpoint
processes and their summed resident memory, the debugger's peak resident
memory (`VmHWM`), and whether any process is left behind after a session
closes. Fixtures are `examples/bench_short.c` (a few hundred steps) and
`examples/bench_long.c` (a few hundred thousand).

Output is `samples.csv` (one row per raw sample) and `summary.json`
(exact command line, fixed budgets, clean or stress mode, host
description: kernel, CPU model, core count, glibc, gcc and rustc
versions, virtualisation or emulation as far as it can be detected, git
commit). Percentiles are nearest-rank over the raw samples.

How to read the numbers:

- They describe one machine in one configuration. They are not a
  performance claim and should not be quoted as one.
- A run under emulation or in a virtual machine is labelled as such;
  its timings do not transfer to real hardware.
- `clean` runs (one recorder, nothing else started) and `stress` runs
  (several recorders at once) are different experiments and are stored
  with different labels.
- Emulation detection is best effort. Only QEMU's own CPU model is
  recognised as emulated; an emulator imitating a real CPU is not.

## Commands

```
# fixture and tooling self-tests (any host with gcc)
cargo test -p chronos-tests -p chronos-fuzz -p chronos-bench

# independent cross-check of the obs_state table (AArch64, needs gdb)
gdb -q -batch -x tests/tools/obs_state_gdb_check.py

# replay lane, required list
cargo run -p chronos-fuzz -- --lane replay --curated

# replay lane, broader
cargo run -p chronos-fuzz -- --lane replay --seed-range 0..2000
cargo run -p chronos-fuzz -- --lane replay --duration 600 --seed 1

# one seed again
cargo run -p chronos-fuzz -- --lane replay --repro 0x2a

# benchmark
cargo run --release -p chronos-bench -- --fixture long
cargo run --release -p chronos-bench -- --fixture long --mode stress --concurrency 4
```

# Chronos

Chronos is a reverse-execution debugger for single-threaded C programs on
AArch64 Linux, written in Rust. It records a run by single-stepping the
program from `main` under ptrace and keeps a checkpoint every 64
instructions. Stepping backwards, reverse-continuing to a breakpoint or
dragging a timeline replays the run to that earlier point, from a terminal
REPL or a local web UI.

![The web UI: a breakpoint, two reverse continues, a drag on the timeline and three steps](docs/img/live-reverse-demo.gif)

*`chronos ui examples/build/loop_counter` in an Ubuntu 24.04 ARM64 guest under
QEMU: a breakpoint on line 7, two reverse continues, a drag on the timeline
back to step 408, three steps forward ([webm](docs/img/live-reverse-demo.webm)).
How each picture was made: [docs/img/README.md](docs/img/README.md).*

## Going backwards

`examples/loop_counter.c` adds 0..99 into `counter`. Record it and walk
backwards with a scripted session (the REPL reads commands from a pipe as
well as from a terminal):

```sh
printf '%s\n' 'break loop_counter.c:7' reverse-continue 'print counter' \
  reverse-continue 'print counter' reverse-step step 'print i' quit \
| target/debug/chronos replay examples/build/loop_counter | cat
```

The output (the final `| cat` gives the target a pipe for its own standard
output, as it had when this was captured):

```
chronos: recording examples/build/loop_counter up to loop_counter.c:12 ...
recorded 3674 instructions, 58 checkpoints. Now at the end of the recording.
[3674/3674] 0xaaaaaaaa07a8 at examples/loop_counter.c:12
Type 'help' for commands.
breakpoint 1  examples/loop_counter.c:7  at 0xaaaaaaaa076c  (100 hits in the recording)
breakpoint 1 hit
[996/3674] 0xaaaaaaaa076c at examples/loop_counter.c:7
4851
breakpoint 1 hit
[986/3674] 0xaaaaaaaa076c at examples/loop_counter.c:7
4753
[980/3674] 0xaaaaaaaa077c at examples/loop_counter.c:6
[986/3674] 0xaaaaaaaa076c at examples/loop_counter.c:7
98
```

A new session sits at the end of the recording (step 3674, the last line of
`main`). The first `reverse-continue` goes back to the last time line 7
(`counter += i;`) was about to run, where `counter` is 4851; the second goes
one iteration further back, to 4753. `reverse-step` goes back one source
line, `step` forward one, and `i` is 98 there.

This is the output on Ubuntu 24.04 ARM64 (gcc 13.3.0, glibc 2.39) under
QEMU. Step counts and addresses depend on the compiler and C library, and
repeat from run to run on one machine because the target runs with
address-space randomisation off. Below, the same commands typed at a
terminal in that guest. Standard output is a terminal there, so the C library
writes `counter = 4950` as `printf` runs and the recording is 4379
instructions:

![The session above typed at the chronos prompt](docs/img/terminal-reverse.gif)

## Results

![Diagram: restore the checkpoint at step 960, replay 36 instructions to step 996](docs/img/reverse-continue.gif)

A diagram of the first `reverse-continue` above, drawn with its step numbers:
Chronos restores the checkpoint at step 960 and replays 36 instructions to
the breakpoint hit at step 996. Seek time follows that replay distance:

![Seek time against instructions replayed from the nearest earlier checkpoint](docs/img/seek-cost.svg)

The replay check rebuilds every step of a recording and compares the
general registers, SP, PC and flags with the recorded ones:

| Programs | Count | Points compared | Mismatches |
|---|---|---|---|
| Fixtures in `examples/` | 9 | 10,054 | 0 |
| Generated programs | 12 | 57,819 | 0 |
| Generated programs, four runs at once | 81 | 396,167 | 0 |

Four tests that inject a fault on purpose each fail the same check.
`chronos-bench` timings (`stress` is four recorders at once; `bench_long`
has a checkpoint every 512 instructions). Seeks and reverse-continues are
p50 / p95 over all samples; the recording time is the median of five
recordings for `bench_short`, the shorter of two for `bench_long`, clean
(the other took 479.7 s), and the one recording of `bench_long`, stress:

| Run | Recordings | Instructions | Recording | Seek | Reverse-continue, rare breakpoint | Reverse-continue, breakpoint in a loop |
|---|---|---|---|---|---|---|
| `bench_short`, clean | 5 | 230 | 0.4 s | 39 / 67 ms | 34 / 44 ms | 37 / 67 ms |
| `bench_short`, stress | 5 | 230 | 0.3 s | 32 / 64 ms | 30 / 37 ms | 32 / 64 ms |
| `bench_long`, clean | 2 | 327,727 | 475.6 s | 281 / 593 ms | 55 / 76 ms | 397 / 590 ms |
| `bench_long`, stress | 1 | 327,727 | 230.8 s | 260 / 476 ms | 47 / 63 ms | 176 / 380 ms |

All of this was measured on Ubuntu 24.04 ARM64, kernel 6.8, under QEMU on an
x86_64 host. Raw data and the exact commands: [docs/TESTING.md](docs/TESTING.md)
and [evidence/](evidence/).

## Quick start

On Linux ARM64 with `gcc`, `make` and `rustup`:

```sh
git clone https://github.com/sheehanlloyd/chronos.git
cd chronos
make examples                 # C fixtures -> examples/build/
cargo build --locked          # Rust 1.97.0, pinned in rust-toolchain.toml
target/debug/chronos replay examples/build/loop_counter
```

`chronos replay <target>` records and opens a prompt; `help` lists the
commands (`reverse-step`, `reverse-next`, `reverse-continue`, `seek <step>`,
`break`, `print`, `backtrace`, ...). `chronos ui <target>` records and prints
a URL for the web UI: click a line number to set a breakpoint, press `r` to
reverse-continue, or drag the timeline. The web UI binds to loopback,
requires a per-launch token, and is for local use.

Both record from `main` to its last line; `--stop file.c:line` or `--to-exit`
choose another end. `chronos debug <target>` is a forward debugger without
recording.

## Running in a Linux ARM64 VM

On an x86-64 machine or a Mac, run Chronos inside a Linux ARM64 virtual
machine. [docs/REPRODUCE.md](docs/REPRODUCE.md) has the steps for the QEMU
setup this project is tested in.

## How it works

Recording single-steps the target from `main` and numbers every step; that
number is the clock for positions, breakpoint hits and the timeline. Every 64
steps Chronos injects a `clone` system call into the target, and the stopped
copy-on-write clone is a checkpoint. The registers of every step are kept,
along with the value of each generic-timer read (`mrs`).

To reach a step, Chronos clones the nearest earlier checkpoint and
single-steps the clone forward, feeding the recorded timer values back in.
Before the new position is reported, the clone's registers (x0–x30, SP, PC,
NZCV) are compared with the ones recorded at that step; on a mismatch the
move fails and the session stays where it was. Breakpoints are addresses
matched against the recorded PCs, so reverse-continue is a lookup and one
seek.

More: [docs/REPLAY.md](docs/REPLAY.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
[docs/AARCH64.md](docs/AARCH64.md), [docs/ENGINE.md](docs/ENGINE.md),
[docs/UI_API.md](docs/UI_API.md).

## Scope

- Supports single-threaded AArch64 Linux C programs built with `-O0 -g`
  (the full flags are in `examples/Makefile`).
- A recording holds up to 5,000,000 instructions and lives as long as the
  `chronos` process.
- Programs that start threads or child processes, receive signals, or import
  clock or input functions (`clock_gettime`, `read`, `fgets`, ...) are
  refused with an error that names the event or the call.
- Replay runs the program again from a checkpoint, system calls included,
  and is checked against the recording on the general registers, SP, PC
  and flags.
- Tested on Ubuntu 24.04 ARM64 (kernel 6.8, gcc 13.3.0, glibc 2.39) under
  QEMU; the runs are in [docs/TESTING.md](docs/TESTING.md).

## Testing

On Linux ARM64, `make verify` runs formatting and lint checks, builds the
examples, runs the unit and integration tests (which drive real processes),
then records and replays generated C programs, comparing every step, and
confirms that deliberately broken runs are reported. Logs go to
`target/evidence/`. `make stress` runs more generated programs and
`make bench` times recording and seeks. On any other Linux host,
`make host-check` runs the tests that need no ptrace. CI runs `make verify`
on a native arm64 runner and `make host-check` on x86-64.

Two tests are the quickest way into the design:

- [`tests/tests/obs_state_engine.rs`](tests/tests/obs_state_engine.rs) records
  [`examples/obs_state.c`](examples/obs_state.c), whose variables and three
  registers have known values at named points, and checks each one after a
  single seek or reverse-continue, on a checkpoint, one step before it and
  one step after it. Damaging any one of the 14 fields makes it fail.
- [`crates/chronos-record/tests/replay_fidelity.rs`](crates/chronos-record/tests/replay_fidelity.rs)
  rebuilds every step of nine recordings and compares the registers, with one
  attempt per step.

## Repository layout

```
crates/chronos-arch     AArch64 encodings, register model, address types
crates/chronos-ptrace   ptrace wrapper, checkpoints by clone injection
crates/chronos-dwarf    ELF and DWARF: lines, types, unwind info, load base
crates/chronos-core     forward debugger: breakpoints, stepping, backtrace, print
crates/chronos-record   recorder: checkpoints, replay, reverse operations
crates/chronos-server   HTTP and WebSocket API, embedded web UI
crates/chronos-cli      the chronos binary: REPL and UI launcher
ui/                     web UI sources (plain HTML, CSS, JS)
examples/               C programs used by the demo and the tests
tests/ fuzz/ bench/     test support, program generator, benchmark
docs/                   design and reference documents
```

[SPEC.md](SPEC.md) is the original design document;
[docs/DESIGN_NOTES.md](docs/DESIGN_NOTES.md) and
[docs/SPIKES.md](docs/SPIKES.md) record decisions and early experiments.
Changes are in [CHANGELOG.md](CHANGELOG.md).

## License

MIT, see [LICENSE](LICENSE).

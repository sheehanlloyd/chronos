# Chronos

Chronos is a reverse-execution debugger for single-threaded C programs on
AArch64 Linux, written in Rust. It records a run by single-stepping the
program from `main` under ptrace and keeps a checkpoint every 64
instructions. Stepping backwards, reverse-continuing to a breakpoint or
dragging a timeline replays the run to that earlier point, from a terminal
REPL or a local web UI.

![The web UI stopped on a breakpoint after a reverse continue](docs/img/live-breakpoint-hit.png)

*`chronos ui examples/build/loop_counter` after one reverse continue to a
breakpoint on line 7, captured in an Ubuntu 24.04 ARM64 guest under QEMU.
Screen recording of the same session:
[docs/img/live-reverse-demo.webm](docs/img/live-reverse-demo.webm). How the
pictures were taken: [docs/img/README.md](docs/img/README.md).*

## Going backwards

`examples/loop_counter.c` adds 0..99 into `counter`. Record it and walk
backwards with a scripted session (the REPL reads commands from a pipe as
well as from a terminal):

```sh
printf '%s\n' \
  'break loop_counter.c:7' \
  'reverse-continue' \
  'print counter' \
  'reverse-continue' \
  'print counter' \
  'reverse-step' \
  'step' \
  'print i' \
  'quit' \
| target/debug/chronos replay examples/build/loop_counter
```

Standard output:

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
QEMU. Step counts and addresses depend on the compiler and C library. They
repeat from run to run on one machine, because the target runs with
address-space randomisation off.

<!-- results -->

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
[docs/AARCH64.md](docs/AARCH64.md), [docs/ENGINE_CONTRACT.md](docs/ENGINE_CONTRACT.md),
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
  and is checked against the recording on the general registers.
- Tested on Ubuntu 24.04 ARM64 (kernel 6.8, gcc 13.3.0, glibc 2.39) under
  QEMU; the runs are in [docs/EVIDENCE.md](docs/EVIDENCE.md).

## Testing

On Linux ARM64:

```sh
make verify
```

runs formatting and lint checks, builds the examples, runs the unit and
integration tests (which drive real processes), then records and replays
generated C programs, comparing every step, and confirms that deliberately
broken runs are reported. Logs go to `target/evidence/`. `make stress` runs
more generated programs and `make bench` times recording and seeks. On any
other Linux host, `make host-check` runs the tests that need no ptrace.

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

# Chronos

Chronos is a reverse-execution debugger for single-threaded C programs on
AArch64 Linux, written in Rust. It records a program by single-stepping it
from `main` under ptrace, and every 64 instructions it keeps a checkpoint: a
copy-on-write clone of the process, made by injecting a `clone` system call
into it. Going backwards means cloning the nearest earlier checkpoint and
single-stepping that clone forward to the step you asked for. Programs must be
built `-O0 -g` (see `examples/Makefile` for the flags). It is a small research
project, not a production debugger: what has been checked, and how, is in
[docs/EVIDENCE.md](docs/EVIDENCE.md), and what the engine promises is in
[docs/ENGINE_CONTRACT.md](docs/ENGINE_CONTRACT.md).

![The web UI stopped on a breakpoint after a reverse continue](docs/img/live-breakpoint-hit.png)

*Live backend, captured from an emulated ARM64 guest (not ARM64 hardware):
`chronos ui examples/build/loop_counter` after one reverse continue to a
breakpoint on line 7. Screen recording of the same session:
[docs/img/live-reverse-demo.webm](docs/img/live-reverse-demo.webm). How the
pictures were taken: [docs/img/README.md](docs/img/README.md).*

## Try it: start in replay mode

You need Linux on AArch64 with `gcc`, `make` and `rustup`. On a Mac or an
x86-64 machine see [Running it in a Linux ARM64 VM](#running-it-in-a-linux-arm64-vm).

```sh
git clone https://github.com/sheehanlloyd/chronos.git
cd chronos
make examples                 # C fixtures -> examples/build/
cargo build --locked          # Rust 1.97.0, installed by rustup from rust-toolchain.toml
```

`examples/loop_counter.c` adds 0..99 into `counter` and has no input, clock or
randomness. Record it and walk backwards with a scripted session (the REPL
reads commands from a pipe as well as from a terminal):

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
recorded 3678 instructions, 58 checkpoints. Now at the end of the recording.
[3678/3678] 0xaaaaaaaa07a8 at examples/loop_counter.c:12
Type 'help' for commands.
breakpoint 1  examples/loop_counter.c:7  at 0xaaaaaaaa076c  (100 hits in the recording)
breakpoint 1 hit
[996/3678] 0xaaaaaaaa076c at examples/loop_counter.c:7
4851
breakpoint 1 hit
[986/3678] 0xaaaaaaaa076c at examples/loop_counter.c:7
4753
[980/3678] 0xaaaaaaaa077c at examples/loop_counter.c:6
[986/3678] 0xaaaaaaaa076c at examples/loop_counter.c:7
98
```

Reading it: a new session sits at the end of the recording (step 3678, the
last line of `main`). The first `reverse-continue` goes back to the last time
line 7 (`counter += i;`) was about to run, where `counter` is 4851; the second
goes one iteration further back, to 4753. `reverse-step` goes back one source
line, `step` forward one, and `i` is 98 there.

That output is what this exact session printed on the configuration in
[docs/REPRODUCE.md](docs/REPRODUCE.md#tested-configurations) (Ubuntu 24.04,
gcc 13.3.0, glibc 2.39, in an emulated ARM64 guest). The step counts and
addresses depend on the compiler and C library, so they can differ on yours;
address-space randomisation is switched off for the target, so they repeat
from run to run on one machine. Two `INFO` log lines also go to standard
error. Without the pipe you get a `(chronos-rr)` prompt; `help` lists the
commands.

### The same session in the browser

```sh
target/debug/chronos ui examples/build/loop_counter --port 47821
```

prints one line and keeps running until Ctrl-C:

```
chronos ui listening on http://127.0.0.1:47821/?token=<64 hex digits>
```

Open that URL in a browser on the same machine (the server binds loopback
only and every request needs the token; from outside a VM, forward the port
with `ssh -L 47821:127.0.0.1:47821 <vm>`). You should see `loop_counter.c`
stopped at line 12 with "end of recording", step 3678 of 3678 and `counter`
= 4950, as in [live-end-of-recording.png](docs/img/live-end-of-recording.png).
Click the gutter of line 7 and press `r` to reverse-continue, or drag the
timeline. A page with a "MOCK DATA" badge is the simulated backend
(`cargo run -p chronos-server --example mock_ui`), not a debugging session.
The wire contract is [docs/UI_API.md](docs/UI_API.md).

## What Chronos refuses

Chronos does not record system-call results, input, signals or threads, so it
declines programs it knows it cannot replay. Two real examples:

A target that imports a function from a fixed list (clock and input calls) is
refused before it is started:

```
$ target/debug/chronos replay examples/build/clock_reader
chronos: recording examples/build/clock_reader up to clock_reader.c:11 ...
Error: recording examples/build/clock_reader: cannot record faithfully: target imports `clock_gettime`, which is on the list of calls Chronos cannot replay: glibc serves it from the vDSO, which reads the kernel timekeeping (vvar) page, and those reads are not recorded, so the replayed value would differ. Direct `mrs` counter reads are supported. This check is a list of named imports known to break replay; it is not a sandbox, and passing it does not prove a target is deterministic.
```

A signal, or a new thread or process, during the recorded part of the run
stops the recording (exit status 1, no session):

```
$ target/debug/chronos replay examples/build/signal_self
chronos: recording examples/build/signal_self up to signal_self.c:20 ...
Error: recording examples/build/signal_self: unsupported event at step 178: signal 10 delivered to the target. Chronos does not record or replay signal delivery (handlers, or a fatal signal such as a crash), so it stops here instead of treating the signal as an instruction.
```

`examples/build/fork_child` ends the same way with "the target created a
thread or child process".

## What is and is not checked

- **Scope.** One process, one thread, AArch64 Linux, C built with
  `gcc -g -O0 -fno-omit-frame-pointer -mbranch-protection=none`. Recording
  starts at `main` and by default stops at the last line of `main`
  (`--stop file.c:line` or `--to-exit` change that).
- **What a move checks.** Before a seek, step or continue reports a new
  position, the engine compares the registers of the reconstructed process
  (x0–x30, SP, PC and the NZCV flags) with the ones recorded at that step in
  the first run. If they differ the move fails and the session stays where it
  was. `verify` in the engine does this for every recorded point, one attempt
  each; the REPL's `fidelity` command does it for every 7th point plus the
  checkpoint boundaries.
- **What is not compared.** Memory contents, FP/SIMD registers, TLS and
  system registers, and kernel state. Matching registers at the checked points
  is evidence about those registers at those points; it is not proof that the
  replayed process equals the original. Variable values are checked only by
  the tests that name a fixture and a value.
- **System calls run again.** A replay re-executes every system call for
  real, including its side effects. For example, with `--to-exit` the
  program's `printf` output appears again each time a seek replays across the
  write.
- **The import list is a list.** It refuses known-bad names; it is not a
  sandbox and does not detect nondeterminism in general.
- **Limits.** A checkpoint every 64 instructions, at most 1024 checkpoints
  (after that, seeks further on replay from the last checkpoint and get
  slower), and at most 5,000,000 recorded instructions (beyond that the
  recording fails with an error and there is no session). The command line
  has no options to change these.
- **Where it was run.** So far all evidence for this branch comes from an
  emulated ARM64 guest, not ARM64 hardware. See the table in
  [docs/REPRODUCE.md](docs/REPRODUCE.md#tested-configurations).

Details: [docs/ENGINE_CONTRACT.md](docs/ENGINE_CONTRACT.md) (engine
semantics), [docs/EVIDENCE.md](docs/EVIDENCE.md) (tests, lanes, numbers),
[docs/STATUS.md](docs/STATUS.md) (works / refused / not implemented / not
measured).

## Running it in a Linux ARM64 VM

Chronos builds and runs only on Linux on AArch64. On any other target the
build stops with an error that points here; x86-64 is rejected at build time
and macOS on Apple Silicon is not supported directly.

- **ARM64 Linux machine or cloud instance:** follow "Try it" above.
- **Apple Silicon Mac:** use an ARM64 Linux virtual machine (for example UTM,
  Lima, Multipass or Parallels with Ubuntu 24.04 for ARM64) and work inside
  it. Not tested by this project.
- **x86-64 host:** full-system emulation with `qemu-system-aarch64`. This is
  slow, and it is how this branch's evidence was produced.
- **Cannot run it:** the recorded clip above and
  [docs/EVIDENCE.md](docs/EVIDENCE.md) are the fallback.

Chronos only traces a program it starts itself, which the default Linux
settings allow; nothing on the host needs to be switched off. In Docker the
container needs the `SYS_PTRACE` capability. Step-by-step instructions,
prerequisites and the list of configurations actually tested are in
[docs/REPRODUCE.md](docs/REPRODUCE.md).

## Commands

| Command | Effect |
|---|---|
| `chronos replay <target> [--stop file.c:line \| --to-exit] [--source-root DIR]` | Record, then a reverse-execution REPL |
| `chronos ui <target> [--port N] [--stop file.c:line \| --to-exit] [--source-root DIR]` | Record, then serve the web UI on loopback |
| `chronos debug <target> [args…]` | Forward-only interactive debugger (no recording) |
| `chronos run <target> [args…]` | Run under ptrace and report the exit code |
| `chronos registers <target>` | Print the registers at the entry stop |

`--trace` or `CHRONOS_LOG=debug` turns on detailed logging to standard error.

In `chronos replay`: `reverse-stepi`/`rsi`, `reverse-step`/`rs`,
`reverse-next`/`rn`, `reverse-continue`/`rc`, `stepi`/`si`, `step`/`s`,
`next`/`n`, `continue`/`c`, `seek <step>`, `break file.c:line`,
`break <function>`, `delete <id>`, `info breakpoints`, `print <expr>`,
`info locals`, `info args`, `frame <n>`, `backtrace`/`bt`, `registers`,
`where`, `fidelity`, `help`, `quit`. The web UI offers the same moves and
breakpoints; neither has `finish`. `print` takes names, `.`/`->`, indexing,
unary `*`/`&` and integer literals; no arithmetic or calls.

## Verifying

On AArch64 Linux:

```sh
make verify
```

runs these lanes in order and writes each one's log to `target/evidence/`:

| Lane | What it runs |
|---|---|
| `versions` | kernel, rustc, cargo, gcc and glibc versions of the machine |
| `fmt`, `clippy` | formatting check; lints with warnings as errors |
| `examples` | builds the C fixtures |
| `test` | `cargo test --locked --workspace`: unit tests and the integration tests that drive real processes |
| `fuzz-smoke` | generated programs are compiled and run; does not record or replay |
| `replay-curated` | generated programs with known expected values, through the recorder: record, observe, verify |
| `known-bad` | the same lane with deliberate defects; passes only if each defect is reported |

`make stress` (a wider seed range) and `make bench` are separate and not
required. On a host that is not AArch64, `make host-check` runs the parts
that need no ptrace. A lane counts as passed only where it was actually run:
[docs/EVIDENCE.md](docs/EVIDENCE.md) records what was run, on what, with
which result, and [docs/REPRODUCE.md](docs/REPRODUCE.md) explains how to
repeat it.

## More

- [docs/REPLAY.md](docs/REPLAY.md): how recording, checkpoints and replay work
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): crates and data flow
- [docs/AARCH64.md](docs/AARCH64.md): the architecture-specific details
- [docs/DESIGN_NOTES.md](docs/DESIGN_NOTES.md), [docs/SPIKES.md](docs/SPIKES.md): decisions and early experiments
- [docs/RELEASE_NOTES.md](docs/RELEASE_NOTES.md): draft notes for a source release candidate
- [SPEC.md](SPEC.md): the original design document, kept as history; it differs from what shipped

## License

MIT, see [LICENSE](LICENSE).

# Changelog

## Unreleased

Changes since commit `e91fbd7`.

### Engine

- A seek, step or continue reports a new position after the replay has
  reached it and its registers match the recording. A failed move leaves the
  session where it was.
- A seek outside the recording is an error.
- A recording that runs to the program's exit ends in a final point that
  carries the exit code.
- Signal delivery, thread or process creation and `exec` stop a recording
  with a typed `Unsupported` error that names the event.
- Checkpoints are direct children of the debugger and are killed and reaped
  by their owner.
- Step budget, deadline, cancellation and checkpoint cap are recording
  options.
- The engine owns breakpoints, by line and by symbol. Line stepping, `next`
  and continue in both directions are decided from the recorded trace and
  reached with one seek.
- `verify` checks every recorded point with one attempt each, checkpoint
  steps included.
- `print` reads file-scope variables.
- Fixed: a system call is one recorded step. The point after an `svc` used
  to be recorded twice, so step numbers depended on where checkpoints fell.
- Fixed: a live `stepi` over a system call reports a completed step, and the
  next `stepi` runs the next instruction.
- Fixed: a recorded target runs in its own process group, so a terminal
  resize, Ctrl-C or Ctrl-Z no longer reaches it or its checkpoints, and a
  signal sent from outside to a checkpoint or replay process is discarded
  instead of failing the seek.
- Fixed: a checkpoint whose pid could not be read, or whose breakpoints
  could not be put back, is killed and reaped.

### Tests

- Strict replay test over every example that records.
- `examples/obs_state.c` with a committed table of expected variable,
  register and flag values, checked through the recorder.
- The program generator has a compile-and-run lane and a record-and-replay
  lane, plus runs with deliberate defects that must be reported.
- Benchmark harness with short and long example programs.
- Tests for seek results, unsupported events, budgets, process cleanup and
  breakpoints.
- Tests that send signals to a session's processes before and during
  seeks and verification.
- Fixtures that start a thread, call `exec` and crash, each rejected with
  its typed error.

### CLI and web UI

- The REPL and the web UI share one session type and report the same step,
  PC, line and values.
- The web server binds to loopback, requires a per-launch token, checks
  `Host` and `Origin`, and serves source files by id from a fixed list.
- Session states `initializing`, `stopped`, `exited` and `failed`; every
  state carries a sequence number.
- Building for a target other than AArch64 Linux stops with a message that
  says what is needed.
- `chronos` logs warnings and errors only; `-v` or `CHRONOS_LOG=chronos=info`
  adds the informational events.
- Fixed: `list file:LINE` and `x/<n>` in `chronos debug` accept any number
  without an arithmetic overflow.

### Docs and build

- README built around a recorded reverse session.
- New: `docs/ENGINE.md`, `docs/TESTING.md`, `docs/REPRODUCE.md`.
  `docs/UI_API.md` covers access rules, source ids and error codes.
- Rust pinned to 1.97.0; every cargo command uses `--locked`.
- `make verify` is a list of named lanes with one log each; CI is set up to run
  the same lanes and keep the logs.

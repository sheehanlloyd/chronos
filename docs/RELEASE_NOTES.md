# Release notes — draft

**Status: draft for a source-first release candidate.** No version has been
tagged, no release has been created and no binaries are built or published.
Whether to tag, what to call it, and whether to publish or sign anything is
the repository owner's decision; nothing in this file should be read as that
decision having been made. The crate version in `Cargo.toml` is still 0.1.0.

This is a research project. These notes describe a change of *accuracy*, not
of maturity: the code and the documents were brought into agreement with each
other and with what was actually run.

## Scope

Chronos is a reverse-execution debugger for single-threaded C programs built
`-O0 -g` on AArch64 Linux: record by single-stepping from `main`, checkpoint
by an injected `clone`, go back by cloning the nearest checkpoint and
replaying forward. It has a REPL (`chronos replay`), a loopback web UI
(`chronos ui`) and a forward-only debugger (`chronos debug`). Details and
limits: [README](../README.md), [ENGINE_CONTRACT.md](ENGINE_CONTRACT.md),
[STATUS.md](STATUS.md).

## What changed since `e91fbd7`

`e91fbd7` is the public state an engineering review was written against. The
review found the code sound and the claims ahead of the evidence: the README
described a state digest with a stack window and full PSTATE and elsewhere
said neither was included; the fidelity check skipped checkpoint steps,
sampled every 7th point and retried mismatches; and the documents used
absolute wording that no test supported. The changes are grouped by the
review's work items as the commit history labels them.

### Engine (A1–A4)

- **A1, positions.** A seek, step or continue reports a new position only
  after the replay reached it by completed instructions and its registers
  matched the first run. A failed move leaves the session where it was.
  Out-of-range seeks are errors, not clamped. A recording that ends in the
  program's exit has a final point with no state to read.
- **A2, unsupported events and refusals.** Signal delivery, thread or process
  creation, `exec` and unknown traps stop a recording with a typed
  `Unsupported` error instead of being counted as instructions. The import
  check's messages say that it is a list of names and not a sandbox.
- **A3, lifecycle and budgets.** Every process the engine creates is a direct
  child of the debugger and is killed and reaped by its owner. Step budget,
  deadline, cancellation, checkpoint cap and an observation memory budget are
  explicit options with defined behaviour at the limit.
- **A4, breakpoints and line stepping.** The engine owns breakpoints (line
  and symbol), with a stated definition of a hit and of the addresses a line
  covers. Line steps in both directions, `next` over calls, and continue in
  both directions are decided from the recorded trace and then reached by
  one seek.
- **Verification.** `verify` checks every recorded point by default, strictly
  (one attempt), including checkpoint steps and their neighbours. The
  boundary skip and the retries are gone.
- [ENGINE_CONTRACT.md](ENGINE_CONTRACT.md) states all of this, with the test
  for each section.

### Evidence (B1–B4)

- The Rust toolchain is pinned to 1.97.0 (`rust-toolchain.toml`).
- A self-checking observation fixture (`examples/obs_state.c`) with a
  committed table of expected variable, register and flag values, and three
  independent checks of that table (B2).
- The program generator is split into a compile/run smoke lane, which does
  not record or replay and says so, and a replay lane over a narrow class of
  programs with generator-computed expectations, plus known-bad self-tests
  (B3).
- A benchmark harness with labelled host description and clean/stress modes
  (B4).
- **State of the wiring at the commit carrying these notes:** the replay
  lane, the engine-driven fixture check and the benchmark talk to the
  recorder through one interface, and in this tree no recorder is attached to
  it. Those tools therefore report "engine oracle not wired" and exit with
  status 2; the five `b2_obs_state_engine` tests are ignored. Attaching the
  recorder is in progress separately. [EVIDENCE.md](EVIDENCE.md) is the
  authority on the current state and on any results.

### UI and command line (C1–C4)

- **C1, access.** The server binds loopback only, requires a per-launch
  token, checks `Host` and `Origin`, and serves source files only by opaque
  id from a fixed list under permitted directories.
- **C2, breakpoints.** The web backend and the REPL use the engine's
  breakpoint list; nothing is kept beside it.
- **C3, state.** Session state is what the engine acknowledged: explicit
  `initializing`, `stopped`, `exited` and `failed` states, stop reasons taken
  from the engine's outcome, sequence numbers, "unavailable" instead of zeros
  where there is nothing to read. A mock backend is always labelled.
- **C4, one session model and a live test.** The REPL and the live backend
  share one `Session` type. A test drives the real `chronos ui` launcher over
  HTTP and the real `chronos replay` with a piped script and compares them.
  Screenshots and a clip of a live session are in `docs/img/`.
- The build error for unsupported targets names the requirement and points
  to the README's Linux ARM64 VM section.
- [UI_API.md](UI_API.md) is the wire contract.

### Documentation and reproducibility (D1–D4)

- **D1.** The README starts with a scripted `chronos replay` session on the
  deterministic `loop_counter` fixture and shows the output that session
  printed, the web UI launch line, one refused target and one unsupported
  event with their real messages.
- **D2.** README, [REPLAY.md](REPLAY.md), [STATUS.md](STATUS.md),
  [ARCHITECTURE.md](ARCHITECTURE.md), [DESIGN_NOTES.md](DESIGN_NOTES.md) and
  [AARCH64.md](AARCH64.md) now say what is compared (registers at checked
  points) and what is not (memory, FP/SIMD, TLS, kernel state), that system
  calls are re-executed with their side effects, and that the import check is
  a list. Statements that vDSO clocks were handled by single-stepping, and
  that syscalls were cancelled on replay, were wrong and are corrected.
  `SPEC.md` is kept as design history with a table of differences.
- **D3.** [REPRODUCE.md](REPRODUCE.md): prerequisites, native ARM64, ARM64 VM
  on Apple Silicon, full-system emulation on x86-64, and a table of the
  configurations actually tested. "Kernel 5.10+" is replaced by "developed
  and tested on 6.8; older kernels untested".
- **D4.** `make verify` is a list of named lanes with `--locked` everywhere
  and a log per lane; CI installs the pinned toolchain, runs one step per
  lane on a native ARM64 runner, uploads the logs on every run, and has an
  x86-64 job for the host-only checks.

## Supported configuration

- Linux on AArch64 with glibc. Developed and tested on Ubuntu 24.04, kernel
  6.8, gcc 13.3.0, glibc 2.39. Other kernels, distributions and compilers
  are untested.
- Rust 1.97.0 (pinned), dependencies from the committed `Cargo.lock`.
- Targets: one process, one thread, C, `gcc -g -O0 -fno-omit-frame-pointer
  -mbranch-protection=none`, dynamically linked.
- Not supported: x86-64 (rejected at build time), macOS (use an ARM64 Linux
  VM).

## Known issues and limitations

- **Registers only.** Replay is compared with the first run on x0–x30, SP,
  PC and NZCV, at the target of each move and, under `verify`, at every
  recorded point. Memory contents, FP/SIMD registers, TLS and system
  registers and kernel state are not compared. A divergence in memory is
  noticed only when it reaches a register at a checked point. Matching
  observations are evidence about those registers at those points, not proof
  of equivalent execution.
- **System calls are re-executed on replay, with their side effects.**
  Output is written again; anything that depends on state outside the
  process's private memory (file offsets, time, pids, sockets) can differ.
  System-call results are not recorded.
- **The import check is a fixed list of names.** It is not a sandbox and not
  nondeterminism detection. A raw `svc`, an unlisted function or a library
  call on the target's behalf passes it. Shared memory is not detected.
- **Evidence so far is from emulation.** Every run for this branch was made
  in an ARM64 guest under QEMU software emulation. Nothing has been run on
  ARM64 hardware for this branch. Behaviour that depends on real hardware
  (single-step timing, caches, pointer authentication, performance) is
  unconfirmed.
- **`-O0` only.** Optimised code and DWARF location lists are not supported.
- **Single-threaded, single-process only; no signals.** These stop a
  recording.
- **Bounded recordings.** 5,000,000 instructions at most; checkpoints stop
  after 1024, after which seeks get slower with distance. Recordings are not
  saved to disk.
- **The replay lane and the engine-driven fixture check are not attached to
  the recorder in this tree** (see above). `make verify` fails at those lanes
  until they are; it does not skip them.
- The REPL's `fidelity` command checks every 7th point plus the checkpoint
  boundaries, not every point.
- No `finish`; `print` has no arithmetic or calls.
- Timings under emulation say nothing about hardware. No performance claim
  is made.

## How to verify

On AArch64 Linux: `make verify` (lanes and logs are described in the
[README](../README.md#verifying)). On any other Linux host:
`make host-check`. How to get an AArch64 Linux system, including on a Mac or
an x86-64 machine: [REPRODUCE.md](REPRODUCE.md). CI runs the same lanes and
keeps their logs as artifacts.

## What was run for this draft

Everything below was run on 2026-12-25. "Guest" is the emulated ARM64 guest
and "host" its x86-64 host, both described in
[REPRODUCE.md](REPRODUCE.md#tested-configurations). The code under `crates/`,
`tests/`, `fuzz/`, `bench/`, `ui/` and the C sources in `examples/` are
identical in commit `ea5f0b5` and in the commit that adds this file; the
commits in between change documentation, the Makefile, CI and scripts only.

| Check | Where | Commit | Result |
|---|---|---|---|
| All workspace test executables (40, including doc tests), cross-built on the host and run in the guest | guest | `ea5f0b5` | exit 0: 323 tests passed, 0 failed, 10 ignored. Ignored: the `soak` measurement, the five `b2_obs_state_engine` tests (no engine attached), two that only print pinned values, two doc examples |
| `cargo fmt --check` | host | `d5e5376` | exit 0 |
| `cargo clippy --locked --all-targets --all-features --target aarch64-unknown-linux-gnu -- -D warnings` | host (cross) | `d5e5376` | exit 0 |
| Smoke lane, `chronos-fuzz --lane smoke --duration 60` | guest | `ea5f0b5` | exit 0: 11 programs generated, 11 compiled and ran. Not a replay check |
| Replay lane, `chronos-fuzz --lane replay --curated` | guest | `ea5f0b5` | **exit 2, INCOMPLETE**: engine not attached, nothing recorded or replayed |
| Known-bad, `--lane replay --seeds 1,2,3 --known-bad expected-mark`, `observation`, `replay` | guest | `ea5f0b5` | **exit 2, INCOMPLETE** for each, same reason |
| The README's `chronos replay` session, the three refused targets, `chronos ui` (launch line, `/api/state`, `/api/capabilities`, 401 without token, one seek, exit 0 on SIGINT, no process left) | guest | `ea5f0b5` binary; replay session and refusals repeated at `d5e5376` | output as shown in the README |
| Fresh clone: `git clone`, examples built in the guest, `chronos-dwarf` (all tests), `chronos-record` (`m6_reverse`, `m6_refusal`, `a5_strict_replay`), `chronos-cli` (`c4_live_smoke`), the README session, `make host-check` | guest and host | `d5e5376` | all exit 0; the clone's work tree stayed clean |
| `make host-check` | host | `d5e5376` | exit 0 |
| CI workflow file | host | `d5e5376` | parsed as YAML only |

**Not run:**

- `make verify` as a single command, anywhere. The guest has no Rust
  toolchain, so its lanes were run as the underlying commands listed above;
  with the engine not attached, the `replay-curated` and `known-bad` lanes
  would fail it.
- The CI workflow. It has not been pushed, so neither job has executed; the
  toolchain install script was run only on the x86-64 host, where the pinned
  toolchain was already present.
- Anything on native ARM64 hardware for this branch.
- `make stress`, `make bench`, the `soak` measurement, the gdb cross-check of
  the observation table, and the browser tests in `ui/tests/`, as part of
  this draft. (Results from other runs, if any, are in
  [EVIDENCE.md](EVIDENCE.md).)
- Any kernel other than 6.8, any container, any VM product on Apple Silicon.

# Status

What Chronos does today, sorted into four lists: **works**, **refused**,
**not implemented**, **not measured**.

How to read "works": a test with the given name exists in this tree and
exercises the behaviour. Whether and where that test was run, and how it
ended, is recorded in [EVIDENCE.md](EVIDENCE.md) and in
[RELEASE_NOTES.md](RELEASE_NOTES.md#what-was-run-for-this-draft); so far every
run for this branch was in an emulated ARM64 guest, not on ARM64 hardware
([REPRODUCE.md](REPRODUCE.md#tested-configurations)). "Works" here never
means more than what the named test checks.

Scope for everything below: one process, one thread, AArch64 Linux, C built
with `gcc -g -O0 -fno-omit-frame-pointer -mbranch-protection=none`.

## Works

| Behaviour | Test (under `crates/` unless noted) |
|---|---|
| Launch under ptrace with address-space randomisation off, read registers, run to exit | `chronos-ptrace/tests/m1_process_control.rs` |
| Load-base resolution for PIE and non-PIE binaries | `chronos-dwarf/tests/m2_translation.rs` |
| `BRK` breakpoints, single-step, step-over without PC adjustment (forward debugger) | `chronos-core/tests/m3_breakpoints.rs` |
| Line table across several compilation units, source breakpoints, `step`/`next` (forward debugger) | `chronos-dwarf/tests/m4_line_table.rs`, `chronos-core/tests/m4_source_*.rs` |
| Backtrace from `.eh_frame`, `print` of locals, parameters, structs through pointers | `chronos-core/tests/m5_backtrace.rs`, `m5_variables.rs` |
| Recording from `main` to a source line or to exit; a recording that ends in exit has a final point with nothing to read | `chronos-record/tests/a1_seek_truth.rs` |
| `seek` reaches the requested step; out-of-range is an error, not a clamp | `a1_seek_truth.rs` |
| A seek whose replay dies, stops on a signal, cannot be read, or shows different registers fails and leaves the session where it was | `a1_seek_truth.rs` |
| Strict verification of every recorded point (registers only), checkpoint boundaries included, on `loop_counter`, `recursion`, `counter_read`, `use_after_free` | `chronos-record/tests/a5_strict_replay.rs` (`strict_every_point_*`) |
| Reverse step shows `counter` decreasing in `loop_counter`; reverse continue lands on the line of the write in `use_after_free` | `chronos-record/tests/m6_reverse.rs` |
| A direct `mrs` timer read replays the recorded value | `m6_reverse.rs::counter_read_replays_identical_timer_value` |
| Line stepping in both directions, `next` over calls, source identity by file and line | `chronos-record/tests/a4_breakpoints.rs` |
| Engine-owned breakpoints: line and symbol, several addresses per line, duplicates, removal, ambiguous file names, hit counts | `a4_breakpoints.rs`, `chronos-cli/tests/c2_breakpoints.rs` |
| Step budget, deadline, cancellation, checkpoint cap, digest-only fallback | `chronos-record/tests/a3_lifecycle.rs` |
| No process left behind after failed, cancelled or repeated seeks, or after the session ends | `a3_lifecycle.rs`, `chronos-cli/tests/c4_live_smoke.rs` |
| `chronos ui` through the real launcher: token, state, breakpoints, reverse continue, seek; `chronos replay` with a piped script reports the same step, PC, line and values | `chronos-cli/tests/c4_live_smoke.rs` |
| Session states over the API: initializing, stopped at the end of the recording, exited, failed | `chronos-cli/tests/c3_session_state.rs` |
| Server access rules (loopback, token, Host and Origin checks), source ids, error codes, sequence numbers, seek queueing — against the mock backend | `chronos-server/tests/http_api.rs` (runs on any host) |
| The observation fixture's expected table matches the program itself | `tests/tests/b2_obs_state.rs` (runs on any host with gcc) |

## Refused

Chronos stops with an error instead of producing a session. Messages are in
the [README](../README.md#what-chronos-refuses).

| Case | When | Test |
|---|---|---|
| Target imports a listed clock function (`clock_gettime`, `gettimeofday`, `time`, …) | Before launch | `chronos-record/tests/m6_refusal.rs`, `a2_unsupported.rs::import_refusals_say_what_the_check_is` |
| Target imports a listed input function (`read`, `fgets`, `fread`, `recv`, `getrandom`, …) | Before launch | same |
| Signal delivery during the recorded region, including a crash | At that step | `a2_unsupported.rs::a_signal_raised_during_recording_is_rejected_by_name` |
| Thread or process creation during the recorded region | At that step | `a2_unsupported.rs::a_fork_during_recording_is_rejected_by_name` |
| More than 5,000,000 instructions before the stop line or exit | At the limit | `a3_lifecycle.rs::step_budget_is_a_clean_error` (with a small budget) |
| Any target other than AArch64 Linux | At build time | `scripts/check_unsupported_target.sh` (CI job `host-check`) |
| In the web UI, any of the above | The session is `failed` and shows the engine's message | `c3_session_state.rs`, `c4_live_smoke.rs` |

The import check is a list of names, not a sandbox: a raw `svc`, a function
not on the list, or a library making the call all pass it.

## Not implemented

- Multi-threaded or multi-process targets.
- Signals (recording or replaying delivery).
- Recording system-call results or input. Replay re-executes system calls
  with their side effects; output is written again.
- Reading files, sockets, clocks or random numbers in the recorded region
  (refused when the import is on the list, otherwise undetected).
- Restoring file offsets across checkpoints.
- Detecting shared memory.
- Comparing memory, FP/SIMD registers, TLS or kernel state during replay.
- Optimised code, DWARF location lists, C++ or other languages.
- `finish` in the reverse REPL and the live web UI; arithmetic and function
  calls in `print`; watchpoints.
- Options on the command line for the checkpoint interval, checkpoint cap or
  step budget.
- Saving a recording to disk. A recording lives as long as the `chronos`
  process.
- Attaching to a running process.
- Building or running on x86-64 or on macOS.

## Not measured

- Anything on ARM64 hardware for this branch: **not run yet**. The CI job is
  defined; its first result will be added to [EVIDENCE.md](EVIDENCE.md).
- Kernels other than 6.8, distributions other than Ubuntu 24.04, compilers
  other than gcc 13.3.
- Performance on hardware. Timings taken under emulation do not transfer.
- Programs larger than the fixtures and the generated programs; long
  recordings near the step budget.
- Behaviour under memory pressure with many checkpoints.
- Whether the registers-only comparison would notice a given kind of memory
  divergence; only the injected faults in the tests are known to be caught.
- Running in containers, or in any VM product on Apple Silicon.

## Evidence tooling

The generated-program replay lane, the observation fixture check through the
engine, the known-bad self-tests and the benchmark harness are described in
[EVIDENCE.md](EVIDENCE.md), which also says which of them have been run
against the real recorder and with what result. `make verify` includes the
replay lane and the known-bad self-tests; if the recorder is not attached to
the tooling, those lanes exit with status 2 ("incomplete") and `make verify`
fails rather than passing without them.

# Testing

What each test lane checks, the command that runs it, and the latest
results. Every number here is in a file under `evidence/`.

Tested on Ubuntu 24.04 ARM64, kernel 6.8, under QEMU on an x86_64 host (4
cores, 6 GB, glibc 2.39, gcc 13.3.0, rustc 1.97.0). All results and timings
below come from that guest; each result file records the kernel and
platform it was produced on. [REPRODUCE.md](REPRODUCE.md) has the setup.

## Lanes

`make verify` runs these in order on AArch64 Linux and writes one log per
lane to `target/evidence/`. CI runs the same list on a native arm64 runner (`ubuntu-24.04-arm`).

| Lane | Command | Checks |
|---|---|---|
| `versions` | `bash scripts/versions.sh` | records kernel, rustc, cargo, gcc and glibc versions |
| `fmt` | `cargo fmt --check` | formatting |
| `clippy` | `cargo clippy --locked --all-targets --all-features -- -D warnings` | lints, warnings are errors |
| `examples` | `make -C examples` | the C fixtures build |
| `test` | `cargo test --locked --workspace` | unit tests and the integration tests that drive real processes |
| `fuzz-smoke` | `cargo run --locked -p chronos-fuzz -- --lane smoke --duration 60` | generated C programs compile and run |
| `replay-curated` | `cargo run --locked -p chronos-fuzz -- --lane replay --curated` | twelve generated programs recorded, inspected and verified at every step |
| `known-bad` | `cargo run --locked -p chronos-fuzz -- --lane replay --seeds 1,2,3 --known-bad <mode>` for `expected-mark`, `observation`, `replay` | a wrong expected value, a damaged variable and a damaged replay are each reported |

`make host-check` runs on any Linux host with gcc: formatting, the
`chronos-server`, `chronos-tests`, `chronos-fuzz` and `chronos-bench`
tests, a syntax check of `ui/dist/app.js`, and the build message for other
targets.

## Integration tests

Run one file with `cargo test -p <crate> --test <name>`.

| Crate | Tests | Checks |
|---|---|---|
| `chronos-ptrace` | `process_control` | launch, register read at entry, run to exit; the target's process group; a checkpoint with a signal pending or an unreadable child pid |
| `chronos-dwarf` | `translation`, `line_table`, `die_types` | address translation for PIE and non-PIE builds, line tables, variable and type information |
| `chronos-core` | `breakpoints`, `source_breakpoints`, `source_stepping`, `syscall_step` | live breakpoints, stepping by instruction and by line, `stepi` over a system call |
| `chronos-core` | `backtrace`, `variables` | unwinding and `print` |
| `chronos-record` | `replay_fidelity`, `replay_soak` | the strict replay check (below); `replay_soak` repeats it on several threads (`CHRONOS_SOAK_RUNS=5 CHRONOS_SOAK_THREADS=4 cargo test -p chronos-record --test replay_soak soak -- --ignored`) |
| `chronos-record` | `seek`, `reverse`, `breakpoints`, `step_count` | seek results, reverse stepping and continue, engine breakpoints, one step per instruction at every checkpoint interval |
| `chronos-record` | `refusal`, `unsupported_events` | refused imports; a signal, a crash, a child process, a thread and `exec` each stop a recording with a typed error |
| `chronos-record` | `outside_signals` | signals sent from outside to a session's processes: seeks and the strict check still pass, a recording in progress is rejected |
| `chronos-record` | `lifecycle`, `memory_fault` | budgets, cancellation and process cleanup; the test-only memory fault |
| `chronos-cli` | `breakpoints`, `session_state`, `live_smoke` | the web UI backend on real recordings; `chronos ui` over HTTP |
| `chronos-server` | `http_api` | HTTP API, access rules and error codes against the mock backend |
| `chronos-tests` | `smoke`, `obs_state`, `obs_state_engine` | the test harness; the expected-value table; what the debugger shows (below) |
| `chronos-fuzz` | `replay_lane`, `replay_engine` | the replay lane with a scripted engine; a pinned seed and the known-bad modes through the recorder |
| `chronos-bench` | `bench_runner` | the measurement loop and report files with a scripted engine |

## Strict replay check

`crates/chronos-record/tests/replay_fidelity.rs` records each fixture and
rebuilds every execution point once by replay: stride 1, first and last
point and every checkpoint step included, one attempt per point. A point
passes when x0–x30, SP, PC and NZCV equal the recording. The test computes
the expected number of points in each class from the checkpoint steps and
requires the report to match.

```
cargo test -p chronos-record --test replay_fidelity -- --nocapture
```

Results (`evidence/strict/<fixture>.json`): 9 of 9 fixtures pass.

| Fixture | Steps | Checkpoints | Points checked | Mismatching fields | Acquisition errors |
|---|---|---|---|---|---|
| `loop_counter` | 1,006 | 16 | 1,007 | 0 | 0 |
| `recursion` | 101 | 2 | 102 | 0 | 0 |
| `counter_read` | 8 | 1 | 9 | 0 | 0 |
| `use_after_free` | 1,821 | 29 | 1,822 | 0 | 0 |
| `obs_state` | 4,157 | 65 | 4,158 | 0 | 0 |
| `global_state` | 2,903 | 46 | 2,904 | 0 | 0 |
| `cross_file` | 10 | 1 | 11 | 0 | 0 |
| `same_name` | 19 | 1 | 20 | 0 | 0 |
| `exit_code` | 20 | 1 | 21 | 0 | 0 |
| total | 10,045 | 162 | 10,054 | 0 | 0 |

Of the 10,054 points, 153 are at a checkpoint step, 153 just before one
and 162 just after one. `exit_code` is recorded to the program's exit;
`counter_read` reads the timer register.

Four tests in the same file inject a fault into `loop_counter` and require
the check to fail (`evidence/strict/*_fails_strict*.json`):

| Test | Fault | Reported as |
|---|---|---|
| `persistently_wrong_observation_fails_strict` | x5 misread at step 503 on every read | 1 failed point, 1 mismatching field |
| `corrupted_replay_fails_strict` | a bit of x27 flipped in the replay process after step 503 | 9 failed points |
| `unavailable_state_fails_strict_as_an_acquisition_error` | every state read at step 503 fails | 1 failed point, 1 acquisition error, 0 mismatches |
| `intermittent_mismatch_fails_strict_and_diagnostic_only_reports_it` | x5 misread at step 503 on the first read only | fails in each of 3 strict runs; a run allowed 3 attempts reports 1 retry and is not a strict pass |

## What the debugger shows

`tests/tests/obs_state_engine.rs` records `examples/obs_state.c` and
compares what `print` and the register view show with a committed table,
`tests/fixtures/obs_state.expect.json`: two globals, a stack local, a loop
variable, three fields of a heap object, and x9, x10, x11 and the NZCV
flags at five labels in an assembly routine. The table is generated from a
model of the program (`tests/tests/obs_state.rs`), and
`tests/tools/obs_state_gdb_check.py` compares it with GDB.

```
cargo test -p chronos-tests --test obs_state_engine -- --nocapture
gdb -q -batch -x tests/tools/obs_state_gdb_check.py
```

Results (`evidence/obs_state/*.json`):

- The recording is 4,157 steps. All 62 arrivals in the table are observed
  by two routes, forward continue from step 0 and a seek from the end: 836
  field comparisons, 0 disagreements.
- With the checkpoint interval set to 17, 16 and 149, an arrival falls at,
  just before and just after a checkpoint step: 836 comparisons and 0
  disagreements in each run.
- Recorded to exit, the recording is 6,467 steps and ends with exit code 0.
  A read at the final point returns the "no live state" error.
- Each of the 14 observed fields is damaged in the replayed process, one at
  a time: 14 of 14 are caught. The 7 variables are caught by the table
  comparison; the 3 registers and 4 flags are caught by the engine, which
  refuses to move to the step.
- Changing one field of a correct observation makes the comparison report
  exactly that field, for each of the 14.

## Generated programs

`chronos-fuzz --lane smoke` generates C programs, compiles them and runs
them. `--lane replay` generates programs with the checksum at two to four
marked lines, the exit code and the output known in advance; for each seed
it compiles and runs the program, records it, compares the printed checksum
at each mark, and runs the strict check over every step.

```
cargo run -p chronos-fuzz -- --lane replay --curated --summary-json evidence/replay/curated.json
cargo run -p chronos-fuzz -- --lane replay --seed-range 1000..1100 --duration 3300 --summary-json evidence/replay/stress-1000.json
```

| Run | Seeds | Passed | Steps recorded | Marked values compared | Points verified | Mismatches |
|---|---|---|---|---|---|---|
| curated (`evidence/replay/curated.json`) | 12 | 12 | 57,807 | 41 | 57,819 | 0 |
| stress, seeds from 1000, 1100, 1200, 1300 (`evidence/replay/stress-*.json`) | 81 | 81 | 396,086 | 331 | 396,167 | 0 |

The curated run took 1,409 s. `make stress` runs seeds 0 to 2000.
`--known-bad <mode>` plants a defect and passes only when it is reported:
`expected-mark` (a wrong expected value), `observation` (a bit of the
checksum flipped in the replayed process), `replay` (a register bit flipped
during replay) and `standalone` (a wrong expected output). A failing
seed writes `replay-seed-<seed>/` with the program, the first differing
step, the toolchain versions and a command that repeats it.

## Benchmark

`chronos-bench` records a fixture, then times seeks to random steps and
reverse-continues to a rarely hit breakpoint (sparse) and to one hit on
every loop iteration (dense). It writes every sample to `samples.csv` and
the percentiles and machine description to `summary.json`.

```
cargo run --release -p chronos-bench -- --fixture short --environment "<machine>"
cargo run --release -p chronos-bench -- --fixture long --iterations 2 --seek-samples 32 --reverse-samples 16 --checkpoint-interval 512 --environment "<machine>"
```

`--mode stress --concurrency 4` runs three more recorders alongside. Each
run's command is in `evidence/bench/<run>/command.txt`. Results in the
QEMU guest (`evidence/bench/<run>/summary.json`). An iteration is one
recording followed by its seeks and reverse-continues; the seek and
reverse-continue columns are p50 / p95 over all of a run's samples:

| Run | Iterations | Steps | Checkpoints held | Recording | Seek | Reverse-continue, sparse | Reverse-continue, dense |
|---|---|---|---|---|---|---|---|
| `bench_short-clean` | 5 | 230 | 4 | 538 steps/s | 39 / 67 ms | 34 / 44 ms | 37 / 67 ms |
| `bench_short-stress` | 5 | 230 | 4 | 673 steps/s | 32 / 64 ms | 30 / 37 ms | 32 / 64 ms |
| `bench_long-clean` | 2 | 327,727 | 641 | 683 steps/s | 281 / 593 ms | 55 / 76 ms | 397 / 590 ms |
| `bench_long-stress` | 1 | 327,727 | 641 | 1,420 steps/s | 260 / 476 ms | 47 / 63 ms | 176 / 380 ms |

The recording rate is the median of the five iterations for `bench_short`,
the lower of the two (683 and 689 steps/s) for `bench_long-clean`, and the
one recording of `bench_long-stress`. `bench_short` uses the default
checkpoint interval of 64 and `bench_long` uses 512. Seek time follows the distance from the nearest earlier
checkpoint: in `bench_long-clean`, 21 ms and 26 ms for targets 12 steps
past a checkpoint, 494 ms and 645 ms for targets 507 steps past. The 641
checkpoints of `bench_long` total 51,280 kB resident, and the debugger
peaks at 79,024 kB. No process was left after any iteration of any run.

## Regenerating the results

With `CHRONOS_EVIDENCE_DIR=$PWD/evidence` set, `replay_fidelity` and
`obs_state_engine` write their counts as JSON. The replay lane writes its
file with `--summary-json` and the benchmark writes into `--out-dir`.
`evidence/summary.json` collects the totals from those files, and
`python3 scripts/plot_results.py` redraws the charts in `docs/img/` from
`evidence/bench/`.

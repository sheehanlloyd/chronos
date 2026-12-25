# Evidence

What has been checked about Chronos, by which test, with which command, and
what the last run showed. Every number on this page was produced by the
command next to it and is committed in raw form under `evidence/`.

## Where the numbers come from

**Everything below was run in a software-emulated AArch64 machine, not on
AArch64 hardware.**

| | |
|---|---|
| Machine | QEMU `virt` guest, CPU model `max`, 4 cores, 6 GB, software emulation (TCG, no KVM), on an x86_64 host |
| Guest kernel | Linux 6.8.0-155-generic aarch64 (Ubuntu 24.04) |
| C library | glibc 2.39 |
| C compiler | gcc 13.3.0 (`-g -O0 -fno-omit-frame-pointer -mbranch-protection=none`) |
| Rust | rustc 1.97.0, cross-compiled on the host for `aarch64-unknown-linux-gnu` |
| Real AArch64 hardware | **NOT RUN here.** No result on this page has been reproduced on a physical machine. |

What emulation does and does not change:

- Correctness results (a replayed register equals the recorded one, a printed
  variable equals the table) depend on the instruction stream and the kernel's
  ptrace interface, both of which the emulator implements. They are still
  labelled "emulated", because behaviour that depends on real hardware
  single-step timing or on a particular CPU cannot show up here.
- Timing results describe the emulator. Guest code runs very roughly 10 to 20
  times slower than native, and single-stepping under ptrace is slowed by a
  different factor again. No timing on this page says anything about real
  hardware.

Each results file carries what the guest reports about itself (kernel
release, platform vendor `QEMU`, CPU implementer `0x00`, which is QEMU's
software CPU model). A guest cannot see the machine underneath it, so the
x86_64 host is stated in the benchmark reports through `--environment`.

Nothing else was running in the guest while these ran, except where a run is
described as started alongside another.

## The engine interface the tools use

`tests/src/engine.rs` defines two traits, `Engine` and `Session`, with the
operations the evidence tooling needs. `attached_engine()` returns:

- on AArch64 Linux, `real::ChronosEngine`, a thin adapter over
  `chronos_record::Recorder`. It passes on what the engine reports and adds
  no retries, defaults or smoothing;
- on any other host, a placeholder whose `record` fails with "engine oracle
  not wired: not run on this architecture". Tools then exit with code 2, and
  tests that need the engine are reported as *ignored*, never as passed.

A scripted fake (`engine::fake`) tests the tooling's own logic on any host.

## B1. Strict replay verification

**Claim.** For every fixture that is supposed to record, replay rebuilds the
recorded register state (x0 to x30, SP, PC, NZCV) at *every* execution point:
stride 1, with the first point, the last point, every checkpoint step and its
two neighbours included, and one reconstruction per point. Any mismatch, or
any failure to obtain a point's state, fails the lane. Nothing is retried.

This is a statement about registers. Memory is not compared (see "What is
not observed").

**Test.** `crates/chronos-record/tests/replay_fidelity.rs`: tests
`strict_every_point_*` (nine fixtures) and `gate_*` (four).

**Command.**

```
cargo test -p chronos-record --test replay_fidelity -- --nocapture
# here: CHRONOS_EVIDENCE_DIR=$PWD/evidence /opt/armvm/vm-test.sh -p chronos-record --test replay_fidelity -- --nocapture
```

**Last observed result (emulated).** 13 passed, 0 failed, 1 ignored (the
diagnostic); 298 s for the test binary. Raw: `evidence/strict/*.json`.

| Fixture | Steps | Checkpoints | Points checked | start | checkpoint | before | after | interior | final | Mismatching fields | Acquisition errors | Retries |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `loop_counter` | 1,006 | 16 | 1,007 | 1 | 15 | 15 | 16 | 959 | 1 | 0 | 0 | 0 |
| `recursion` | 101 | 2 | 102 | 1 | 1 | 1 | 2 | 96 | 1 | 0 | 0 | 0 |
| `counter_read` | 8 | 1 | 9 | 1 | 0 | 0 | 1 | 6 | 1 | 0 | 0 | 0 |
| `use_after_free` | 1,821 | 29 | 1,822 | 1 | 28 | 28 | 29 | 1,735 | 1 | 0 | 0 | 0 |
| `obs_state` | 4,157 | 65 | 4,158 | 1 | 64 | 64 | 65 | 3,963 | 1 | 0 | 0 | 0 |
| `global_state` | 2,903 | 46 | 2,904 | 1 | 45 | 45 | 46 | 2,766 | 1 | 0 | 0 | 0 |
| `cross_file` | 10 | 1 | 11 | 1 | 0 | 0 | 1 | 8 | 1 | 0 | 0 | 0 |
| `same_name` | 19 | 1 | 20 | 1 | 0 | 0 | 1 | 17 | 1 | 0 | 0 | 0 |
| `exit_code` | 20 | 1 | 21 | 1 | 0 | 0 | 1 | 18 | 1 | 0 | 0 | 0 |
| **total** | **10,045** | **162** | **10,054** | **9** | **153** | **153** | **162** | **9,568** | **9** | **0** | **0** | **0** |

The number of points per class is asserted, not only printed: the test
computes it independently from the checkpoint steps, requires the engine's
report to equal it, and requires points checked = steps + 1.

`exit_code` is recorded to the program's exit, so its final point is a
terminal point; it is checked by requiring replay to exit there with the
recorded status. `counter_read` exercises the timer-read path (a recorded
`CNTVCT_EL0` value is put back on replay), but its recording is only 8 steps
long.

**The lane can fail.** Four tests inject a fault into the engine and require
the strict lane to fail (fixture `loop_counter`, 1,007 points per pass). Raw:
`evidence/strict/gate_*.json`.

| Test | Fault | Strict result |
|---|---|---|
| `gate_a_persistently_wrong_observation_fails_strict` | x5 is misread at one step, on every read | Fails: 1 failed point, 1 mismatching field (`x5`), 0 acquisition errors, 0 retries. With three attempts allowed it still never matches (3 mismatches, 2 retries). |
| `gate_a_corrupted_replay_fails_strict` | a bit of x27 is flipped in the replay process itself at step 503 | Fails: 9 failed points, steps 503 to 511, which is from the damage up to the last step before the next checkpoint (512). |
| `gate_b_unavailable_state_fails_strict_as_an_acquisition_error` | every state read at one step fails | Fails: 1 failed point, **1 acquisition error, 0 mismatches**. The unavailable state is not compared and is not treated as zeroes. |
| `gate_c_intermittent_mismatch_fails_strict_and_diagnostic_only_reports_it` | x5 is misread at one step, on the first read only | Fails in each of three fresh recordings, identically (same step, field and flipped bits): 1 failed point, 1 mismatch, 0 retries. |

**Retries are diagnostic only.** In `gate_c` the same intermittent fault is
also run with up to three attempts per point. That run is reported as
"DIAGNOSTIC (up to 3 attempts; not a strict-lane result): 1 point(s) matched
after 1 retries, 0 point(s) never matched", and the test asserts that it does
**not** pass the strict lane. The only other place where attempts are
repeated is `diagnostic_retry_report` in the same file. It is ignored by
default, asserts nothing about the outcome, and prints the retry count per
fixture:

```
CHRONOS_DIAG_ATTEMPTS=3 cargo test -p chronos-record --test replay_fidelity diagnostic_retry_report -- --ignored --nocapture
```

Last observed (emulated, run while the replay-lane stress pass below was also running): all nine fixtures, 10,054 points, 0 retries. Every point matched on its first attempt.

Repeated *strict* passes under load (no retries; a stress measurement, not a
gate) are `a5_strict_replay.rs::soak`:

```
CHRONOS_SOAK_RUNS=5 CHRONOS_SOAK_THREADS=4 cargo test -p chronos-record --test a5_strict_replay soak -- --ignored --nocapture
```

Last observed (emulated, 5 runs on each of 4 threads, started while four replay-lane processes were also running, with a guest load average of about 8 on 4 cores): 58,800 points across `loop_counter`, `recursion`, `counter_read` and `use_after_free` (880 at a checkpoint, 880 just before one, 960 just after one), 0 mismatches, 0 acquisition errors, 1,729 s.

**Observed along the way.** Two recordings of the same fixture do not hold
identical register values: in `loop_counter`, x5 (which the program never
writes) had a different 64-bit value at the same step in each of three
recordings. Replay is always compared with the recording it came from, so
this does not affect any result here, but recordings cannot be compared with
each other.

## B2. What the debugger shows

**Claim.** At every named point of `examples/obs_state.c`, what the debugger
shows equals a table of values known in advance: the text `print` gives for
two globals, a stack local, a loop variable and three fields of a heap
object, and the register and flag values at five labels in a hand-written
assembly routine.

The table (`tests/fixtures/obs_state.expect.json`) does not come from the
replay routine. It is kept honest three ways, none of which involve Chronos:
a model of the program in Rust must reproduce the committed JSON byte for
byte; a build with `-DOBS_TRACE` prints the state at every arrival and
`b2_obs_state` compares that with the table; and
`tests/tools/obs_state_gdb_check.py` has GDB stop at every point on AArch64
and compares variables, registers and flags. The program also checks its own
final values and exits non-zero if any is wrong.

**Test.** `tests/tests/b2_obs_state_engine.rs` (seven tests).

**Command.**

```
cargo test -p chronos-tests --test b2_obs_state_engine -- --nocapture
# here: CHRONOS_EVIDENCE_DIR=$PWD/evidence /opt/armvm/vm-test.sh -p chronos-tests --test b2_obs_state_engine -- --nocapture
```

**Last observed result (emulated).** 7 passed, 0 failed; 639 s for
the test binary. Raw: `evidence/b2/*.json`.

`recording_matches_the_table_at_every_named_point`: the recording is 4,157
steps. All 62 arrivals in the table were found (9 single points, 48 loop
iterations, 5 probe labels), and each was observed by two routes: breakpoint
and forward continue from step 0, and a seek to the step from the end of the
recording. 836 field comparisons, 0 disagreements. Strict verification of the
same recording: 4,158 points, 0 mismatches, 0 acquisition errors, 0 retries.

Comparisons by field (both routes together):

| Field | Kind | Comparisons |
|---|---|---|
| `obs_global` | global, 64-bit | 114 |
| `obs_marker` | global, 32-bit | 114 |
| `obs_local` | stack local | 114 |
| `node->id`, `node->delta`, `node->acc` | heap object fields | 112 each |
| `i` | loop variable (stack) | 96 |
| `x9`, `x10` | registers at probe labels | 10 each |
| `x11` | register at one probe label | 2 |
| N, Z, C, V | flags at probe labels | 10 each |

Arrivals by the boundary class of their step, at the default checkpoint
interval of 64: 57 interior, 2 at a checkpoint, 1 just before one, 1 just
after one, 1 at the final step.

`points_at_and_next_to_checkpoint_boundaries_match_the_table`: the fixture is
recorded three more times with the checkpoint interval chosen so that a loop
arrival falls exactly on a checkpoint step (interval 17, arrival `loop_body#9` at step 2142), one step before one
(interval 16, arrival `loop_body#8` at step 2095) and one step after one (interval 149, arrival `loop_body#11` at step 2236). Each run observes all
62 arrivals by both routes: 836 comparisons and 0 disagreements each. Strict
verification is not repeated in this test.

`step_zero_shows_the_initial_globals`: at step 0, `obs_global` prints 7 and
`obs_marker` prints 0. (The locals are not initialised yet at step 0, so they
are not compared there.)

`recording_to_exit_ends_at_a_terminal_point_with_the_known_exit_code`:
recorded to exit, the recording is 6,467 steps and ends with exit
code 0. At the terminal point `print` and the register read both return the
typed "no live state" error, and the session holds no live process. One step
earlier, `obs_global` prints the program's final value, 1756462706745837610.

`a_disturbed_replay_fails_strict_verification`: with a bit of x0 flipped in
the replay process at step 2078, strict verification fails, and step 2078 is
the first differing step.

### Each observed field, damaged on purpose

`real_damage_to_each_observed_field_is_caught` damages the replayed process
for real, one field at a time, and requires the damage to be caught and
attributed to that field. 14 of 14 were caught. Of the 14 damaged steps, 9 were
interior steps, 3 were at a checkpoint step and 2 just before one.

| Fields | How the damage is done | What catches it | Caught |
|---|---|---|---|
| 7 variables | Engine fault: a bit of the variable's stored value is flipped in the memory of the replayed process at an arrival (`FaultPlan::CorruptMemoryAt`, test-only). | **The table comparison.** The engine compares registers only, so it still moves to the step. `print` then shows the wrong value, and the comparison reports that variable and no other, by both routes. | 7 of 7 |
| 3 registers (x9, x10, x11) | Engine fault: a bit of the register is flipped in the replayed process as it arrives at the probe label (`FaultPlan::CorruptReplayAt`). | **The engine.** It refuses to move to the step ("replay diverged ... x9 is 0x4, the recording has 0x5") and stays where it was. The table comparison never gets a state to look at. | 3 of 3 |
| 4 flags (N, Z, C, V) | Engine fault: an operand of the flag-setting instruction is changed one step before the probe label and changed back on arrival, so the instruction really computes different flags and nothing else is left different. | **The engine.** It refuses to move to the label and names `nzcv` with the expected bit differing (N, Z, C: `0x80000000` replayed, `0x60000000` recorded; V: `0x0` replayed, `0x90000000` recorded). | 4 of 4 |

So for registers and flags it is not the table comparison that stops a wrong
value from being shown. The engine's own check does, earlier. That the
comparison would also catch them is shown separately, and is labelled for
what it is:

`comparator_self_test_reports_exactly_the_changed_field` is a **comparator
self-test, not an engine fault.** The state the real engine shows at two real
arrivals is changed in one field *after* it was read, for each of the 14
fields, and the comparison must report exactly that field. 14 of 14.

After each engine fault is disarmed, the same arrival is required to read
clean again.

### What is not observed

Neither the engine's replay check nor these tests look at:

- floating-point and SIMD registers (V0 to V31, FPCR, FPSR);
- thread-local storage and system registers (TPIDR_EL0 and others);
- PSTATE bits other than N, Z, C and V;
- memory, except the seven named variables at the named points. The rest of
  the stack, the heap and the data segment are never compared. A replay whose
  memory is wrong is noticed by the engine only if the difference reaches a
  general register at a step that is checked. The memory fault above shows
  this directly: the engine moves to the damaged step without complaint;
- kernel-side state: file descriptor offsets, signal state, memory mappings,
  files on disk;
- in the table comparison, general registers other than x9, x10 and x11 at
  the probe labels. (Strict verification does compare all 31.)

## B3. Generated programs

`chronos-fuzz` has two lanes that must not be confused.

**Smoke lane** (`--lane smoke`, the default). Generates programs that use
clocks, random bytes, file reads and more, compiles them and runs them. **It
does not record or replay anything**, and says so in its report. It checks
the generator and the compiler flags, and nothing about Chronos.

**Replay lane** (`--lane replay`). Generates bounded programs of the kind the
recorder supports, with the checksum at two to four marked lines, the final
checksum, the exit code and the output computed in advance by the generator.
For each seed it compiles the program, runs it and compares exit code and
output, records it with the real recorder up to the final mark, goes to each
marked line and compares the printed checksum, and runs strict verification
(every step, one attempt). Each program is recorded once with the engine's
own checkpoint interval to learn its length, then recorded again with the
smallest interval from 16 up that keeps it within 800 checkpoints. That keeps
verification affordable; in these runs it meant a checkpoint every 16 steps
for all but one program (every 32 for that one). `--checkpoint-interval` fixes the interval instead.

**Required lane: the twelve curated seeds.**

```
cargo run -p chronos-fuzz -- --lane replay --curated --summary-json evidence/replay/curated.json
# here: /opt/armvm/vm-run.sh chronos-fuzz --lane replay --curated --verbose --summary-json evidence/replay/curated.json
```

**Last observed result (emulated).** 12 of 12 seeds passed, 0 failed. 57,807 steps recorded in total (from 428 to 10,402 per program), 41 marked values compared, 57,819 points verified strictly: 12 start, 3,607 at a checkpoint, 3,607 just before one, 3,619 just after one, 46,962 interior, 12 final. 0 mismatching fields, 0 acquisition errors, 0 retries. Every kind of generated snippet occurs in at least 5 of the seeds. The run took 24 minutes, with nothing else running in the guest. Raw: `evidence/replay/curated.json`.

**The lane can fail.** `fuzz/tests/b3_replay_engine.rs` runs the pinned seed
11 through the real recorder (428 steps, 3 marks, 429 points verified), and
then each engine-backed known-bad mode twice:

```
cargo test -p chronos-fuzz --test b3_replay_engine -- --nocapture
cargo run -p chronos-fuzz -- --lane replay --repro 11 --known-bad expected-mark   # or: observation, replay
```

| Mode | Defect | Caught by | Observed (both runs identical) |
|---|---|---|---|
| `expected-mark` | the generator's value at the first mark is replaced by a wrong one; the engine is untouched | observe stage | step 34: `chk` expected ...731, shown ...730 |
| `observation` | a bit of `chk` is flipped in the replayed process's memory at the first mark | observe stage | step 34: `chk` expected ...730, shown ...731 |
| `replay` | a bit of x0 is flipped in the replay process halfway through | verify stage | step 214: x0 recorded 0x2, replayed 0x3 |

Each failure writes `replay-seed-<seed>/` with `case.c`, `artifact.json`
(seed, failing stage, first differing step, expected and actual, compiler
command, version, target and flags, rustc version, git commit) and
`repro.txt`. Last observed (emulated): 2 passed, 0 failed, 62 s.
A `standalone` known-bad mode also exists; it needs no engine.

**Broader stress pass.** Seeds from 1000 upward, in four ranges at once: four `chronos-fuzz`
processes in the guest, each with a time budget, so every recorder also ran
under the load of the other three (and, for part of the time, of the soak
and diagnostic runs above).

```
chronos-fuzz --lane replay --seed-range 1000..1100 --duration 3300 --summary-json evidence/replay/stress-1000.json
chronos-fuzz --lane replay --seed-range 1100..1200 --duration 3300 --summary-json evidence/replay/stress-1100.json
chronos-fuzz --lane replay --seed-range 1200..1300 --duration 3300 --summary-json evidence/replay/stress-1200.json
chronos-fuzz --lane replay --seed-range 1300..1400 --duration 1500 --summary-json evidence/replay/stress-1300.json
```

**Last observed result (emulated).** 81 seeds ran (seeds 1000 to 1026, 1100 to 1121, 1200 to 1223, 1300 to 1307): 81 passed, 0 failed. 396,086 steps recorded, 331 marked values compared, 396,167 points verified strictly (24,299 at a checkpoint, 24,306 just before one, 24,376 just after one, 323,024 interior, 81 start, 81 final). 0 mismatching fields, 0 acquisition errors, 0 retries. Raw: `evidence/replay/stress-*.json`.

The aim was a few hundred seeds. Under emulation strict verification costs
about 25 ms per step, so this is what fitted in the time budgets above. Each
range was run in seed order until its budget ran out; every seed that was
started ran to completion and is counted, and none was dropped or rerun.

Limits: the lane compares one variable at a handful of lines per program,
plus the registers strict verification covers. The generated programs are a
narrow class by design; a pass says nothing about programs outside it.

## Defect found and fixed: a system call took two recorded steps

**Test.** `crates/chronos-record/tests/b1_step_count.rs`. Six tests. Three of
them failed before the fix and were kept as the record of the defect; they
pass now, unchanged. Two are controls, and one was added with the fix (the
same recording at checkpoint intervals 1, 2, 5, 7, 16 and 64).

```
cargo test -p chronos-record --test b1_step_count -- --nocapture
```

**Last observed result (emulated).** 6 passed, 0 failed, 120 s.

**What happened.** The engine contract says step N is the state after exactly
N completed instructions, and that a system call is one step. Recordings
showed otherwise: the point after every `svc` was recorded twice, with
identical registers, and if a checkpoint happened to be taken at the first of
the two, the second never arrived. The stop codes, read from the kernel while
stepping `obs_state`, are: the step over the `svc` ends with `SIGTRAP`,
`si_code` `SI_USER`, at the next instruction with `PSTATE.SS` clear (the step
trap still pending); the next single-step ends with `SIGTRAP`, `TRAP_TRACE`,
at the same PC with `PSTATE.SS` set, and no instruction has run. Each stop was
counted as a step. Writing the registers re-arms the step, and taking a
checkpoint writes them, which is why a checkpoint made the second stop
disappear.

**The fix.** Recording and replay take the pending step trap as part of the
`svc` step, and require it to be a step trap with the PC unchanged
(`finish_svc_step` in `crates/chronos-record/src/recorder.rs`).

| Observation | Before the fix | After the fix |
|---|---|---|
| `obs_state`, checkpoint every 64 (the default) | 4,160 steps, 3 system-call steps, and 3 points whose state is identical to the point before: steps 51, 1247, 1270, each right after a system call | 4,157 steps, 3 system-call steps, no repeated point |
| `obs_state`, checkpoint every 7 | 4,159 steps | 4,157 steps |
| `obs_state`, checkpoint every 5 | 4,158 steps | 4,157 steps |
| `obs_state`, checkpoint every 1, 2, 16 | not measured | 4,157 steps each, and the same PC at every step as with every 64 |
| `use_after_free`, checkpoint every 64 and every 2 | 1,824 and 1,822 steps | 1,821 and 1,821 steps |
| generated program, seed 5, checkpoint every 64, 32, 16, 7 | 6,210, 6,210, 6,209, 6,209 steps (measured once, with a test that is not kept) | 6,207 steps with every 16 (the curated run); the other intervals were not re-run |
| `loop_counter` (no system call in the recorded region), every 64, 16, 5, 1 | same recording each time; no repeated point | the same |

**What it changes.**

- Step numbers are instruction counts, and are comparable between recordings
  made with different checkpoint settings.
- Every recording that contains a system call is renumbered: each step after
  a system call moves down by one per call before it. Every number on this
  page was measured after the fix.
- Replay was consistent with whichever recording was made before the fix and
  is consistent now; the strict result in B1 did not depend on it.

## B4. Measurements

**Every number in this section was measured under QEMU software emulation on
an x86_64 host. None of them describes real AArch64 hardware, and none is a
performance claim.** They show that the measurement works and what the costs
depend on, not how large the costs are on a real machine.

`chronos-bench` records a fixture, then measures seeks to a seeded set of
random steps and reverse-continues from the end of the recording to a
breakpoint that is hit rarely (`sparse`) and to one that is hit on every loop
iteration (`dense`). It also reports the checkpoint processes the session
holds, the debugger's peak resident memory, and whether any process is left
after the session closes. Output per run, under
`evidence/bench/<fixture>-<mode>/`: `samples.csv` (every raw sample),
`summary.json` (command line, budgets, host description including the
emulation verdict, percentiles) and `command.txt` (the command as typed, and
the guest's load before the run). Percentiles are nearest-rank over the raw
samples.

**Budgets.** `bench_short` (230 steps) ran with the tool's defaults: 5
iterations, each recording afresh, with 64 seeks and up to 32 reverse-continues
per breakpoint kind. `bench_long` is 327,727 steps, and one recording of it
takes four to eight minutes under emulation, so it ran with 2 iterations in
clean mode and 1 in stress mode, and with 32 seeks and 16 reverse-continues
per breakpoint kind. The fixture itself was not shortened.

`bench_long` was recorded with `--checkpoint-interval 512`. With the engine's
default interval of 64, the cap of 1,024 checkpoints is reached after 65,536
steps, and a seek past the last checkpoint replays from it. That
configuration was **NOT RUN**. `bench_short` used the engine default.

**Clean** means one recorder, with the guest lock held (`VM_LOCK=1`) and a
guest load average of about 1 before and after. **Stress** means the measured
recorder plus three more that record the same fixture in a loop.

| Run (all emulated) | Iterations | Steps | Recording time p50 | Steps/s p50 | Seek p50 / p95 | Reverse-continue, sparse p50 / p95 | Reverse-continue, dense p50 / p95 | Checkpoint processes | Their summed RSS | Debugger peak RSS | Cleanup |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `bench_short`, clean | 5 | 230 | 0.4 s | 538 | 39 ms / 67 ms (n=320) | 34 ms / 44 ms (n=5) | 37 ms / 67 ms (n=80) | 4 | 0.3 MB | 3.2 MB | clean: 0 processes left (5 of 5 iterations checked) |
| `bench_short`, stress (4 recorders) | 5 | 230 | 0.3 s | 673 | 32 ms / 64 ms (n=320) | 30 ms / 37 ms (n=5) | 32 ms / 64 ms (n=80) | 4 | 0.3 MB | 3.2 MB | clean: 0 processes left (5 of 5 iterations checked) |
| `bench_long`, clean | 2 | 327,727 | 475.6 s | 683 | 281 ms / 593 ms (n=64) | 55 ms / 76 ms (n=16) | 397 ms / 590 ms (n=32) | 641 | 50.1 MB | 77.2 MB | clean: 0 processes left (2 of 2 iterations checked) |
| `bench_long`, stress (4 recorders) | 1 | 327,727 | 230.8 s | 1,420 | 260 ms / 476 ms (n=32) | 47 ms / 63 ms (n=8) | 176 ms / 380 ms (n=16) | 641 | 50.1 MB | 77.2 MB | clean: 0 processes left (1 of 1 iterations checked) |

How to read the table:

- **Seek and reverse-continue latency follow the distance from the nearest
  earlier checkpoint, not the length of the recording.** In the long clean run
  a seek cost about 10 ms plus roughly 1 ms per replayed step: 21 ms and
  26 ms for a target 12 steps past a checkpoint, 494 ms and 645 ms for one 507
  steps past (`samples.csv`). The short and the long fixture differ mainly because their
  checkpoint intervals differ (64 and 512).
- **Sparse against dense says little about sparseness here.** In `bench_long`
  the sparse line is reached every 40,963 steps. With a checkpoint every 512
  steps, each sparse hit happens to lie 26 to 47 steps after a checkpoint, so
  those reverse-continues are cheap. The dense hits lie anywhere within an
  interval. `bench_short` has one sparse hit, so one sample per iteration.
- **The stress runs were faster than the clean runs** for the measured
  recorder: `bench_long` recorded at 1,420 steps/s with three other recorders
  running and at 683 steps/s alone, and `bench_short` at 673 steps/s and 538.
  Extra load does not make real hardware faster. The cause was not
  established. It is one more reason to read these timings as the behaviour of
  the emulator and nothing else.
- **Checkpoints are whole processes.** 641 were held for `bench_long` at
  interval 512, each about 80 kB resident. Their pages are shared
  copy-on-write, so the summed figure overstates distinct memory.
- **Cleanup.** After every iteration of every run, no process was left behind
  once the session was closed. After the stress runs the three load recorders
  and their targets were gone as well.
- The long clean run's two recordings took 476 s and 480 s; with two
  iterations the p50 and p95 columns are just those two values.

**NOT RUN:** any of this on real AArch64 hardware; `bench_long` with the
engine's default checkpoint interval; `bench_long` with the default five
iterations.

## Commands

```
# tooling self-tests, any host with gcc (engine tests show as ignored off AArch64)
cargo test -p chronos-tests -p chronos-fuzz -p chronos-bench

# independent cross-check of the obs_state table (AArch64, needs gdb)
gdb -q -batch -x tests/tools/obs_state_gdb_check.py

# required lane (AArch64 Linux)
cargo test -p chronos-record --test replay_fidelity
cargo test -p chronos-tests --test b2_obs_state_engine
cargo test -p chronos-fuzz --test b3_replay_engine
cargo run -p chronos-fuzz -- --lane replay --curated

# one step per instruction at every checkpoint interval (see "Defect found and fixed")
cargo test -p chronos-record --test b1_step_count

# diagnostic and stress (never a gate)
CHRONOS_DIAG_ATTEMPTS=3 cargo test -p chronos-record --test replay_fidelity diagnostic_retry_report -- --ignored --nocapture
CHRONOS_SOAK_RUNS=5 CHRONOS_SOAK_THREADS=4 cargo test -p chronos-record --test a5_strict_replay soak -- --ignored --nocapture
cargo run -p chronos-fuzz -- --lane replay --seed-range 1000..1400 --duration 3600

# smoke lane: compile and run only, does NOT exercise record or replay
cargo run -p chronos-fuzz -- --lane smoke --duration 60

# benchmark
cargo run --release -p chronos-bench -- --fixture short --environment "<what this machine is>"
cargo run --release -p chronos-bench -- --fixture long --checkpoint-interval 512 --environment "<what this machine is>"
cargo run --release -p chronos-bench -- --fixture long --checkpoint-interval 512 --mode stress --concurrency 4 --environment "<what this machine is>"
```

Set `CHRONOS_EVIDENCE_DIR` to a directory to have the tests write their
counts as JSON. That is how the files under `evidence/` were produced.

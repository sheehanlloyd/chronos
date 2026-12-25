# Engine contract

What the record/replay engine (`chronos-record`) promises, and what it does not.
Everything here is implemented in `crates/chronos-record/src/recorder.rs` and
checked by the tests named in each section (`crates/chronos-record/tests/`).
Nothing here is aspirational: if the code and this file disagree, that is a bug.

## 1. Execution points

A recording is a sequence of execution points numbered `0..=total_steps()`.

- **Step 0** is the first recorded point: the target stopped at the breakpoint
  the engine places in `main` (after the prologue).
- **Step N** is the state after exactly N instructions have completed since
  step 0. One instruction is one hardware single-step that the kernel reports
  as completed. A system-call instruction (`svc`) is one step; the kernel runs
  the call to completion inside it. The step count and the PC at every step do
  not depend on where checkpoints are taken.
- **Step `total_steps()`** is the final recorded point. How the recording ended
  is `recording_end()`:
  - `StopLocation` — execution reached the requested `file:line`. The final
    point is live.
  - `Exited { code }` — the target exited. The final point is a **terminal
    point**: there is no process there.

A point is *valid* only if the engine got there by completed instructions. If a
step ends in anything else (section 6), recording stops with an error and replay
fails the operation. The step counter never moves past a stop that was not a
completed instruction.

## 2. State: what a checkpoint holds, and what is observed

### Complete state versus checkpoint state

A checkpoint is a clone of the target process (`clone` injected into the target,
with `CLONE_PARENT` so the clone is a direct child of the debugger). It is a
snapshot of some things and a shared view of others:

| | In a checkpoint |
|---|---|
| Anonymous and private memory (stack, heap, data, code) | Private copy (copy-on-write) |
| General registers, SP, PC, PSTATE | Restored to the values at the checkpoint step |
| FP/SIMD registers, TLS pointer | Inherited by the clone; not checked |
| Open file descriptions (file offsets, flags) | **Shared** with the process it was cloned from |
| Shared mappings (`MAP_SHARED`, shared files) | **Shared** |
| Process identity (pid, parent pid) | **Different** from the first run |
| Kernel state outside the process (files on disk, time, other processes, sockets, pipes) | **Not captured** |

So a checkpoint reproduces a run only as far as the run depends on private
memory and registers. A replay re-executes every system call for real: a write
happens again, a read sees the shared offset, `getpid` returns a different value.
The engine does not record or virtualise system-call results. The only recorded
nondeterministic inputs are reads of the generic timer registers
(`CNTVCT_EL0`, `CNTPCT_EL0`, `CNTFRQ_EL0`) by `mrs`: the value read in the first
run is written into the destination register after the same step on replay.

### Observed state

`Observation { step, regs: [u64; 31], sp, pc, nzcv }` is what the engine records
for every live step of the first run and what it compares on replay.

- Covered: x0–x30, SP, PC, and the NZCV flags (PSTATE bits 31..28).
- Not covered: other PSTATE bits, FP/SIMD registers, TLS and other system
  registers, memory contents, kernel state.

Matching observations therefore mean "the registers a program can compute with
are the same". They do not prove memory is the same. A memory difference is
caught only once it reaches a register.

Storage: every live step keeps PC, SP, the frame pointer and a 64-bit digest of
the observation (32 bytes per step). The complete observation (280 bytes per
step) is kept while it fits `RecordOptions::observation_budget_bytes` (default
64 MiB, about 240,000 steps); later steps have the digest only.
`observation_mode()` says which applies (`Full` or `Prefix { full_steps }`),
`recorded_observation(step)` returns the complete observation if kept, and
`recorded_digest(step)` returns the digest for any live step. At the default
step budget of 5,000,000 the trace alone is 160 MB.

`observe()` reads the current position's observation from the live process. A
failed read is an error; it never returns zeros.

Tests: `a1_seek_truth.rs`, `a3_lifecycle.rs::observation_budget_falls_back_to_digests`.

## 3. Position and reads

`position()` is `Live { step }` or `Exited { step, code }`.

At a live position, `inferior()` gives a read view of the process for
`backtrace`, locals, registers and memory, and `pc()`, `source_row()`,
`registers()`, `print()`, `observe()` and `select_frame()` work directly.
`print` resolves a name to a local or parameter of the selected frame first and
then to a file-scope variable (preferring the frame's own compilation unit).
The engine gives out
no mutable handle to the process: running it directly would move it away from
`current_step()`. (`Inferior` still has a few state-changing methods that take
`&self`, such as `set_registers`; callers must not use them on a session.)

At the terminal point there is nothing to read. `inferior()`, `select_frame()`,
`pc()`, `registers()`, `source_row()`, `print()`, `observe()` and
`recorded_digest(total)` all
return `RecordError::NoLiveState { step, code }`, and
`recorded_observation(total)` is `None`. The last live point is
`total_steps() - 1`.

A fresh recording is positioned at its final point.

Test: `a1_seek_truth.rs::recording_that_ends_in_exit_has_a_terminal_final_point`.

## 4. Moving

Every move goes through one path: clone the nearest checkpoint at or before the
target, single-step the clone forward, and check it.

A position is **published** (it becomes `current_step()` and the process reads
come from) only when all of these hold:

1. every replay step completed one instruction, with the same rule as recording;
2. if the target is the terminal point, the last step was the process exiting
   with the recorded status — and an exit anywhere else, or with another status,
   is a failure;
3. at a live target, the candidate's observation equals the first run's at that
   step (field by field, or by digest beyond the observation budget).

If any of these fails, the candidate process is killed and reaped, the call
returns an error, and **the session stays exactly where it was**: same
`current_step()`, same live process. There is no "failed" session state and no
`reset()`; the previous position is always preserved.

The check in (3) is made at the target step, not at every step passed on the
way.

### Operations

| Call | Result |
|---|---|
| `seek(step)` | Moves to `step`. `step > total_steps()` is `OutOfRange { requested, total }`; nothing is clamped. Seeking to the current step does nothing. |
| `stepi()` | `Moved { step }`, or `EndOfRecording` at the final step (no move). |
| `reverse_stepi()` | `Moved { step }`, or `StartOfHistory` at step 0 (no move). |
| `forward_step()` | To the next point whose source location is known and differs from the current one. Enters callees that have line information. |
| `forward_next()` | Same, but points inside functions called from the current frame are skipped. |
| `reverse_step()` | To the start of the previous source line (below). Enters callees. |
| `reverse_next()` | Same, but does not stop inside callees. |
| `reverse_continue()` / `forward_continue()` | Section 5. |

A line move that finds nothing moves to the end of history in its direction and
says so: `StartOfHistory` (session at step 0) or `EndOfRecording` (session at
the final step).

**Source identity is `(file path, line)`.** Two points are on the same line only
if both the file and the line number match, so a call into another file that
happens to use the same line number is a stop. Points whose PC has no line
information (libc, PLT stubs), or line 0, are never stops and are passed over.

**Reverse line steps land where the line began.** Going backward from the
current point the engine finds the nearest point with a known, different source
location, then keeps going back while points belong to the same run of that
location, and lands on the first one. Points without line information do not
break a run.

**`next` and frame depth.** Frame depth is the canonical frame address (CFA)
computed from the unwind rule at each recorded PC and the recorded SP or frame
pointer. A point is "inside a callee" when its CFA is lower than the reference
frame's. For `reverse_next` the run being landed on also ignores points deeper
than itself, so a line containing a call is one run: head, call, tail. A point
with no unwind information has unknown depth and is treated as not deeper. From
the terminal point there is no current frame, so `reverse_next` behaves like
`reverse_step`.

Line stepping and continue decide where to go from the recorded PC/SP trace and
then seek there once; they do not replay to search.

Tests: `a1_seek_truth.rs` (seek points, range, ends, failed seeks),
`a4_breakpoints.rs::crossing_files_at_the_same_line_number_is_a_stop`,
`a4_breakpoints.rs::reverse_next_does_not_stop_inside_callees_but_reverse_step_does`.

## 5. Breakpoints

The engine owns breakpoints. They are sets of addresses compared with the
recorded PC; no instruction is patched.

- `add_breakpoint(file, line) -> BreakpointId`
  - `file` is a path as written in the debug information, or trailing path
    components of one (normally just the file name). A name matching more than
    one source file is `AmbiguousFile { file, candidates }`.
  - **Addresses covered:** take the line table in address order with one row per
    address (the last row emitted for that address); group it into maximal runs
    of consecutive rows with the same file and line; the breakpoint covers the
    address of the first `is_stmt` row of each run for this file and line. A
    line the compiler emitted in several pieces has several addresses.
  - If the line has no code, the next line in that file with code is used and
    `BreakpointInfo::line` reports it. If there is none: `NoCodeAt`.
  - Adding a location that already has a breakpoint returns the existing id.
- `add_breakpoint_symbol(name) -> BreakpointId` — a breakpoint at exactly the
  address of an ELF symbol (a function entry, before its prologue, or a label in
  hand-written assembly). An undefined name is `NoSuchSymbol`. Adding the same
  symbol twice returns the existing id. A symbol breakpoint and a line
  breakpoint are always distinct breakpoints.
- `remove_breakpoint(id)` — an unknown id, including one already removed, is
  `NoSuchBreakpoint`. Ids are never reused.
- `breakpoints()` — `BreakpointInfo { id, file, line, symbol, addrs, hits }` in
  creation order. `file` is the path from the debug information (empty, with
  line 0, for a symbol breakpoint). `hits` is the number of recorded points
  whose PC is one of `addrs`, over the whole recording.

**A hit at step S means the PC at point S is one of the breakpoint's addresses**:
the line is about to execute, none of it has run yet.

- `reverse_continue()` finds the latest hit **strictly before** the current step.
- `forward_continue()` finds the earliest hit **strictly after** the current step.
- Both return `Breakpoint { id, step }` with the session at `step` (the lowest
  id if several breakpoints match). With no hit they move to the end of history
  in their direction and return `StartOfHistory` (session at step 0) or
  `EndOfRecording` (session at the final step). A hit and a no-hit are always
  distinguishable.
- The terminal point has no PC and is never a hit.

Tests: `a4_breakpoints.rs` (recursion, several addresses, add/remove, duplicates,
invalid ids, ambiguous names).

## 6. Supported targets

Supported, and what the tests exercise:

- AArch64 Linux, one process, one thread.
- C built as in `examples/Makefile`: `gcc -g -O0 -fno-omit-frame-pointer
  -mbranch-protection=none`, dynamically linked, with the toolchain's default
  PIE setting. ASLR is disabled for the target at launch.
- Recording starts at `main` and ends at a source location or at exit.

**Launch to `main` is not recorded.** The engine sets a breakpoint in `main` and
lets the target run to it (`Inferior::resume`, which passes over syscall stops
and benign events and rejects thread or process creation). Whatever the loader
and libc start-up did is simply part of the first checkpoint. Only from step 0
on is every instruction single-stepped and classified.

**Stops after a single-step**, and what the engine does with each:

| Stop | Meaning | Action |
|---|---|---|
| `SIGTRAP`, `si_code` `TRAP_TRACE` | instruction completed | step counted |
| `SIGTRAP`, `si_code` `SI_USER`, and the instruction was `svc` | system call returned | step counted, once (below) |
| process exited | exit system call | recording ends with a terminal point; in replay, legal only as the recorded final step with the same status |
| signal-delivery stop (any signal, including a crash such as `SIGSEGV`) | a signal is about to be delivered | `Unsupported { event: Signal(n) }` |
| clone / fork / vfork event | thread or process created | `Unsupported { event: ProcessCreation }`; the new process is killed and reaped |
| exec event | new program image | `Unsupported { event: Exec }` |
| target's own `brk`, hardware breakpoint, syscall stop, other ptrace event, other `SIGTRAP` | not a completed instruction | `Unsupported` with the matching event |
| killed by a signal from outside | process gone | `Unsupported { event: Killed(n) }` when recording, `Divergence` in replay |

**A stepped `svc` stops twice, and is one step.** The kernel reports the
return from the call (`SI_USER`) and leaves the step trap pending (`PSTATE.SS`
clear); the next single-step takes that trap (`TRAP_TRACE`) before any
instruction runs. Recording and replay take the pending trap as part of the
`svc` step and require that it is a step trap and that the PC did not move;
anything else is `Unsupported`.

**The import check.** Before launching, the engine refuses
(`RecordError::Refused`) a target whose dynamic imports include a name from two
fixed lists: vDSO clock functions (`clock_gettime`, `gettimeofday`, `time`, ...)
and input functions (`read`, `fgets`, `fread`, `recv`, `getrandom`, ...). This is
a list of named imports known to break replay. It is not a sandbox and it is not
nondeterminism detection: a raw `svc`, a function not on the list, or a library
making the call on the target's behalf all pass. A target that passes the check
and still behaves differently on replay is caught only if the difference reaches
an observed register at a step the engine checks (the target of a seek, or every
point under `verify`).

Tests: `a2_unsupported.rs`, `m6_refusal.rs`, `b1_step_count.rs` (one step per
instruction at every checkpoint interval).

## 7. Budgets and limits

`RecordOptions` (defaults in brackets), used by `record_with` and
`record_until_with`; `record` and `record_until` use the defaults.

| Option | At the limit |
|---|---|
| `checkpoint_interval` [64] | A checkpoint is taken at step 0 and every `interval` steps. 0 is rejected. |
| `max_checkpoints` [1024] | No more checkpoints are taken. `checkpoint_cap_reached()` becomes true. Seeks beyond the last checkpoint replay from it, so their cost grows linearly with the distance. 0 is rejected. |
| `max_steps` [5,000,000] | `StepBudgetExceeded`; no session. |
| `deadline` [none] | Wall-clock limit for the recording: `DeadlineExceeded`; no session. |
| `observation_budget_bytes` [64 MiB] | Later steps keep a digest only (section 2). |
| `cancel` | Section below. |

`options()` returns the options used. `stats()` returns total steps, checkpoints
held, whether the cap was reached, timer reads, system-call steps, the
observation mode and trace size.

**Cancellation.** `RecordOptions::cancel` (also `cancel_token()` on a session)
is a flag another thread can set. Recording and every replay loop check it
before each instruction and return `Cancelled`. A cancelled recording leaves no
session; a cancelled seek, step, continue or verification leaves the session at
its previous position. The operation that reports the cancellation clears the
flag; `CancelToken::reset()` withdraws a request that no operation reported.

**Process lifetime.** Every process the engine creates — the target, each
checkpoint, each replay candidate — is a direct child of the debugger and is
owned by a handle that kills it and waits for it on drop. That covers normal
drop of the session, every error path while recording, failed and cancelled
seeks, and the replacement of the live process by a successful seek. A process
the target itself creates is killed and reaped when the engine rejects the
event. A session at a live position holds exactly `checkpoint_count() + 1`
processes (at the terminal point, just the checkpoints); `processes()` lists
their pids.

All calls on a `Recorder` must come from the thread that created it; the kernel
ties traced processes to the tracing thread.

Tests: `a3_lifecycle.rs`.

## 8. Verification

`verify(VerifyOptions { stride, mode, include_boundaries })` checks replay
against the first run and returns a `FidelityReport`. For each selected point it
builds a candidate exactly as a seek would and compares its observation with the
recorded one. It never moves the session.

- Points: every `stride`-th step from 0, plus — with `include_boundaries`
  (default) — step 0, the final step, each checkpoint step and the steps just
  before and after it. Defaults: stride 1, strict, boundaries included.
- `Strict`: one attempt per point; any mismatch or acquisition error fails.
- `Diagnostic { max_attempts }`: more attempts allowed; a point passes if any
  attempt matches, but every failed attempt is listed and `retries` counts the
  extra attempts.
- Report: `points_checked`, `by_boundary` (count per `BoundaryClass`),
  `mismatches` (`step, boundary, field, expected, actual, attempt`),
  `acquisition_errors` (`step`, message — the replay did not complete cleanly or
  the read failed), `retries`, `failed_points`, `passed()`,
  `first_failed_step()`, `first_attempt_clean()`.
- `boundary_class(step)` is `Start`, `Final`, `Checkpoint`, `BeforeCheckpoint`,
  `AfterCheckpoint` or `Interior`, in that order of precedence.
- The only error `verify` returns is `Cancelled`.

`verify_fidelity(stride)` remains as a thin wrapper: a strict pass with
boundaries, returning the first failed step.

Earlier versions skipped checkpoint steps and retried mismatches up to six
times, on the grounds that checkpoint creation disturbs the state transiently
and that replay is occasionally nondeterministic under load. Neither is done any
more, and measurement does not support either claim for the observed state:

- `a5_strict_replay.rs::soak`, strict, stride 1, boundaries included, four
  threads each recording and verifying at the same time, five rounds:
  58,860 points checked across `loop_counter`, `recursion`, `counter_read` and
  `use_after_free` (880 of them at checkpoint steps, 880 just before and
  960 just after one), 0 mismatches, 0 acquisition errors.
- The same strict check run against the engine as it was before this contract
  (old checkpoint flags, old replay loop), four threads, three rounds:
  35,316 points, 0 mismatches at checkpoint steps and 0 elsewhere.

Both were measured in a software-emulated AArch64 virtual machine (QEMU, Ubuntu
24.04), not on AArch64 hardware. What an instruction-accurate emulator cannot
show is behaviour that depends on real hardware single-step timing, so the
result has not been confirmed on a physical machine.

## 9. Errors

Rule: an error from a recording call means no session exists and every process
it started has been killed and reaped. An error from a call on an existing
session leaves the session at its previous position with its previous live
process.

| `RecordError` | When | Session afterwards |
|---|---|---|
| `Refused(msg)` | import check, before launch | none |
| `Record(msg)` | invalid options; target did not reach `main` | none |
| `NoCodeAt { file, line }` | stop location or breakpoint has no code | none (recording) / unchanged |
| `Unsupported { step, event, detail }` | a step did not complete an instruction | none (recording) / unchanged (replay) |
| `StepBudgetExceeded { max_steps }` | recording passed `max_steps` | none |
| `DeadlineExceeded { limit, steps }` | recording passed `deadline` | none |
| `Cancelled` | cancel token set | none (recording) / unchanged |
| `OutOfRange { requested, total }` | step beyond the recording | unchanged |
| `Divergence { step, detail }` | replay ended early, exited differently, or registers differ from the first run | unchanged |
| `NoLiveState { step, code }` | state read at the terminal point | unchanged |
| `NoSuchSymbol(name)` | symbol breakpoint on an undefined name | unchanged |
| `AmbiguousFile { file, candidates }` | breakpoint file name matches several files | unchanged |
| `NoSuchBreakpoint(id)` | unknown breakpoint id | unchanged |
| `Injected(msg)` | test-only fault injection | none (recording) / unchanged |
| `Replay(msg)` | other replay failure | unchanged |
| `Core`, `Ptrace`, `Dwarf` | failure in a lower layer (ptrace call, register read, debug info) | none (recording) / unchanged |

## 10. Test-only fault injection

`Recorder::inject_fault(FaultPlan)`, `clear_faults()` and
`RecordOptions::faults` are hidden from the documentation and exist for tests.
`FaultPlan` can:

- `KillReplayAt`: kill the replay process at a replay step;
- `InterruptReplayAt`: make a replay step report a signal stop;
- `CorruptReplayAt`: flip bits of a register in the replay process itself after
  a replay step (real damage that carries forward);
- `CorruptMemoryAt`: flip bits of a byte in the memory of a replay process that
  reaches a point. Memory is not observed, so the seek still succeeds;
- `FailReadAt`: fail the state read at a point;
- `PerturbRegister`: flip bits of a register in the state observed at a point
  without touching the process (for the first M acquisitions or always);
- `FailCheckpointAt`: fail a checkpoint (while recording, or when cloning from
  it later).

 An acquisition is
one state read by a seek, by `observe`, or by one verification attempt.

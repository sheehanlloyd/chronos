# Engine

What the record/replay engine (`chronos-record`) does. The implementation is
`crates/chronos-record/src/recorder.rs`; each section names the tests that
check it (`crates/chronos-record/tests/`).

## 1. Execution points

A recording is a sequence of execution points numbered `0..=total_steps()`.

| Step | State |
|---|---|
| 0 | The target stopped at the breakpoint the engine places in `main`, after the prologue. |
| N | After exactly N completed instructions since step 0. One instruction is one hardware single-step. A system call (`svc`) is one step; the kernel runs the call to completion inside it. The step count and the PC at every step are the same at every checkpoint interval. |
| `total_steps()` | The final point. `recording_end()` is `StopLocation` (execution reached the requested `file:line`; the point is live) or `Exited { code }` (the point is terminal and has no process). |

A step that ends any other way than a completed instruction (section 6)
stops the recording with an error, and fails the operation in replay.

## 2. State

A checkpoint is a clone of the target process, made by injecting `clone` with
`CLONE_PARENT` so the clone is a direct child of the debugger.

| State | In a checkpoint |
|---|---|
| Private memory (stack, heap, data, code) | private copy-on-write copy |
| General registers, SP, PC, PSTATE | restored to their values at the checkpoint step |
| FP/SIMD registers, TLS pointer | inherited by the clone |
| Open file descriptions, shared mappings | shared with the process it was cloned from |

Replay re-executes every instruction, system calls included: a write happens
again and a read sees the shared file offset. The recorded inputs are `mrs`
reads of the timer registers `CNTVCT_EL0`, `CNTPCT_EL0` and `CNTFRQ_EL0`: the
value read in the first run is written into the destination register after
the same step on replay.

`Observation { step, regs: [u64; 31], sp, pc, nzcv }` is what the engine
records at every live step and compares on replay: x0–x30, SP, PC and NZCV.

| Kept per step | Size | Read with |
|---|---|---|
| PC, SP, frame pointer and a 64-bit digest of the observation | 32 bytes, every live step | `recorded_digest(step)` |
| the complete observation | 280 bytes, while it fits `RecordOptions::observation_budget_bytes` (default 64 MiB, about 240,000 steps) | `recorded_observation(step)`; `observation_mode()` is `Full` or `Prefix { full_steps }` |

`observe()` reads the observation at the current position from the live
process; a failed read is an error. Tests: `seek.rs`,
`lifecycle.rs::observation_budget_falls_back_to_digests`.

## 3. Position and reads

`position()` is `Live { step }` or `Exited { step, code }`. A fresh recording
is positioned at its final point. At a live position `inferior()` gives a
shared reference to the process for backtraces, locals, registers and memory,
and `pc()`, `source_row()`, `registers()`, `print()`, `observe()` and
`select_frame()` work directly. `print` resolves a name to a local or
parameter of the selected frame first, then to a file-scope variable,
preferring the frame's own compilation unit. Callers leave `Inferior`'s
`&self` setters such as `set_registers` alone, so the process stays at
`current_step()`. At the terminal point these calls and
`recorded_digest(total)` return `NoLiveState { step, code }`. Test:
`seek.rs::recording_that_ends_in_exit_has_a_terminal_final_point`.

## 4. Moving

Every move clones the nearest checkpoint at or before the target, single-steps
the clone forward, and checks it. The new position is published (becomes
`current_step()` and the process that reads come from) when:

1. every replay step completed one instruction, by the same rule as recording;
2. at the terminal point, the last step was the process exiting with the
   recorded status; an exit anywhere else or with another status fails;
3. at a live target, the candidate's observation equals the recording's at
   the target step, field by field, or by digest beyond the observation
   budget.

Otherwise the candidate is killed and reaped, the call returns an error, and
the session stays at the same step with the same live process.

| Call | Result |
|---|---|
| `seek(step)` | Moves to `step`. `step > total_steps()` is `OutOfRange { requested, total }`. |
| `stepi()` | `Moved { step }`, or `EndOfRecording` at the final step. |
| `reverse_stepi()` | `Moved { step }`, or `StartOfHistory` at step 0. |
| `forward_step()` | To the next point whose source location is known and differs from the current one. Enters callees that have line information. |
| `forward_next()` | The same, skipping points inside functions called from the current frame. |
| `reverse_step()` | To the start of the previous source line. Enters callees. |
| `reverse_next()` | The same, skipping points inside callees. |
| `reverse_continue()`, `forward_continue()` | Section 5. |

Line steps and continues choose their target from the recorded PC and SP
trace and then seek once. A move that finds nothing goes to the end of
history in its direction and returns `StartOfHistory` or `EndOfRecording`.

| Rule | |
|---|---|
| Source identity | `(file path, line)`: a call into another file at the same line number is a stop. Points without line information (libc, PLT stubs) and line 0 are passed over. |
| Reverse line step | Finds the nearest earlier point with a known, different source location, keeps going back while points belong to the same run of that location, and lands on the first. |
| Frame depth | The canonical frame address, from the unwind rule at each recorded PC and the recorded SP or frame pointer. A point is inside a callee when its CFA is lower than the reference frame's; one without unwind information counts as not deeper. |
| `reverse_next` | The run being landed on also skips deeper points, so a line containing a call is one run. From the terminal point it behaves like `reverse_step`. |

Tests: `seek.rs`, `breakpoints.rs` (`crossing_files_at_the_same_line_number_is_a_stop`,
`reverse_next_does_not_stop_inside_callees_but_reverse_step_does`).

## 5. Breakpoints

Breakpoints are sets of addresses compared with the recorded PC.

| Call | Behaviour |
|---|---|
| `add_breakpoint(file, line)` | `file` is a path from the debug information or trailing components of one; a name matching several source files is `AmbiguousFile { file, candidates }`. Covers the address of the first `is_stmt` row of each run of consecutive line-table rows for that file and line, so a line emitted in several pieces has several addresses. A line without code resolves to the next line in the file that has code, reported in `BreakpointInfo::line`; if there is none, `NoCodeAt`. |
| `add_breakpoint_symbol(name)` | The exact address of an ELF symbol, such as a function entry before its prologue. An undefined name is `NoSuchSymbol`. |
| either, repeated | Returns the existing id. A symbol breakpoint and a line breakpoint are distinct. |
| `remove_breakpoint(id)` | An unknown or removed id is `NoSuchBreakpoint`. Ids are used once. |
| `breakpoints()` | `BreakpointInfo { id, file, line, symbol, addrs, hits }` in creation order. `hits` counts the recorded points whose PC is in `addrs`. |

A hit at step S means the PC at point S is one of the breakpoint's addresses:
the line is about to execute. `reverse_continue()` finds the latest hit
strictly before the current step, `forward_continue()` the earliest strictly
after it. Both return `Breakpoint { id, step }` with the session at `step`
(the lowest id if several match), or move to the end of history and return
`StartOfHistory` or `EndOfRecording`. The terminal point is never a hit.
Tests: `breakpoints.rs`.

## 6. Supported targets

Supports AArch64 Linux programs with one process and one thread, written in
C and built as in `examples/Makefile`: `gcc -g -O0 -fno-omit-frame-pointer
-mbranch-protection=none`, dynamically linked. ASLR is disabled for the
target at launch. Recording starts at `main` and ends at a source location
or at exit. The target runs from launch to `main` under `Inferior::resume`;
from step 0 every instruction is single-stepped and classified:

| Stop after a single-step | Action |
|---|---|
| `SIGTRAP`, `TRAP_TRACE` | step counted |
| `SIGTRAP`, `SI_USER`, and the instruction was `svc` | step counted once (below) |
| process exited | recording ends with a terminal point; in replay, accepted as the recorded final step with the same status |
| signal-delivery stop, a crash such as `SIGSEGV` included | `Unsupported { event: Signal(n) }` |
| clone, fork or vfork event | `Unsupported { event: ProcessCreation }`; the new process is killed and reaped |
| exec event | `Unsupported { event: Exec }` |
| the target's own `brk`, hardware breakpoint, syscall stop, other event or trap | `Unsupported` with the matching event |
| killed from outside | `Unsupported { event: Killed(n) }` when recording, `Divergence` in replay |

A stepped `svc` stops twice: the kernel reports the return from the call
(`SI_USER`) with the step trap pending (`PSTATE.SS` clear), and the next
single-step takes that trap (`TRAP_TRACE`) before any instruction runs.
`take_pending_step_trap` in `crates/chronos-core/src/step.rs` takes it as
part of the `svc` step and requires a step trap with the PC unchanged.
Recording, replay and the live `stepi` use it.

The recorded target runs in its own process group, so the signals a terminal
sends to the foreground group (Ctrl-C, Ctrl-Z, a resize) reach the debugger
and not the target or its checkpoints. A signal that is sent to the target
while it is being recorded is the signal-delivery row above; a signal sent
from outside to a checkpoint or a replay process is discarded and the step is
issued again, so the instruction still runs once and the seek carries on.

Before launch the engine reads the target's dynamic imports. Programs that
import a vDSO clock function (`clock_gettime`, `gettimeofday`, `time`, ...)
or an input function (`read`, `fgets`, `fread`, `recv`, `getrandom`, ...) are
refused with `RecordError::Refused`, which names the import. Tests:
`unsupported_events.rs`, `outside_signals.rs`, `refusal.rs`, `step_count.rs`, and
`crates/chronos-core/tests/syscall_step.rs`.

## 7. Budgets

`RecordOptions`, used by `record_with` and `record_until_with`; `record` and
`record_until` use the defaults.

| Option | Default | Effect |
|---|---|---|
| `checkpoint_interval` | 64 | A checkpoint at step 0 and every `interval` steps. 0 is rejected. |
| `max_checkpoints` | 1024 | At the cap no more are taken and `checkpoint_cap_reached()` is true; later seeks replay from the last checkpoint. 0 is rejected. |
| `max_steps` | 5,000,000 | `StepBudgetExceeded`. |
| `deadline` | none | Wall-clock limit for the recording: `DeadlineExceeded`. |
| `observation_budget_bytes` | 64 MiB | Later steps keep a digest only (section 2). |
| `cancel` | | A flag another thread can set; also `cancel_token()` on a session. |

`stats()` returns total steps, checkpoints held, whether the cap was reached,
timer reads, system-call steps, the observation mode and the trace size.

| | |
|---|---|
| Cancellation | Recording and every replay loop check the flag before each instruction and return `Cancelled`. The operation that reports the cancellation clears the flag; `CancelToken::reset()` withdraws a request no operation reported. |
| Processes | The target, each checkpoint and each replay candidate are direct children of the debugger, each owned by a handle that kills it and waits for it on drop. A session at a live position holds `checkpoint_count() + 1` processes; `processes()` lists their pids. |
| Threads | All calls on a `Recorder` come from the thread that created it, because the kernel ties traced processes to the tracing thread. |

Tests: `lifecycle.rs`.

## 8. Verification

`verify(VerifyOptions { stride, mode, include_boundaries })` builds a
candidate for each selected point exactly as a seek would, compares its
observation with the recorded one, and returns a `FidelityReport`. The
session stays where it is. Results are in [TESTING.md](TESTING.md).

| | |
|---|---|
| Points | Every `stride`-th step from 0 and, with `include_boundaries`, step 0, the final step, each checkpoint step and the steps just before and after it. Defaults: stride 1, strict, boundaries included. |
| `Strict` | One attempt per point; any mismatch or acquisition error fails. |
| `Diagnostic { max_attempts }` | A point passes if any attempt matches; every failed attempt is listed and `retries` counts the extra attempts. |
| Report | `points_checked`, `by_boundary`, `mismatches` (`step, boundary, field, expected, actual, attempt`), `acquisition_errors`, `retries`, `failed_points`, `passed()`, `first_failed_step()`, `first_attempt_clean()`. |
| `boundary_class(step)` | `Start`, `Final`, `Checkpoint`, `BeforeCheckpoint`, `AfterCheckpoint` or `Interior`, in that order of precedence. |
| Errors | `verify` returns an error only for `Cancelled`. `verify_fidelity(stride)` is a strict pass with boundaries that returns the first failed step. |

## 9. Errors

After an error from a recording call no session exists and every process it
started has been killed and reaped. After an error from a call on a session,
the session is at its previous position with its previous live process.

| `RecordError` | When |
|---|---|
| `Refused(msg)` | import check, before launch |
| `Record(msg)` | invalid options; target did not reach `main` |
| `NoCodeAt { file, line }` | stop location or breakpoint has no code |
| `Unsupported { step, event, detail }` | a step did not complete an instruction |
| `StepBudgetExceeded { max_steps }`, `DeadlineExceeded { limit, steps }` | recording passed a budget |
| `Cancelled` | cancel flag set |
| `OutOfRange { requested, total }` | step beyond the recording |
| `Divergence { step, detail }` | replay ended early, exited differently, or its registers differ from the recording |
| `NoLiveState { step, code }` | state read at the terminal point |
| `NoSuchSymbol(name)`, `AmbiguousFile { file, candidates }`, `NoSuchBreakpoint(id)` | breakpoint calls |
| `Injected(msg)` | test-only fault injection |
| `Replay(msg)`, `Core`, `Ptrace`, `Dwarf` | another replay failure or a failure in a lower layer |

## 10. Test-only fault injection

`inject_fault(FaultPlan)`, `clear_faults()` and `RecordOptions::faults` exist
for tests. `FaultPlan` can kill the replay process at a step (`KillReplayAt`),
make a replay step report a signal stop (`InterruptReplayAt`), flip register
bits in the replay process (`CorruptReplayAt`), flip a byte of its memory
(`CorruptMemoryAt`), fail the state read at a point (`FailReadAt`), flip
register bits in the observed state only (`PerturbRegister`), and fail a
checkpoint (`FailCheckpointAt`).

# Record and replay

How Chronos records a run, how it gets back to an earlier point, and what it
compares when it does. The exact rules are in
[ENGINE.md](ENGINE.md); the test runs are in
[TESTING.md](TESTING.md).

## Execution points

A recording is a sequence of points numbered from 0. Step 0 is the target
stopped at the breakpoint the engine places in `main`. Each hardware
single-step after that adds one point. The step number is the clock: it is
totally ordered, and it is what `seek`, the reverse commands and the timeline
in the web UI use.

For every point the recorder keeps an observation: the registers x0–x30, SP,
PC and the NZCV flags. Observations are stored in full up to 64 MiB (about
240,000 steps); beyond that a 64-bit digest of the same registers is stored.

`chronos replay` and `chronos ui` record from `main` to the last line of
`main`. `--stop file.c:line` picks another line and `--to-exit` records until
the process exits. The loader and libc start-up run before step 0 and are
part of the first checkpoint. A checkpoint is taken at step 0 and every 64
steps, up to 1024 checkpoints, and a recording holds up to 5,000,000 steps.
Past the last checkpoint, a seek replays from it.

## Checkpoints by clone injection

AArch64 Linux has no `fork` system call and a debugger cannot fork another
process from outside, so Chronos makes the target clone itself
(`chronos_ptrace::Tracee::checkpoint`):

1. Save the registers and the 4-byte instruction at PC.
2. Write `SVC #0` at PC, through the ptrace code-write path.
3. Set `x8 = 220` (`clone`) with the `CLONE_PARENT` flag, exit signal 0 and
   a null stack, so the clone is a direct child of the debugger and shares
   the target's stack pointer under copy-on-write.
4. Single-step once and take the new process from the ptrace clone event.
5. Put the saved registers and instruction back in both processes.

The clone stays stopped: that is a checkpoint. Its private memory and
registers are a snapshot. Open file descriptions and shared mappings are
shared with the process it was cloned from, as with any `clone`. Every
checkpoint, replay candidate and live target is owned by a handle that kills
and reaps it; `lifecycle.rs` checks that failed, cancelled and repeated
seeks leave no process behind.

## Getting to a point

Every move (seek, the step commands in both directions, continue in both
directions) ends in the same operation: clone the nearest checkpoint at or
before the target step, single-step the clone forward to the target, compare,
and then make it the session's live process. The checkpoint itself stays
untouched for the next move.

The line-level commands and continue first decide where to go from the PC and
stack pointer recorded for every step, then make one seek. A breakpoint is a
set of addresses compared with the recorded PCs; no instruction in the target
is patched for it. A hit at step S means the PC at point S is the
breakpoint's address: the line is about to run.

## What replay re-executes and what it injects

Replaying from a checkpoint runs the program's instructions and system calls
again. A call that gives the same result when run again in the clone, such as
`brk` or an anonymous `mmap` with address-space randomisation off, reproduces
by itself. Side effects happen again too: with `--to-exit`, seeking across
the final `printf` of `loop_counter` prints `counter = 4950` once more.

Reads of the generic timer by an `mrs` instruction (`CNTVCT_EL0`,
`CNTPCT_EL0`, `CNTFRQ_EL0`) are recorded and injected. The recorder decodes
each instruction before stepping it. When it is such a read, the value that
landed in the destination register is kept with the step number, and replay
writes the same value into that register after the same step.
`reverse.rs::counter_read_replays_identical_timer_value` checks this on
`examples/counter_read.c`.

## What is compared

Before a move publishes a new position, the engine reads the candidate
process's observation and compares it with the recorded one for that step,
field by field (or by digest beyond the observation budget). If a field
differs, or a replay step was not a completed instruction, the candidate is
killed, the call returns an error and the session stays at its previous
position.

`verify` makes the same comparison for a set of points without moving the
session. Its defaults are strict: every recorded point (stride 1), checkpoint
steps and their neighbours included, one attempt per point, and any mismatch
or failed read fails the run. `replay_fidelity.rs` runs it that way over
every example that records.

The comparison covers the registers a program computes with. A difference in
memory shows up once it reaches one of them at a compared step. Variable
values are checked by the tests that name a program and its expected values:
`loop_counter`'s `counter`, the `obs_state` table and the generated programs'
checksums.

The comparison is itself tested by damaging things on purpose:
`seek.rs` flips a register in the replayed process, makes a replay
step stop on a signal, kills the replay process and fails the state read, and
expects each to fail the seek and leave the position unchanged.

## Supported targets

Chronos records single-threaded programs that compute in their own memory.
Two checks enforce that, each with an error that names what it found.

Before launch, the target's imports are checked against two lists of names.
Clock functions served by the vDSO (`clock_gettime`, `gettimeofday`, `time`,
...) are on the first, because the vDSO computes the time from the kernel's
timekeeping page with ordinary loads. Input functions (`read`, `fgets`,
`fread`, `recv`, `getrandom`, ...) are on the second. Examples:
`clock_reader`, `file_io`; test: `refusal.rs`.

While recording, each stop is classified. Signal delivery (including a crash
such as SIGSEGV), thread or process creation, `exec` and the target's own
`brk` instructions stop the recording with `Unsupported`. Examples:
`signal_self`, `null_deref`, `fork_child`, `thread_create`, `exec_self`;
test: `unsupported_events.rs`. The same events
during a replay fail the move and leave the session where it was, except
that a signal sent from outside to a checkpoint or a replay process is
discarded (test: `outside_signals.rs`).

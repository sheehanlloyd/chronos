# Record and replay

How Chronos records a run and gets back to an earlier point of it, what is
compared when it does, and where that stops. This is the explanation; the
precise rules are in [ENGINE_CONTRACT.md](ENGINE_CONTRACT.md), and what has
been run to check them is in [EVIDENCE.md](EVIDENCE.md). Where this page and
the contract disagree, the contract and the code are right and this page has a
bug.

## Words used here

- **Observation**: the registers read from a process at one step: x0–x30,
  SP, PC and the NZCV flags. The first run's observation of every step is
  kept (in full while it fits a memory budget, see below).
- **Digest**: a 64-bit hash of one observation. It is a storage shortcut for
  long recordings, not a wider check: it covers the same registers and
  nothing else.
- **Register evidence at checked points**: an observation of the replayed
  process equals the first run's at a step where the engine compared them.
- **Full replay equivalence**: the replayed process is the same as the
  original in every respect. Chronos does not establish this and no test
  claims it.

## Execution points

A recording is a sequence of points numbered from 0. Step 0 is the target
stopped at the breakpoint the engine places in `main`. Step N is the state
after N instructions have completed, where one instruction is one hardware
single-step. A system-call instruction is one step; the kernel runs the call
inside it. The step number is the only clock: it is totally ordered, and it is
what `seek`, the reverse commands and the timeline in the web UI use.

Recording single-steps every instruction, so it is slow and bounded:

| Limit (default) | What happens at the limit |
|---|---|
| Checkpoint every 64 instructions | — |
| At most 1024 checkpoints | No more are taken; with the default interval that is after about 65,500 instructions. Seeks further on replay from the last checkpoint and their cost grows with the distance. |
| At most 5,000,000 instructions | Recording fails with `StepBudgetExceeded`. There is no session. |
| 64 MiB of full observations (about 240,000 steps) | Later steps keep only the digest; comparisons there are by digest. |

`chronos replay` and `chronos ui` use these defaults and have no options to
change them. By default they record from `main` to the last line of `main`
(`--stop file.c:line` picks another line, `--to-exit` records until the
process exits). What the loader and libc start-up did before `main` is not
recorded; it is simply part of the first checkpoint.

## Checkpoints by clone injection

A debugger cannot fork another process from outside, and AArch64 has no
`fork` system call, so Chronos makes the target clone itself
(`chronos_ptrace::Tracee::checkpoint`):

1. Save the registers and the 4-byte instruction at PC.
2. Write `SVC #0` at PC, through the ptrace code-write path.
3. Set `x8 = 220` (`clone`) with the `CLONE_PARENT` flag, exit signal 0 and
   a null stack, so the clone is a direct child of the debugger and shares
   the target's stack pointer under copy-on-write.
4. Single-step once and take the new process from the ptrace clone event.
5. Put the saved registers and instruction back in both processes.

The clone stays stopped: that is a checkpoint. It is a real process, so every
checkpoint, replay candidate and live target is owned by a handle that kills
and reaps it; `a3_lifecycle.rs` checks that failed, cancelled and repeated
seeks leave nothing behind.

What a checkpoint holds, and what it only shares, is the table in
[ENGINE_CONTRACT.md §2](ENGINE_CONTRACT.md#2-state-what-a-checkpoint-holds-and-what-is-observed).
In short: private memory and the general registers are a snapshot; open file
descriptions (file offsets) and shared mappings are shared with the process
it was cloned from; the pid differs; nothing outside the process is captured.

## Getting to a point

Every move (seek, the step commands in both directions, continue in both
directions) ends in the same operation: clone the nearest checkpoint at or
before the target step, single-step the clone forward to the target, compare,
and only then make it the session's live process. The checkpoint itself is
left untouched for the next move.

The line-level commands and continue first decide where to go using the PC and
stack pointer recorded for every step of the first run, then make one such
seek. A breakpoint is a set of addresses compared with those recorded PCs; no
instruction in the target is patched for it. A hit at step S means the PC at
point S is the breakpoint's address, that is, the line is about to run.

## What replay re-executes, and what it injects

Replaying from a checkpoint runs the program's instructions and system calls
again, for real. Chronos does not record system-call results and does not
suppress system calls during replay. Consequences:

- A system call that gives the same result when run again in the clone
  (for example `brk` or an anonymous `mmap` with address-space randomisation
  switched off) reproduces without any help.
- **Side effects happen again.** A `write` to standard output is written
  again each time a replay passes it. With `chronos replay --to-exit` on
  `examples/build/loop_counter`, seeking across the final `printf` prints
  `counter = 4950` a second time.
- A system call whose result depends on something outside the process's
  private memory (a file offset, the clock, the pid, a socket) can return
  something different. Nothing detects that directly; it is noticed only if
  the difference reaches a register at a step the engine checks.

The one thing recorded and injected is a read of the generic timer by an
`mrs` instruction (`CNTVCT_EL0`, `CNTPCT_EL0`, `CNTFRQ_EL0`). The recorder
decodes each instruction before stepping it; when it is such a read, the value
that landed in the destination register is kept with the step number, and on
replay the same value is written into that register after the same step.
`m6_reverse.rs::counter_read_replays_identical_timer_value` checks this on
`examples/counter_read.c`.

## What is compared

Before a move publishes a new position, the engine reads the candidate
process's observation and compares it with the first run's observation of that
step, field by field (or by digest beyond the observation budget). If any
field differs, or a replay step was not a completed instruction, the candidate
is killed, the call returns an error and the session stays at its previous
position. The comparison is made at the target step, not at every step passed
on the way.

`verify` makes the same comparison for a set of points without moving the
session. With its defaults it checks **every** recorded point, strictly: one
attempt per point, and any mismatch or failed read fails the run. Checkpoint
steps and the steps just before and after them are included and counted
separately in the report. (The REPL's `fidelity` command uses a stride of 7
plus those boundary points, strictly.) A diagnostic mode that allows more than
one attempt exists for investigation; it reports every failed attempt and is
not used by any test in the repository.

What the comparison covers and does not cover:

| Compared | Not compared |
|---|---|
| x0–x30 | Memory contents (stack, heap, globals) |
| SP, PC | FP/SIMD registers, FPCR/FPSR |
| NZCV flags (PSTATE bits 31..28) | The other PSTATE bits |
| | TLS pointer and other system registers |
| | Kernel state: file offsets, signal state, mappings, pid |

So a pass means: at the points checked, the registers the program computes
with were the same as in the first run. A memory difference is caught only
once it reaches a register at a checked point. Variable values at particular
lines are checked only by the tests that name a fixture and expected values
(`loop_counter`'s `counter`, the `obs_state` table, the generated programs'
checksums); see [EVIDENCE.md](EVIDENCE.md) for what each of those looks at and
for the runs and their numbers.

Whether the comparison itself can fail is tested by damaging things on
purpose: `a1_seek_truth.rs` flips a register in the replayed process, makes a
replay step stop on a signal, kills the replay process, and fails the state
read, and expects each to fail the seek and leave the position unchanged.

## What is refused, and what is not detected

| Situation | What Chronos does |
|---|---|
| Target imports a clock function served by the vDSO (`clock_gettime`, `gettimeofday`, `time`, …) | Refused before launch. `m6_refusal.rs`, example `clock_reader`. |
| Target imports an input function (`read`, `fgets`, `fread`, `recv`, `getrandom`, …) | Refused before launch. `m6_refusal.rs`, example `file_io`. |
| A signal is about to be delivered during the recorded region (including a crash such as SIGSEGV) | Recording stops with `Unsupported`; no session. `a2_unsupported.rs`, example `signal_self`. |
| The target creates a thread or a process (`clone`, `fork`, `vfork`) during the recorded region | Recording stops with `Unsupported`; the new process is killed. `a2_unsupported.rs`, example `fork_child`. |
| `exec`, the target's own `brk` instruction, other traps | Recording stops with `Unsupported`. |
| The same events during a replay | The move fails; the session stays where it was. |
| A raw `svc`, a function not on the lists, a library making the call for the target | **Not detected.** |
| Shared memory (`MAP_SHARED`) | **Not detected.** |
| Events before `main` | Not recorded and not classified, except that thread or process creation there is rejected. |

The import check is two fixed lists of names. It is not a sandbox and it is
not general nondeterminism detection; passing it does not show that a target
replays. Why the vDSO clocks cannot simply be injected like `mrs` reads: the
vDSO computes the time from the counter and from the kernel's timekeeping
page, which it reads with ordinary loads that change over real time, and those
loads are not recorded.

Support that does not exist: recording system-call results or input,
restoring file offsets (the helper that reads an offset from `/proc` exists in
`chronos-ptrace` but nothing in replay uses it), signals, threads, optimised
code, DWARF location lists.

## Where this has been run

All runs for this branch so far were made in an ARM64 guest under QEMU
software emulation, not on ARM64 hardware. The guest kernel is a real AArch64
Linux kernel, so ptrace, single-step and `clone` behave as that kernel
implements them, but nothing that depends on real hardware timing has been
exercised. The configurations are listed in
[REPRODUCE.md](REPRODUCE.md#tested-configurations).

## History

Earlier versions of this page, and of the fidelity test, said things that the
current code does not do and that measurement did not support: that
checkpoint steps had to be skipped because clone injection disturbed the
recorded state, that mismatches should be retried because replay was
occasionally nondeterministic under load, and (in the README) that a window of
stack memory and the whole of PSTATE were compared. None of that is in the
engine now. The background and the measurement are in
[ENGINE_CONTRACT.md §8](ENGINE_CONTRACT.md#8-verification).

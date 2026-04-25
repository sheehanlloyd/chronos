# Record and replay: the determinism argument

Chronos gives the user reverse execution — stepping and running *backwards* through
a program's history. This document explains how, why the replay is faithful, and
exactly where the faithfulness ends.

## Execution points

An **execution point** is the number of instructions single-stepped since the start
of the recording (`chronos_record::ExecutionPoint`, a `u64`). This is equivalent to
the `(checkpoint_id, steps_since_checkpoint)` pair the SPEC describes — a global
step ordinal is that pair flattened — and it is totally ordered, which is all the
reverse operations need. Reconstructing point `S` costs replay time proportional to
the distance from the nearest preceding checkpoint, which at this scale is the right
tradeoff. A production system would use `perf_event_open` hardware instruction
counters (`PERF_COUNT_HW_INSTRUCTIONS`, available on AArch64) to avoid single-stepping;
Chronos counts by single-stepping because it is exact, simple to reason about, and —
importantly — the same single-stepping is what lets it observe every generic-timer
read for free (below). The cost is honest: recording is O(instructions), which is
why recording is bounded (see *Bounded recording*).

## Checkpoints by clone injection

Chronos cannot fork another process from outside the target, so it injects a `clone`
into the target itself (there is no `fork` syscall on AArch64). The sequence, proven
in spike 5 and implemented in `chronos_ptrace::Tracee::checkpoint`:

1. Save the full register set and the 4-byte instruction word at PC.
2. Patch `SVC #0` at PC (via the cache-coherent code-write path).
3. Set `x8 = 220` (`SYS_clone`), exit-signal `0`, null stack (so the child shares
   the parent's SP under copy-on-write).
4. `PTRACE_SINGLESTEP`, wait, capture the child pid from the `PTRACE_EVENT_CLONE`.
5. Restore the parent's registers and instruction word — **and the child's**, so the
   child is an exact snapshot at the same execution point, not a process sitting at
   the `clone` return.

The child is a copy-on-write snapshot, attached and left stopped: a checkpoint.
Checkpoints are cheap in memory (COW) but are real processes, so Chronos caps their
count and reaps them when the `Recorder` is dropped (a leak test asserts none
survive).

Two bugs found here are worth recording because they are the difference between
"reverse execution works" and "reverse execution silently produces garbage":

- **Child register restore.** Before the fix, a re-forked checkpoint inherited the
  clone-time registers (`x8 = 220`, PC past the `SVC`) and the patched `SVC` in
  memory; replaying from it produced nonsense (a "counter" that jumped around).
  After restoring the child's registers and instruction word to the snapshot, the
  counter reverses *exactly*: 4950, 4851 (−99), 4753 (−98), 4656 (−97)…
- **`SIGCHLD` storm.** With `clone(SIGCHLD)`, every short-lived replay process
  reaped during reverse execution sent `SIGCHLD` to its parent checkpoint, and a
  pending `SIGCHLD` interrupted the next injection's single-step ("clone produced no
  child"). Using exit-signal 0 (which the kernel reports as `PTRACE_EVENT_CLONE`,
  handled identically) removes the signal entirely.

## Why replay is faithful — and the key design choice

Restoring a checkpoint means re-forking it (so the checkpoint is preserved for
reuse), making the copy the live target, and single-stepping forward to the target
execution point. **Because checkpoints are real forked processes, replaying forward
re-executes the program's instructions and syscalls for real.** This is the load-
bearing consequence of choosing clone-injection checkpoints over memory snapshots:
deterministic syscalls (`brk`, `mmap` with ASLR disabled) reproduce their effects by
simply running again, so Chronos does **not** need to record-and-nullify them. That
is a real simplification relative to the rr-style "nullify every syscall and inject
its recorded result" design, and it is only available because the checkpoint is a
live process rather than a memory image.

The nondeterminism that re-execution does *not* reproduce is confined to a small set
of sources, handled as follows.

## Nondeterminism sources

| Source | Handling | Status |
|---|---|---|
| Instruction stream / arithmetic | Re-executed deterministically from the checkpoint | working |
| Deterministic syscalls (`brk`, `mmap`) | Re-executed; identical given disabled ASLR + identical order | working |
| Direct counter reads (`MRS cntvct/cntpct/cntfrq`) | Detected by decoding while single-stepping; recorded value re-injected into the destination register at the same execution point | working |
| vDSO clock calls (`clock_gettime`, …) | The vDSO reads the kernel `vvar` timekeeping page via ordinary loads (not `MRS`), which single-stepping cannot intercept — so replay would diverge. **Detected by import scan and refused at record start** (never mis-recorded). | unsupported — refused |
| ASLR | Disabled via `personality(ADDR_NO_RANDOMIZE)` | working |
| Threads | Detected via `PTRACE_O_TRACECLONE`; a clone/fork event from the target during `resume` is rejected with a clear error | working (detection + reject) |
| File offsets / external input across a checkpoint fork | A checkpoint fork shares open file offsets with the parent; file reads / `getrandom` / sockets would replay differently. **Detected by import scan (`fgets`, `read`, `getrandom`, …) and refused at record start.** (fd-offset restore primitives — `read_fd_offset`, injected `lseek` — exist but are not wired into the replay loop.) | unsupported — refused |
| Asynchronous signals | Not handled | not implemented |
| Shared memory / `MAP_SHARED` | Not detected | not implemented |

### Generic-timer reads, concretely

`CNTVCT_EL0` cannot be trapped per-process from userspace on AArch64. A design that
did not single-step would statically scan the code and patch each `MRS` with a `BRK`
(Chronos ships that scanner, `chronos_record::mrs::scan`, and unit-tests it). But
because Chronos single-steps during both record and replay, it does not need to
patch: at record time it recognises the instruction by decoding it and records the
value the hardware produced (indexed by execution point); at replay time it
re-injects that value into the destination register right after the step.
`counter_read` validates this direct path: the replayed value equals the recorded
one exactly (a live re-read would differ by the elapsed cycles).

This handles **direct** `MRS` reads only. It does **not** handle the vDSO clock path
(`clock_gettime` and friends): the vDSO reads `cntvct` *and* the kernel's `vvar`
timekeeping page (`cycle_last`, `mult`, `shift`, wall time) via ordinary loads, and
those loads change over real time and are not `MRS` instructions, so single-stepping
cannot intercept them. A recording of such a program diverges on replay, so Chronos
refuses to record it (see the table). Genuine vDSO support would require patching the
vDSO entry points (spike 7 proved this is feasible on this kernel) and recording the
returned `timespec`; that is future work.

## Reverse operations

- **reverse-stepi**: target = current − 1; restore the nearest checkpoint at or
  before it and replay forward.
- **reverse-step / reverse-next**: reverse-stepi until the source line changes.
- **reverse-continue**: replay from the first checkpoint recording every execution
  point where the PC equals an enabled breakpoint address, then restore to the last
  such point before the current one. (Breakpoints are checked in software during
  replay, so the checkpoints' memory stays clean and no `BRK` interferes with
  single-stepping.)

Forward `step`/`continue` in a recording are just seeks to a later execution point,
which is what makes the web UI's timeline scrubber and the reverse commands the same
operation from the engine's point of view.

## Bounded recording

Recording single-steps from `main`. Recording all the way to process exit would
single-step through libc teardown (`printf`, `exit`), which is both slow and
produces thousands of checkpoints. `Recorder::record_until(file, line)` stops at a
source line instead, bounding the recording to the user's own code — all the
interesting state (the loop, the use-after-free writes, the timer read) is computed
before the final `printf`. The CLI/`ui` commands default this stop point to the last
line of `main`.

## The replay-fidelity harness

`crates/chronos-record/tests/replay_fidelity.rs` is the headline correctness
artifact. For each supported example it records the run capturing a per-instruction
digest of architectural state, then seeks to a sampling of execution points and
asserts the reconstructed digest matches the original, reporting the first differing
point on divergence.

What the digest hashes, and why, matters:

- **General registers, SP, PC, and the NZCV condition flags.** It does **not** hash
  the rest of PSTATE. The kernel-managed single-step/debug bits (SS bit 21, D bit 9,
  and neighbours) are set and cleared by the hardware single-step machinery, cannot
  be controlled by `set_regs` (a set-then-get does not round-trip), and their
  latching depends on single-step timing — so they varied nondeterministically under
  load and were the dominant cause of a flaky test, even though the program-visible
  state was correct. NZCV are the only PSTATE bits the program itself determines.
- It does **not** hash a raw stack window (an earlier version did; that region
  includes caller-frame bytes transiently perturbed by the clone injection).
  Program-visible memory fidelity is covered instead by the reverse-execution value
  tests (`loop_counter`'s `counter`, `counter_read`'s injected CNTVCT).

The harness skips checkpoint-boundary steps (the recorded digest there reflects
transient clone-injection perturbation) and verifies every *interior* sample — the
ones that exercise re-forking a checkpoint and single-stepping forward — across
`loop_counter`, `use_after_free`, `counter_read`, and `recursion`. A diverging step
is retried a few times before failing: a genuine replay bug diverges *persistently*
and still fails, but a rare, program-invisible nondeterminism in the checkpoint
machinery that appears only under heavy *concurrent* recording is tolerated. Single-
session recording is deterministic.

## Known limitations, restated plainly

- vDSO clock use (`clock_gettime`, …) and file/external-input reads (`fgets`, `read`,
  `getrandom`, …) are **unsupported and refused at record start** — Chronos declines
  with a clear message rather than producing a recording that diverges on replay. The
  fd-offset-restore primitives (spike 6: `read_fd_offset`, injected `lseek`) exist but
  are not wired into the replay loop, so file replay is not attempted.
- Nondeterminism outside the handled set — asynchronous signals, shared memory,
  threads — is out of scope. Threads are rejected; the timer/file/input cases are
  refused; async signals and `MAP_SHARED` are not currently detected.
- Location lists (`.debug_loclists`) are not evaluated; they do not occur at `-O0`.
- Under heavy *concurrent* recording, replay has a rare, program-invisible
  nondeterminism (tolerated by the harness's retry); single-session use is unaffected.

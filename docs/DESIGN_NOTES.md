# Design notes — decisions considered and rejected

Why Chronos does things one way rather than another. Each entry states the
alternative, why it lost, and what the choice cost. These are design
arguments, not test results; what the engine does is specified in
[ENGINE_CONTRACT.md](ENGINE_CONTRACT.md) and what has been checked is in
[EVIDENCE.md](EVIDENCE.md).

## 1. Step-counting execution points, not perf_event_open counters

An execution point in Chronos is a single-step count since the start of
recording. The alternative is `perf_event_open` with
`PERF_COUNT_HW_INSTRUCTIONS` (available on AArch64): let the target run at
full speed, read the counter at stops, and interrupt on counter overflow to
land on a target point.

Step counting won at this scale because it is simple to reason about: one
completed single-step is one step. Hardware instruction counters have well-documented skid and
event-boundary ambiguities (does a trapped instruction count? a syscall?),
and landing on "instruction N" requires an overflow interrupt plus a
single-step fixup anyway. Since Chronos already single-steps to detect MRS
timer reads (see §5), the counter came for free, and a point is identified by
an instruction count. The cost is real: recording is O(steps)
and single-stepping through libc is slow — which is why `Recorder::record_until`
bounds recording to the user's own code, why there is a step budget
(5,000,000 by default), and why a production system would use the hardware
counter.

## 2. Clone-injection checkpoints, not CRIU and not memory snapshots

Three candidates for "save the process state":

- **CRIU** — a heavyweight external dependency, needs its own kernel features
  and privileges, and dumps to disk; restore latency is far too high for a
  scrubbable timeline, and it fights ptrace for control of the tracee.
- **Manual memory snapshots** — read all writable mappings and registers,
  write them back to restore. Restoring into a live process misses kernel-side
  state (brk, mmap layout, fd table) and copies every dirty page eagerly.
- **Clone injection** (chosen) — inject a `clone(exit_signal=0, stack=NULL)`
  syscall into the target itself (there is no fork syscall on AArch64; the
  SVC is patched at PC, single-stepped, then registers and the instruction
  word are restored in both parent and child). The child is a copy-on-write
  snapshot that costs little memory, and restoring means cloning it again.
  (Restore latency has not been measured on hardware; see
  [EVIDENCE.md](EVIDENCE.md) for the benchmark harness.)

The consequence shapes the whole replay engine: **a checkpoint is a real
process**, so replaying from it **re-executes system calls** instead of
nullifying them and faking their returns. Calls whose result depends only on
the process's private state (`brk`, anonymous `mmap` with ASLR disabled)
reproduce by running again. The price is that every other call also runs
again: output is written a second time, and a call that depends on anything
outside the process can return something different. Chronos does not record
system-call results. The cancellation primitive (`NT_ARM_SYSTEM_CALL`,
`Tracee::cancel_syscall`) exists and was checked in spike 4, but the replay
engine does not use it. This choice also surfaced real bugs early: the child
initially inherited the injection-time registers and patched SVC (fixed by
restoring the child too), and `clone(SIGCHLD)` grandchildren caused a SIGCHLD
storm during replay (fixed by exit signal 0; checkpoints are now also created
with `CLONE_PARENT` so that each is a direct child of the debugger and can be
reaped by it).

The known cost: cloned processes share open file descriptions, so file offsets
are not isolated across a checkpoint. A helper that reads an offset from
`/proc/<pid>/fdinfo` exists and an injected `lseek` was tried in spike 6, but
nothing in the replay path uses either — targets that import a listed read
function are refused at record start, and file input by any other route is
not detected.

## 3. Software BRK breakpoints, not NT_ARM_HW_BREAK

AArch64 offers hardware breakpoints via the `NT_ARM_HW_BREAK` regset. Chronos
uses software `BRK #0` patching instead: hardware slots are scarce (typically
4–6), while users set arbitrarily many breakpoints; and every AArch64
instruction is exactly 4 bytes and 4-byte aligned, so a BRK replaces exactly
one aligned word with none of x86's variable-length hazards — software
breakpoints are *simpler* here than on x86, not harder. The two costs are
managed explicitly: code writes go through `PTRACE_POKETEXT` only (the
kernel's write path does the I-cache maintenance; `process_vm_writev` cannot
even write an r-x page — spike 3), and reads of patched addresses are masked
so the user does not see a BRK word. Hardware breakpoints would still be the
right tool for watchpoints; those are out of scope.

This applies to the forward debugger (`chronos debug`). In a recording,
breakpoints are not patched into the target at all: they are addresses
compared with the PC recorded for each step.

## 4. ELF read into an owned buffer, not mmap — a deliberate spec deviation

The spec suggests memory-mapping the binary (`memmap2`). Chronos reads it
into an owned `Vec<u8>` instead, because `Mmap::map` is `unsafe` (the file
can be truncated behind the mapping) and the project rule is that among the
debugger crates **all unsafe lives in chronos-ptrace** (§7). Mapping would
have put unsafe in chronos-dwarf or forced an awkward dependency inversion.
For debuggee-sized binaries the cost is a few megabytes of RAM and one read.
This deviates from the spec's letter in service of its own stricter rule.

## 5. MRS timer nondeterminism: single-step detection, not static BRK patching

`CNTVCT_EL0` and friends are readable from userspace and — unlike x86's
`rdtsc` with `PR_SET_TSC` — cannot be trapped per-process. The spec's plan
was static: scan executable mappings for MRS timer reads and patch each with
a BRK. Because recording is already single-stepped (§1), Chronos does it
dynamically instead: before each step, decode the instruction at PC; if it is
an MRS timer read, record (at replay: inject) the destination register's
value after the step. This is simpler — no code patching and no
patch/unpatch lifecycle. The static scanner (`chronos_record::mrs::scan`) and
the encode/decode primitives (checked by assembling all three registers
across destination registers — spike 8) exist and are unit-tested.
The cost is inherited from §1: this only works because replay single-steps.

It does **not** make vDSO clock calls replayable, although an earlier version
of this note said it did. `clock_gettime` in the vDSO combines the counter
with values it loads from the kernel's timekeeping page, and those loads are
ordinary memory reads that change over real time and are not recorded.
Injecting the counter alone would not reproduce the result, so a target that
imports a listed clock function is refused. Patching the vDSO entry points
with `BRK` was shown possible in spike 7 and is not implemented.

## 6. Why AArch64 rather than x86-64

Deliberate, for three reasons. First: nearly
every debugger tutorial and reference implementation is x86-64; building on
AArch64 forces working from architecture manuals and kernel sources rather
than folklore (no `PTRACE_GETREGS`, no 0xCC, no RIP rewind, no fork syscall,
no PR_SET_TSC, real I-cache coherency rules — each is handled explicitly and
documented in `AARCH64.md`). Second, the architecture is kinder to
a debugger in places: fixed 4-byte instructions mean a breakpoint replaces
one aligned word, and the PC not advancing past a BRK removes the x86 PC
fixup. Third, AArch64 Linux is where
much of the industry now runs; "debugger internals, but on the platform your
servers actually use" is the point of the project.

## 7. Raw libc ptrace throughout, not nix

nix 0.29's AArch64 ptrace surface covers most requests but not
`NT_ARM_SYSTEM_CALL` (verified during Phase 0), so a nix-based design would
have needed raw `libc` for exactly the most safety-critical request anyway,
splitting the unsafe surface across two idioms. Chronos instead routes every
ptrace request through one audited `unsafe` boundary (`chronos-ptrace/src/raw.rs`)
with structured tracing on each call. (The `nix 0.28` in `Cargo.lock` is a
transitive dependency of rustyline, not something Chronos calls.)

## 8. Smaller scope choices

- **Location lists** (`.debug_loclists`) return an "unsupported" error:
  they are not expected at `-O0`, the only supported optimisation level, and
  a wrong value is worse than an error.
- **Recording is bounded to user code by default** (`record_until(file:line)`,
  the last line of `main` for the CLI): stepping through libc's output and
  exit code adds steps and checkpoints with little debugging value. For
  `loop_counter`, recording to the last line of `main` took 3678 steps and
  recording to exit (`--to-exit`) 5281 on the tested configuration. A
  recording to exit ends in a point with no process to inspect.
- **Checkpoint steps are checked like any other step.** An earlier version
  skipped them when verifying, on the theory that the recorded registers
  there were disturbed by the clone injection, and retried mismatches. Both
  were removed; see [ENGINE_CONTRACT.md §8](ENGINE_CONTRACT.md#8-verification)
  for the measurement behind that.

# Design notes — decisions considered and rejected

The spec (§8) asks for the "why did you do it this way" record. Each entry
states the alternative, why it lost, and what the choice cost.

## 1. Step-counting execution points, not perf_event_open counters

An execution point in Chronos is a single-step count since the start of
recording. The alternative is `perf_event_open` with
`PERF_COUNT_HW_INSTRUCTIONS` (available on AArch64): let the target run at
full speed, read the counter at stops, and interrupt on counter overflow to
land on a target point.

Step counting won at this scale because it is **exact and simple to reason
about**: hardware instruction counters have well-documented skid and
event-boundary ambiguities (does a trapped instruction count? a syscall?),
and landing on "instruction N" requires an overflow interrupt plus a
single-step fixup anyway. Since Chronos already single-steps to detect MRS
timer reads (see §5), the counter came for free, and every recorded point is
replayable to the exact instruction. The cost is real: recording is O(steps)
and single-stepping through libc is slow — which is why `Recorder::record_until`
bounds recording to the user's own code, and why a production system would use
the hardware counter. That tradeoff is documented rather than hidden.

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
  snapshot: near-free in memory, restored by re-forking it in milliseconds.

The consequence is the most load-bearing design fact in the replay engine:
**a checkpoint is a real process with real kernel state**, so replaying from
it can simply **re-execute deterministic syscalls** (`brk`, `mmap` — both
deterministic with ASLR disabled and identical ordering) instead of
nullifying them and faking their returns. Syscall cancellation via
`NT_ARM_SYSTEM_CALL` is implemented and empirically verified (spike 4:
a cancelled `write` produced no bytes) and remains available for output
suppression, but the happy path needs no nullification at all. The bugs this
choice surfaced were real and are logged in `BUILD_LOG.md`: the child
initially inherited the injection-time registers and patched SVC (fixed by
restoring the child too), and `clone(SIGCHLD)` grandchildren caused a SIGCHLD
storm during replay (fixed by using exit-signal 0).

The known cost: forked children share open file descriptions, so file offsets
are not isolated across a checkpoint. The primitives to fix this exist
(`/proc/<pid>/fdinfo` offset capture, injected `lseek`) and were spike-proven,
but they are **not wired into the replay loop** — `file_io` is documented as
degraded rather than claimed.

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
so the user never sees a BRK word. Hardware breakpoints would still be the
right tool for watchpoints; those are out of scope.

## 4. ELF read into an owned buffer, not mmap — a deliberate spec deviation

The spec suggests memory-mapping the binary (`memmap2`). Chronos reads it
into an owned `Vec<u8>` instead, because `Mmap::map` is `unsafe` (the file
can be truncated behind the mapping) and the project invariant is that **all
unsafe lives in chronos-ptrace** (§7). Mapping would have put unsafe in
chronos-dwarf or forced an awkward dependency inversion. For debuggee-sized
binaries the cost is a few megabytes of RAM and one read; the invariant is
worth more. This is an honest deviation from the spec's letter in service of
its own stricter rule.

## 5. MRS timer nondeterminism: single-step detection, not static BRK patching

`CNTVCT_EL0` and friends are readable from userspace and — unlike x86's
`rdtsc` with `PR_SET_TSC` — cannot be trapped per-process. The spec's plan
was static: scan executable mappings for MRS timer reads and patch each with
a BRK. Because recording is already single-stepped (§1), Chronos does it
dynamically instead: before each step, decode the instruction at PC; if it is
an MRS timer read, record (at replay: inject) the destination register's
value after the step. This is strictly simpler — no code patching, no missed
JIT/vDSO code, no patch/unpatch lifecycle — and it covers vDSO clock calls
for free, since the vDSO's own internal CNTVCT read is just another stepped
instruction. The static scanner (`chronos_record::mrs::scan`) and the
encode/decode primitives (verified by assembling all three registers across
destination registers — spike 8) exist and are unit-tested; vDSO BRK patching
was also spike-proven viable (spike 7) but is unnecessary under this design.
The cost is inherited from §1: this only works because replay single-steps.

## 6. Why AArch64 rather than x86-64

Deliberate, for three reasons. First, differentiation with substance: nearly
every debugger tutorial and reference implementation is x86-64; building on
AArch64 forces working from architecture manuals and kernel sources rather
than folklore (no `PTRACE_GETREGS`, no 0xCC, no RIP rewind, no fork syscall,
no PR_SET_TSC, real I-cache coherency rules — each is handled explicitly and
documented in `AARCH64.md`). Second, the architecture is genuinely kinder to
a debugger in places worth demonstrating: fixed 4-byte instructions make
breakpoint patching trivially correct, and the PC not advancing past a BRK
removes a whole class of off-by-one fixups. Third, AArch64 Linux is where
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

## 8. Smaller recorded deliberate scope choices

- **Location lists** (`.debug_loclists`) return a clear "unsupported" error:
  they do not occur at `-O0`, the only supported optimisation level, and a
  wrong value is worse than an honest error.
- **Recording is bounded to user code** (`record_until(file:line)`): stepping
  through `printf`'s ~100k libc instructions adds thousands of checkpoints
  and no debugging value. Full-run `record()` exists but is not the default
  path in tests and demos.
- **Fidelity digests skip checkpoint-boundary steps**: at the exact step
  where a checkpoint is taken, the recorded digest was sampled from a parent
  transiently perturbed by the clone injection itself. Interior points — the
  ones that require actually re-forking and replaying — are all verified and
  all match; this is stated rather than smoothed over.

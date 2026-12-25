# Chronos — design specification (AArch64 Linux)

> **This is the original design document, kept as design history.** It was
> written before the code and describes what was planned, not what shipped.
> It is not maintained and nothing below this box has been corrected. For
> current behaviour read [README.md](README.md),
> [docs/ENGINE_CONTRACT.md](docs/ENGINE_CONTRACT.md),
> [docs/UI_API.md](docs/UI_API.md) and [docs/REPLAY.md](docs/REPLAY.md).
> Where this document and those disagree, those are right.

## Where shipping behaviour differs from this document

| Section | This document says | What ships | Current doc |
|---|---|---|---|
| §1, §2 | Kernel 5.10+ | Developed and tested on kernel 6.8 only; older kernels untested | [docs/REPRODUCE.md](docs/REPRODUCE.md) |
| §1 | Static or dynamic targets | Only dynamically linked fixtures are tested | [docs/ENGINE_CONTRACT.md §6](docs/ENGINE_CONTRACT.md#6-supported-targets) |
| §1, §6.3 | Reverse execution by logging the result of every system call and nullifying calls on replay | System-call results are not recorded. Replay re-executes every system call, side effects included. `NT_ARM_SYSTEM_CALL` cancellation exists as a primitive and is unused | [docs/REPLAY.md](docs/REPLAY.md) |
| §2 | Stable Rust; `memmap2`, `nix` | Rust pinned to 1.97.0; the ELF is read into a buffer, ptrace goes through `libc` | `rust-toolchain.toml`, [docs/DESIGN_NOTES.md](docs/DESIGN_NOTES.md) |
| §5 M0 | Build guard on `target_arch` | Guard on architecture and OS (macOS on Apple Silicon is rejected too) | `crates/chronos-arch/src/lib.rs` |
| §5 M1 | Threads "rejected at launch" | Thread or process creation is rejected when it happens: recording stops with an unsupported-event error | [docs/ENGINE_CONTRACT.md §6](docs/ENGINE_CONTRACT.md#6-supported-targets) |
| §6.1 | Execution point = (checkpoint id, steps since checkpoint) | One global step number | [docs/ENGINE_CONTRACT.md §1](docs/ENGINE_CONTRACT.md#1-execution-points) |
| §6.2 | `clone` with `SIGCHLD`; prefer an existing `SVC` in libc; checkpoints thinned with exponential spacing; file offsets restored with injected `lseek` | `clone` with `CLONE_PARENT` and exit signal 0, `SVC` patched at PC; a checkpoint every 64 steps up to a cap of 1024, none after that; file offsets are not restored | [docs/REPLAY.md](docs/REPLAY.md), [docs/ENGINE_CONTRACT.md §7](docs/ENGINE_CONTRACT.md#7-budgets-and-limits) |
| §6.3 | Output to stdout/stderr suppressed during replay | Not suppressed; output is written again when a replay passes the write | [docs/REPLAY.md](docs/REPLAY.md) |
| §6.4 table | Syscall results and kernel-written memory recorded and replayed | Not recorded | [docs/REPLAY.md](docs/REPLAY.md) |
| §6.4 | `MRS` timer reads patched with `BRK` after a static scan | Detected by decoding each instruction while single-stepping; value injected after the step | [docs/REPLAY.md](docs/REPLAY.md) |
| §6.4 | vDSO entry points patched with `BRK` | Not implemented. Targets importing a listed clock function are refused (the fallback this document allows) | [docs/REPLAY.md](docs/REPLAY.md#supported-targets) |
| §6.4 | Asynchronous signals recorded and re-delivered | Not implemented. Any signal delivery in the recorded region stops the recording | [docs/REPLAY.md](docs/REPLAY.md#supported-targets) |
| §6.4 | `MAP_SHARED` detected and rejected | Not detected | [docs/REPLAY.md](docs/REPLAY.md#supported-targets) |
| §6.4 | File offsets recorded and restored | Not implemented. Targets importing a listed input function are refused | [docs/REPLAY.md](docs/REPLAY.md#supported-targets) |
| §6.5 | Reverse-continue replays from a checkpoint to find breakpoint hits; breakpoints are patched instructions | Hits are found in the recorded PC of every step, then one seek; nothing is patched in a recording | [docs/ENGINE_CONTRACT.md §5](docs/ENGINE_CONTRACT.md#5-breakpoints) |
| §6.5 acceptance | `file_io` and `clock_reader` replay | Both are refused; the tests check the refusal | [docs/REPLAY.md](docs/REPLAY.md#supported-targets) |
| §5 M7 | Demo on `use_after_free` from a release binary | The documented session uses `loop_counter`; the UI needs the tokenized URL the launcher prints | [README.md](README.md), [docs/UI_API.md](docs/UI_API.md) |
| §6 "Replay-fidelity harness" | Registers plus a hash of writable memory, compared at checkpoints and syscall boundaries; "the headline artifact" | Registers only (x0–x30, SP, PC, NZCV), compared at the target of every move and, under `verify`, at every recorded point. Memory is not compared | [docs/ENGINE_CONTRACT.md §2, §8](docs/ENGINE_CONTRACT.md#8-verification) |
| §6 "Fuzzing harness" | One fuzzer running generated programs through the replay check | Two lanes: a compile/run smoke lane that does not replay, and a replay lane over a narrow class of generated programs | [docs/EVIDENCE.md](docs/EVIDENCE.md) |
| §6 | `make verify` = fmt, clippy, tests, replay fidelity, 60 s fuzz | Named lanes; see the README | [README.md](README.md#testing) |
| §0, §8, §9 | "Every README claim must be backed by a test"; the verification checklist | An aim of the design, not a statement about the result. What has actually been run is listed in the evidence page | [docs/EVIDENCE.md](docs/EVIDENCE.md) |
| §7 | No function over ~60 lines; unsafe nowhere outside `chronos-ptrace` | Not enforced or checked. Among the debugger crates unsafe is confined to `chronos-ptrace`; test support and the benchmark harness also use it | [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) |

The original text follows unchanged.

---

Chronos is a source-level reverse-execution debugger for AArch64 Linux, written
in Rust. This document is the design specification the implementation follows.

**Architecture note.** Almost every debugger tutorial and sample targets
x86-64. This project targets AArch64 on purpose. Do not carry x86 assumptions
across: there is no `PTRACE_GETREGS`, breakpoints are not `0xCC`, the PC does
not advance past a trapping breakpoint, there is no fork syscall, `PR_SET_TSC`
does not exist, and instruction-cache coherency is a real concern. Each of
these is called out below.

This is a portfolio systems project. Correctness, clarity, and verifiability
matter more than feature count. A smaller subsystem that provably works beats
a larger one that mostly works.

## 0. Ground rules

### Working style

- Build in the milestone order in §5. Each milestone should pass its acceptance
  criteria before the next begins.
- After each milestone: full test suite, `cargo clippy --all-targets
  --all-features -- -D warnings`, and `cargo fmt --check`.
- When something fails, diagnose it by running it and reading the trace — do
  not paper over a failure with a special case that makes a test pass.
- If a planned approach is genuinely unworkable on this kernel, document what
  was found in `docs/DESIGN_NOTES.md`, implement the best alternative, and
  record the tradeoff.
- No `unwrap()` / `expect()` in library code outside tests and `main`'s
  top-level error handler. No `panic!` on user input or target-process
  misbehaviour. Errors are values.
- No stubbed functions, no `todo!()`, no "in a real implementation…" comments
  in the final tree. Anything unimplemented is an explicit, documented scope
  boundary in the README.

### Honesty

Every README claim must be backed by a test that exercises it. If a feature
works only for a subset of cases, the README states the subset.

### API verification

Where this document names a crate API, verify it against the docs for the
version actually resolved. gimli and nix change shape across versions, and
nix's AArch64 ptrace surface differs from x86-64. If nix does not expose what
is needed, drop to libc inside `chronos-ptrace` and wrap it safely there.

## 1. What Chronos does

Chronos launches a target program under ptrace, gives the user source-level debugging over it, and - the distinguishing capability - lets the user step backwards through execution.

Forward debugging is table stakes: breakpoints, stepping, backtraces, variable inspection. Reverse execution is achieved by periodically checkpointing the target process and logging the results of every syscall, so that any earlier execution point can be reconstructed by restoring the nearest preceding checkpoint and deterministically replaying forward.

The user-facing surfaces are a REPL (gdb-like) and a web UI with a scrubbable execution timeline.

### Target scope (deliberate, stated in README as such)

- AArch64 (ARM64) Linux only. Kernel 5.10+, glibc.
- Single-threaded targets. Multi-threaded targets must be detected and rejected with a clear error, not mishandled.
- Targets compiled with DWARF 4 or 5 debug info (`-g`), optimisation `-O0`, `-fno-omit-frame-pointer`, and `-mbranch-protection=none`.
- Dynamically linked or static; PIE and non-PIE both supported.
- Reverse execution requires the target's nondeterminism to be confined to the sources enumerated in SS6.4. Programs using threads, shared memory, or asynchronously delivered external signals are out of scope and must be rejected or clearly warned about.

## 2. Environment and dependencies

Target toolchain: stable Rust (2021 edition), AArch64 Linux, kernel 5.10+, glibc, gcc.

Start from these dependency versions. Verify APIs before use. Record the exact resolved versions in the README.

```toml
gimli        = "0.31"      # DWARF parsing
object       = "0.36"      # ELF parsing
memmap2      = "0.9"
nix          = { version = "0.29", features = ["ptrace", "process", "signal", "personality", "fs"] }
libc         = "0.2"
clap         = { version = "4", features = ["derive"] }
rustyline    = "14"
anyhow       = "1"
thiserror    = "2"
tracing      = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "fmt"] }
serde        = { version = "1", features = ["derive"] }
serde_json = "1"
axum         = "0.8"
tokio        = { version = "1", features = ["rt-multi-thread", "macros", "sync"] }
rust-embed = "8"

[dev-dependencies]
proptest     = "1"
insta        = "1"
tempfile     = "3"
```

## 3. Repository layout

A Cargo workspace. The split is not decoration - it is what makes the DWARF and replay layers unit-testable without a live process.

```
chronos/
├── Cargo.toml                        # workspace
├── README.md
├── LICENSE                           # MIT
├── SPEC.md                           # this document
├── rust-toolchain.toml
├── .gitignore
├── Makefile                          # build examples, run full verification
├── crates/
│    ├── chronos-ptrace/              # safe wrapper over raw ptrace; all unsafe lives here
│    ├── chronos-arch/                # AArch64: instruction encodings, register model, decoding
│    ├── chronos-dwarf/               # ELF + DWARF: lines, symbols, types, locations, CFI
│    ├── chronos-core/                # Inferior, breakpoints, stepping, unwinding, expr eval
│    ├── chronos-record/              # checkpoints, syscall log, replay engine, execution points
│    ├── chronos-server/              # HTTP + WebSocket API, embedded UI assets
│    └── chronos-cli/                 # REPL binary `chronos`
├── ui/                               # web frontend source
├── examples/                         # C targets used by tests and demos
├── tests/                            # workspace-level integration tests
├── fuzz/                             # generative fuzz harness
└── docs/
     ├── ARCHITECTURE.md
     ├── AARCH64.md                   # architecture-specific notes
     ├── DESIGN_NOTES.md
     ├── REPLAY.md
     └── SPIKES.md
```

chronos-arch is new relative to a typical x86 design and it is deliberate: isolating instruction encodings, the register model, and instruction scanning into one crate makes the AArch64-specific reasoning reviewable in one place, and unit-testable without a process.

Each crate gets a doc comment at the top of lib.rs explaining its responsibility and its invariants.

## 4. Observability - build this first, before anything else

The dominant failure mode in ptrace work is silent wrongness: the target simply runs to completion and nothing tells you why. You cannot debug that without a trace.

Before implementing any debugger functionality, implement structured tracing via the tracing crate, enabled by `--trace` or `CHRONOS_LOG=debug`. Every one of the following must emit a structured event:

- Every ptrace request: operation, pid, address, data, result.
- Every waitpid return: raw status, decoded (exited / signalled / stopped-with-signal / ptrace-event with which event).
- Every SIGTRAP received: `siginfo_t.si_code`, and the classification Chronos assigned to it.
- Every breakpoint insert/remove: virtual address, module-relative address, original 4-byte instruction word.
- Load base resolution: computed base, method used, first few /proc/pid/maps lines.
- Every DWARF lookup: input address, module-relative address, resolved (file, line) or miss.
- Every checkpoint: id, execution point, resulting pid, elapsed time.
- Every syscall record and every syscall replay: number, args, recorded return, replayed return.
- Every trapped MRS counter read: address, destination register, injected value.

Treat this as milestone zero. Verify it against a target that does nothing but `exit(0)`.

## 5. Milestones

Each milestone has acceptance criteria. Do not proceed until they hold, verified by running the code, not by inspection.

### M0 - Skeleton, tracing, baseline

Workspace, crates, `.gitignore`, `rust-toolchain.toml`, `Makefile`, `examples/Makefile` compiling all C targets into `examples/build/`. Tracing per SS4. `chronos --version`, `chronos --help`.

Add a hard guard: if `cfg!(target_arch)` is not aarch64, fail the build with a clear `compile_error!` explaining the platform requirement. Do not let someone silently build a broken binary on x86.

Acceptance: `make` builds clean. `cargo clippy -- -D warnings` and `cargo fmt --check` pass.

### M1 - Process control and the AArch64 register model

Launching. `fork`, and in the child: `personality(ADDR_NO_RANDOMIZE)` to disable ASLR, `PTRACE_TRACEME`, then `execvp`. Parent waits for the exec stop. Note there is no PR_SET_TSC on AArch64 - the equivalent problem is handled in M6 by instruction scanning, not by a prctl.

Set `PTRACE_SETOPTIONS` with `PTRACE_O_EXITKILL | PTRACE_O_TRACEEXEC | PTRACE_O_TRACESYSGOOD | PTRACE_O_TRACECLONE | PTRACE_O_TRACEFORK | PTRACE_O_TRACEVFORK`. TRACECLONE is how you detect a multi-threaded target and reject it.

Registers - this is different from x86-64. PTRACE_GETREGS and PTRACE_SETREGS do not exist on AArch64. Use PTRACE_GETREGSET / PTRACE_SETREGSET with regset NT_PRSTATUS (value 1) and a struct iovec pointing at:

```c
struct user_regs_struct {
       __u64 regs[31];   /* x0 .. x30 */
       __u64 sp;
       __u64 pc;
       __u64 pstate;
};
```

Register conventions you will rely on throughout: x29 = frame pointer, x30 = link register (return address), x8 = syscall number, x0-x5 = syscall arguments, x0 = syscall return value. There is no separate RIP - the program counter is the pc field, and it is directly writable, which simplifies several things relative to x86.

Set `iov_len` before the call and check it after - the kernel writes back the number of bytes actually transferred, and a short transfer means your struct layout is wrong.

Memory access. Bulk reads use `process_vm_readv` with a `PTRACE_PEEKDATA` fallback. Data writes may use `process_vm_writev`.

Code writes must use `PTRACE_POKETEXT`, never `process_vm_writev`. On AArch64 the instruction and data caches are not coherent. The kernel's ptrace write path performs the necessary I-cache maintenance; `process_vm_writev` does not. Writing a breakpoint via `process_vm_writev` will appear to succeed while the CPU continues executing the stale original instruction from I-cache - a silent failure with no error and no output. Encode this as a type-level distinction: separate `write_data()` and `write_code()` functions with a comment explaining why they differ, so it cannot be gotten wrong later.

Implement `continue`, and a wait loop that decodes every stop reason precisely.

Acceptance: run `examples/build/hello`, see its stdout, report its exit code. Read and print all 31 general registers plus SP, PC, PSTATE at the exec stop; assert PC lies within the executable mapping. Trace output shows every stop decoded correctly.

### M2 - Load base and address translation

The single most common source of silent failure. Get it right and verify it explicitly.

Modern gcc emits PIE. DWARF and ELF addresses are link-relative; the process is loaded at a runtime base. Every address crossing between "debug info space" and "process space" must be translated.

Compute the load base by reading the auxiliary vector from `/proc/<pid>/auxv`, taking AT_ENTRY, and subtracting the ELF header's `e_entry`. This is more robust than parsing `/proc/pid/maps`. Read maps as a cross-check and log both. For non-PIE binaries (ET_EXEC) the base is 0 - handle both.

Introduce distinct newtypes so the compiler enforces the distinction:

```rust
/// Address as it appears in ELF/DWARF, relative to the module's link base.
pub struct ModuleAddr(pub u64);
/// Address in the running process's virtual address space.
pub struct VirtAddr(pub u64);
```

Conversion happens in exactly one place. Nothing else in the codebase adds or subtracts a load base by hand.

Acceptance: an integration test asserts, for both a PIE and a `-no-pie` build of the same source, that `ModuleAddr(e_entry)` translates to a `VirtAddr` inside the executable mapping in /proc/pid/maps.

### M3 - Breakpoints and stepping (AArch64 semantics)

Breakpoint instruction. AArch64 software breakpoints use `BRK #0`, encoding 0xD4200000, stored little-endian as bytes `00 00 20 D4`. All AArch64 instructions are exactly 4 bytes and 4-byte aligned, so a breakpoint replaces exactly one aligned instruction word - there is no variable-length instruction problem and no risk of straddling.

ptrace transfers a machine word (8 bytes) at a time, so patching a 4-byte instruction is a read-modify-write of one aligned 8-byte word: peek the containing word, replace the correct 4-byte half, poke it back. Deterministic and easy to unit-test. Do this in chronos-arch with tests covering both halves.

The PC does not advance past a BRK. This is a significant difference from x86, where RIP ends up one byte past the INT3 and must be rewound. On AArch64 the trapping instruction is the preferred return address, so on a breakpoint stop the PC points at the BRK. Do not subtract anything from the PC. Verify this empirically in M3 and record the observed behaviour in docs/AARCH64.md - if it ever disagrees with this document, trust the machine and document the discrepancy.

The step-over sequence therefore becomes: restore the original instruction word (via write_code), PTRACE_SINGLESTEP, waitpid, re-insert the BRK word, PTRACE_CONT. Order still matters; there is simply no PC fixup step.

SIGTRAP disambiguation. A SIGTRAP stop can mean several different things and they must be distinguished by PTRACE_GETSIGINFO and the wait status:

| Cause | How to detect |
|---|---|
| Breakpoint hit (BRK) | si_code == TRAP_BRKPT |
| Single-step complete | si_code == TRAP_TRACE |
| Hardware breakpoint/watchpoint | si_code == TRAP_HWBKPT |
| Syscall stop | signal is SIGTRAP \| 0x80 (requires TRACESYSGOOD) |
| ptrace event (exec/clone/fork) | status >> 8 == SIGTRAP \| (PTRACE_EVENT_x << 8) |
| Target's own trap | none of the above |

Do not assume the x86 quirk where int3 sometimes reports SI_KERNEL; on AArch64 expect TRAP_BRKPT. Log whatever you actually observe and handle it. Encode the classification as an enum with an exhaustive match and unit-test it against synthetic siginfo_t values.

Single-stepping. PTRACE_SINGLESTEP is supported on AArch64 (implemented via hardware single-step). Verify it works before building on it.

Implement: `break <addr>`, `continue`, `stepi`, `info registers` (all 31 GPRs plus SP, PC, PSTATE, with PSTATE flag bits decoded - N/Z/C/V and friends), `x/<n> <addr>`.

Acceptance: set a breakpoint on main's entry address in loop_counter, hit it, continue, hit it again in a loop, reach normal exit. Integration test asserts hit counts. A separate test asserts the PC at a breakpoint stop equals the breakpoint address exactly (no off-by-four).

### M4 - DWARF: lines, symbols, types

Parse ELF sections with object, DWARF with gimli. Memory-map the binary.

Line table. Build a bidirectional index: `ModuleAddr -> (file, line, column, is_stmt)` and `(file, line) -> Vec<ModuleAddr>`. Iterate all compilation units - a single-CU assumption is a classic bug, and multi_cu_a.c / multi_cu_b.c exist to catch it. Handle DWARF 4 and DWARF 5 file-index conventions, which differ in how the primary file is indexed.

DIE index. Walk the DIE tree collecting DW_TAG_subprogram (name, DW_AT_low_pc, DW_AT_high_pc - check the form class, it may be an address or a length), DW_TAG_variable and DW_TAG_formal_parameter (name, DW_AT_location, DW_AT_type, scope PC range), and lexical blocks for correct scoping.

Types. Resolve DW_AT_type chains through typedefs, const/volatile qualifiers, pointers, arrays, structs, unions, enums, and base types (DW_ATE_signed, DW_ATE_unsigned, DW_ATE_boolean, DW_ATE_float, DW_ATE_signed_char, DW_ATE_unsigned_char). Note that on AArch64 plain char is unsigned by default, unlike x86-64 - trust DW_AT_encoding, never the type name.

Source-level commands: `break file.c:42`, `break main`, `step` / `next` (line granularity over stepi plus the line table, with next stepping over calls by breakpointing the return address - which on AArch64 you read from x30, not from the stack, for a leaf call), `list`.

Acceptance: `break multi_cu_b.c:<line>` resolves and hits. Unit tests over a committed fixture binary assert specific address<->line mappings. Property test: for every is_stmt row, looking up its address returns that row's line.

### M5 - Unwinding and variable inspection

Backtraces. Use .eh_frame CFI via gimli's unwind support to compute CFA and recover the return address and saved registers frame by frame.

AArch64 DWARF register numbering: x0-x30 are 0-30, SP is 31, PC is 32. The return address column is normally 30 (x30/LR). In the outermost frame the return address may still be live in x30 and not yet spilled to the stack - CFI handles this correctly, which is precisely why frame-pointer chaining is a fallback and not the primary strategy. If you do fall back to FP chaining, the frame record on AArch64 is [x29, x30] stored as a pair at the frame base, with the previous FP first.

Pointer authentication. If a target is built with branch protection, return addresses carry PAC signature bits in the upper address bits and must be stripped before use. The examples are compiled with `-mbranch-protection=none` to avoid this, but Chronos should still mask return addresses defensively and log when a masked bit was present. Document this in docs/AARCH64.md.

Walk until you reach main or a frame with no valid return address; cap depth and detect cycles.

Variables. Evaluating DW_AT_location requires a DWARF expression evaluator. Implement at minimum DW_OP_addr, DW_OP_fbreg, DW_OP_regN, DW_OP_bregN, DW_OP_plus_uconst, DW_OP_stack_value, and location lists (.debug_loclists / .debug_loc). Unsupported opcodes return a clear "unsupported location expression: <op>" error - never a wrong value.

DW_AT_frame_base on the enclosing subprogram is normally DW_OP_call_frame_cfa, which means CFI unwinding must work before local variables can be read at all. This is why M5 combines them, and it is the difference between print counter showing 42 and showing garbage.

Value formatting: integers by signedness and size, floats, bool, char with the character shown, pointers in hex (dereferencing one level for char* to show the string, with a length cap and non-printable escaping), arrays as [a, b, c] with an element cap, structs as { field = value, ... } recursively with a depth cap.

Commands: `backtrace`, `frame <n>` (affecting variable scope), `print <expr>`, `info locals`, `info args`.

Expression support: identifiers, field access (`.` and `->`), array indexing, unary `*` and `&`, integer literals - a small recursive-descent parser and evaluator over the type model. State in the README that arithmetic and function calls are unsupported.

Acceptance: against recursion.c, break at depth 5, backtrace shows 5 correct frames with correct line numbers, frame 3 then print n shows the right value for that frame. Against use_after_free.c, print *ptr after free shows the struct contents. Integration tests assert exact output strings.

### M6 - Record and replay

The core contribution. docs/REPLAY.md must explain the design, the determinism argument, and the known limitations.

#### 6.1 Execution points

An execution point is (checkpoint_id, steps_since_checkpoint) where steps counts single-step instructions executed since that checkpoint. Exact, simple to reconstruct, and costs replay time proportional to distance from the checkpoint - the correct tradeoff at this scale. Document that a production system would use perf_event_open hardware instruction counters (PERF_COUNT_HW_INSTRUCTIONS, available on AArch64) to make this cheaper, and why you did not.

Execution points must be totally ordered and comparable.

#### 6.2 Checkpoints via syscall injection

You cannot fork another process from outside it. Chronos injects a fork into the target itself:

1. Save the full register set (NT_PRSTATUS) and the 4-byte instruction word at PC.
2. Obtain a SVC #0 instruction - encoding 0xD4000001, bytes 01 00 00 D4. Prefer locating an existing SVC #0 in mapped executable memory (libc has many) and setting PC there, since that avoids writing to potentially read-only pages. Fall back to temporarily patching one at the current PC via write_code.
3. There is no fork syscall on AArch64 - only clone. Set x8 = SYS_clone (220) and arguments x0 = SIGCHLD (17), x1 = 0 (null stack, so the child shares the parent's SP under copy-on-write, which is what a snapshot wants), x2 = x3 = x4 = 0.
4. PTRACE_SINGLESTEP, wait.
5. Read x0 - the child pid. A negative value is an errno; surface it.
6. Restore the saved registers and the original instruction word.

The forked child is a copy-on-write snapshot. Attach to it and leave it stopped indefinitely - it is now a checkpoint.

Checkpoints are cheap in memory thanks to COW, but they are real processes. Track them, cap the count with exponential spacing (recent dense, older sparse), and reap them on exit. A leaked checkpoint is a leaked process; verify none survive after quit.

Known hazard, must be handled: a forked child shares open file descriptions with the parent, so file offsets are not isolated across a checkpoint. Advancing the parent's offset advances the checkpoint's too. Mitigation: at checkpoint time record every open fd's offset from /proc/<pid>/fdinfo/<fd>; on restore, re-seek each fd via injected lseek syscalls. examples/file_io.c tests exactly this. If you find a case this does not cover, document it in docs/REPLAY.md rather than hiding it.

#### 6.3 Syscall recording and nullification

Run the target under PTRACE_SYSCALL to stop on syscall entry and exit. On entry record the number (x8) and arguments (x0-x5). On exit record x0 and any memory the kernel wrote (for read, recvmsg, getrandom, etc. - determine the written range from the syscall's semantics and the return value).

During replay, syscalls must not execute again. Nullify them: at syscall entry, overwrite the syscall number with an invalid one so the kernel does nothing, then at syscall exit set x0 to the recorded return and write back the recorded memory.

AArch64 caveat: changing the syscall number on this architecture is not done by writing x8 at the entry stop - the kernel has already latched the number by then. Use PTRACE_SETREGSET with the NT_ARM_SYSTEM_CALL regset, which exists precisely for this and takes a single int. Write -1 to cancel the syscall. This is the AArch64 equivalent of writing orig_rax on x86-64, and getting it wrong means your "nullified" syscalls execute for real - which will look like replay working until it silently diverges. Verify explicitly with a test that a nullified write produces no output.

Syscalls needing special handling: exit_group; brk / mmap for memory layout (record and re-apply the same layout - deterministic given disabled ASLR and identical replay order); and write to stdout/stderr, which should be suppressed during replay so the user does not see duplicated output. Document the full policy table in docs/REPLAY.md.

#### 6.4 Nondeterminism sources - enumerate and address each

The README and docs/REPLAY.md must contain this table with an honest status for each row:

| Source | Handling |
|---|---|
| Syscall return values | Recorded and replayed |
| Memory written by the kernel | Recorded and replayed |
| ASLR | Disabled via personality(ADDR_NO_RANDOMIZE) |
| Direct counter reads (MRS) | See below - instruction scanning and trap injection |
| vDSO clock calls | vDSO entry points patched with BRK - see below |
| Threads | Rejected at launch via PTRACE_O_TRACECLONE detection |
| Asynchronous signals | Recorded with the execution point of delivery, re-delivered at the same point |
| Shared memory / MAP_SHARED | Detected and rejected with a clear message |
| File offsets across checkpoints | Recorded from /proc/pid/fdinfo, restored via injected lseek |

Direct counter reads. x86-64 can trap rdtsc with prctl(PR_SET_TSC, PR_TSC_SIGSEGV). AArch64 has no equivalent - CNTVCT_EL0 is readable from userspace and cannot be trapped per-process from userspace. Chronos therefore handles it statically: at record time, scan the target's executable mappings for MRS reads of the generic timer registers and replace each with a BRK. The encodings (with destination register in the low 5 bits) are:

- mrs xN, cntfrq_el0 -> 0xD53BE000 | N
- mrs xN, cntpct_el0 -> 0xD53BE020 | N
- mrs xN, cntvct_el0 -> 0xD53BE040 | N

On the resulting trap, write the recorded value into the destination register and advance PC by 4 to emulate the instruction. Verify these encodings by assembling them locally (`echo 'mrs x0, cntvct_el0' | as -o /tmp/t.o - && objdump -d /tmp/t.o`) rather than trusting this document - then record what you found in docs/AARCH64.md.

This mechanism is one of the more interesting parts of the project. Give it a clean implementation in chronos-arch, unit-test the encoder/decoder over all 32 destination registers, and write it up properly.

vDSO. The AArch64 vDSO exports __kernel_clock_gettime, __kernel_gettimeofday, __kernel_clock_getres, and __kernel_time, which execute entirely in userspace and bypass ptrace. Locate the [vdso] mapping in /proc/pid/maps, parse its ELF symbol table in memory, and patch each entry point with a BRK so calls trap and can be serviced by recording or by falling through to the real syscall. If you cannot make this work reliably, the fallback is to detect vDSO clock use and refuse to record with a clear message - do not silently produce an unfaithful recording.

#### 6.5 Reverse operations

reverse-stepi: target point is current minus one step. Find the nearest checkpoint at or before it, restore, replay forward. reverse-step / reverse-next: same, at line granularity. reverse-continue: search backwards for the most recent execution point at which any enabled breakpoint's address was the PC - replay forward from the preceding checkpoint recording hits, then jump to the last one.

Restoring a checkpoint means: re-fork the checkpoint first so it is preserved for reuse, make the copy the live target, re-seek fds, and let the replay engine feed recorded syscall results forward.

Acceptance:

- loop_counter: run to the end, reverse-step 100 times, assert the counter decreases exactly as it increased.
- use_after_free: break at the crash, reverse-continue to the write that corrupted the pointer, assert the reported line is correct. This is the demo case - it must work.
- file_io: checkpoint mid-file, replay, assert bytes read after replay match the original run.
- clock_reader: assert replayed time values equal recorded ones.
- counter_read: assert replayed CNTVCT_EL0 values equal recorded ones - this validates the MRS trapping path.

### M7 - Web UI

`chronos ui <target>` starts an HTTP server bound to 127.0.0.1 on a port printed to stdout (support `--port`, default ephemeral). WebSocket for state push, REST for commands. Loopback only, stated in the README.

Views: source with current line highlighted and a clickable breakpoint gutter; call stack; locals and args with expandable structs; registers (all 31 GPRs plus SP, PC, PSTATE with decoded flags); and the execution timeline - a horizontal scrubber over recorded execution with checkpoint markers, where dragging left issues reverse operations and the variable panel updates to show past values. That interaction is the point of the project; make it feel immediate.

Keep the frontend dependency-light and embed built assets into the binary with rust-embed, so `cargo build --release` yields one self-contained binary and a fresh clone needs no npm install. Commit the built assets alongside their source and document the regeneration command.

Acceptance: clone-fresh `cargo build --release && ./target/release/chronos ui examples/build/use_after_free` opens a working UI with no additional build steps.

## 6. Testing

Tests are not an afterthought - they are the artifact that makes the project credible.

Unit tests. SIGTRAP classification against synthetic siginfo values. Address translation both directions. BRK word patching at both halves of an 8-byte word. MRS counter-read encoding and decoding across all 32 destination registers. DWARF line lookup, type resolution, and expression evaluation against committed fixture binaries (commit the .c sources and a prebuilt fixture so tests do not depend on a specific gcc version; include a regeneration script).

Integration tests. Each acceptance criterion becomes a test in tests/, driving the real debugger against real compiled targets. Gate them behind an aarch64 + linux check that skips with a clear message elsewhere.

Replay-fidelity harness (tests/replay_fidelity.rs) - the headline artifact. For each example: record a full run capturing register state and a hash of writable memory at every checkpoint and syscall boundary; replay from the earliest checkpoint to the end; assert the observed state sequence matches exactly. On divergence, print the first differing execution point, the differing registers, and the differing memory range.

Property tests (proptest). Execution point ordering is total and consistent; advance then rewind returns the original point. Memory read/write round-trips at arbitrary alignments and lengths. Instruction word patching round-trips. Expression parse->format->parse is stable.

Fuzzing harness (fuzz/). A generator emitting small C programs exercising the nondeterminism sources - varied syscall patterns, file reads at varied offsets, clock reads, inline MRS counter reads, allocation patterns, deep recursion - compiling each and running it through the replay-fidelity check. Runnable as `make fuzz DURATION=300`. Report programs generated, programs passed, and any divergence with the reproducing seed.

Leak checks. After every integration test, assert no orphaned checkpoint processes and no surviving target processes.

`make verify` runs: fmt check, clippy with -D warnings, unit tests, integration tests, replay fidelity, and a 60-second fuzz run. This is the single command a reviewer runs.

Add `.github/workflows/ci.yml` running `make verify` on an ARM64 runner
(`ubuntu-24.04-arm`).

## 7. Code quality standards

- Every public item documented. Crate-level docs explain purpose and invariants. `#![warn(missing_docs)]` on each library crate.
- thiserror for library error enums, anyhow only at the binary boundary. Errors carry context: which address, which pid, which syscall, which register.
- Newtypes for anything unit-bearing: ModuleAddr, VirtAddr, Pid, CheckpointId, ExecutionPoint, InstructionWord. No bare u64 addresses in public APIs.
- Unsafe code is confined to chronos-ptrace. Every unsafe block carries a `// SAFETY:` comment stating the invariant that makes it sound. Nowhere else in the workspace should contain unsafe.
- No function over ~60 lines. The step-over sequence and the checkpoint injection should each read as a clear, commented sequence of named steps.
- Comments explain why, especially at the AArch64-specific hazards. A reader should be able to learn this architecture from the codebase.

## 8. Documentation

README.md — first thing a reviewer reads:

1. One-sentence description, then two sentences on what reverse execution means and why it matters. State AArch64 prominently and frame it as deliberate.
2. Quickstart that works on a fresh clone: prerequisites, make, one concrete command with expected output.
3. How it works — ptrace control, BRK patching, DWARF resolution, checkpoint-by-clone-injection, and syscall handling via `NT_ARM_SYSTEM_CALL`. Include an ASCII architecture diagram.
4. What works / what doesn't — the nondeterminism table from §6.4, replay-fidelity coverage, fuzzing scope. Prefer measured claims over marketing.
5. Scope and limitations, stated plainly.
6. Command reference.
7. Building and testing, including `make verify`.

`docs/AARCH64.md` — architecture reference: register model and `NT_PRSTATUS` layout, why `PTRACE_GETREGS` is unavailable, BRK encoding and no-PC-rewind behaviour, I-cache coherency and why code writes go through `PTRACE_POKETEXT`, `NT_ARM_SYSTEM_CALL`, MRS encodings verified by assembling them, DWARF register numbering, PAC considerations.

`docs/ARCHITECTURE.md` — crate responsibilities, data flow, key types, why the workspace is split this way.

`docs/REPLAY.md` — the determinism argument: execution points, why replay is faithful, the syscall policy table, every nondeterminism source and its handling, and hazards found while building (fd sharing, vDSO, PIE offsets, I-cache) with resolutions.

`docs/DESIGN_NOTES.md` — decisions considered and rejected: step counting vs `perf_event_open`, CRIU vs clone injection, software vs hardware breakpoints, why AArch64 rather than x86-64.

## 9. Verification checklist

Before calling the project done, confirm:

1. `uname -sm` prints Linux aarch64.
2. `rm -rf target && cargo build --release` succeeds with zero warnings.
3. `cargo clippy --all-targets --all-features -- -D warnings` is clean.
4. `cargo fmt --check` is clean.
5. `make verify` is green.
6. Every command in the README quickstart produces the documented output.
7. The `use_after_free` reverse-continue demo works end to end.
8. `chronos ui` serves a usable UI from the release binary with no npm step.
9. `ps` shows no orphaned processes after examples exit.
10. `grep -rn "todo!\|unimplemented!\|FIXME\|XXX" crates/` returns nothing.
11. Library `unwrap()` / `expect(` hits outside tests are justified in a comment.
12. Every README claim maps to a passing test.
13. Every AArch64 encoding claim in `docs/AARCH64.md` was verified by assembling
    it, not assumed from memory.

Document limitations honestly. Prefer understating over overstating.

## 10. Scope priority

If time is limited, stop at a coherent boundary rather than leaving partial
work everywhere:

1. M0–M3 (process control, addressing, breakpoints) — foundation.
2. M4–M5 (DWARF, variables, backtraces) — already a real debugger.
3. M6 (record/replay) — the differentiator.
4. M7 (web UI) — presentation.

A solid M0–M5 with strong tests and a thorough `docs/AARCH64.md` is more
valuable than seven half-working milestones.

## 11. Suggested commit shape

Keep history milestone-shaped and independently buildable so a bisect never
lands on a broken tree. Rough order: workspace scaffold → examples → arch →
ptrace → dwarf → core → CLI → record → server/UI → tests/fuzz → docs → CI.
Adjust to match what was actually built.

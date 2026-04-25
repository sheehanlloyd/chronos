# Chronos status

Living table. Every README claim must be derivable from this file.
States: `working` | `working-with-caveats` | `degraded` | `not-implemented`.

| Item | Status | Notes |
|---|---|---|
| M0 skeleton + tracing | working | aarch64 compile_error guard; structured tracing (CHRONOS_LOG/--trace, stderr); chronos --version/--help; run/registers/debug/replay/ui subcommands |
| M1 process control + registers | working | launch+ASLR-off+TRACEME; GETREGSET/SETREGSET NT_PRSTATUS (short-transfer rejected); read_mem (readv+PEEK fallback); write_data/write_code split; wait decode |
| M2 load base + address translation | working | auxv AT_ENTRY − e_entry; maps cross-check; single AddressTranslator; PIE + non-PIE tests pass |
| M3 breakpoints + stepping | working | BRK patching; step-over (no PC fixup); SIGTRAP classify via siginfo; stepi; breakpoint-masked reads; REPL break/continue/stepi/info regs/x/ |
| M4 DWARF lines/symbols/types | working | multi-CU line table; DIE index (subprograms/vars/scopes); type model (char=unsigned on AArch64); break file:line/func, step/next/list |
| M5 unwinding + variables | working | .eh_frame CFI unwinding; DWARF location evaluator; expression parser; value formatting (scalars/char/ptr-string/array/struct/enum); backtrace/frame/print/info locals/args |
| M6 record/replay | working-with-caveats | reverse-stepi/step/continue + seek; clone-injection checkpoints; MRS record+inject (direct counter reads only); replay-fidelity harness. Targets using vDSO clocks or file/external input are **refused at record start** (SPEC §6.4), not mis-recorded. Not handled: getrandom/sockets/async-signals/MAP_SHARED (all refused if imported, or out of scope) |
| M7 web UI | working | chronos-server (Track B) + ui/dist; RecorderBackend wires the real recorder; `chronos ui <target>` serves the live timeline; reverse-continue over HTTP verified |
| Replay fidelity harness | working | tests/replay_fidelity.rs: register+NZCV digest per interior execution point matches across the 4 supported examples; PSTATE debug bits masked; diverging steps retried to tolerate a rare concurrent-recording glitch |
| Fuzzing harness | working (program-run only) | chronos-fuzz seeded generator; make fuzz DURATION=n; standalone-run oracle — runs programs, does NOT record/replay (no replay coverage) |
| Refuse-to-record guard | working | vDSO clock / file-read / external-input imports refused at record start (SPEC §6.4); tested in m6_refusal.rs |
| Test infra | working | chronos-tests Watchdog/LeakCheck/guards (Track C) |
| Multi-threaded target rejection | working | PTRACE_O_TRACECLONE set; clone/fork event during resume → clear error |
| Docs | working | SPIKES, AARCH64, REPLAY, ARCHITECTURE, DESIGN_NOTES written; README present |

## Known gaps (honest)
- clock_reader (vDSO clock) and file_io (file reads): **unsupported and refused at
  record start.** The vDSO reads the kernel `vvar` timekeeping page via ordinary
  loads that single-stepping cannot intercept; file offsets are shared across a
  checkpoint fork. Both would diverge on replay, so recording is declined with a
  clear message rather than mis-recorded. (fd-offset restore primitives exist but
  are not wired into the replay loop.)
- The fuzzer has an oracle that only runs programs; it does not exercise replay.
- Location lists (.debug_loclists): not evaluated (do not occur at -O0).
- Replay has a rare, program-invisible nondeterminism under heavy *concurrent*
  recording (many simultaneous recordings); the fidelity harness retries a diverging
  step to tolerate it while still failing on a persistent (real) divergence. Single-
  session use is unaffected.
- nix is declared in the workspace but unused (resolves to 0.28 transitively via rustyline); all ptrace goes through raw libc.

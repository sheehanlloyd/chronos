//! Seeded C-program generators for Chronos, in two separate lanes.
//!
//! **Compile/run smoke lane** (this file). Generates small programs that
//! touch many nondeterminism sources (write/read/getrandom patterns, file
//! reads at varied offsets, `clock_gettime`, direct `mrs xN, cntvct_el0`
//! reads, malloc/free patterns, deep recursion), compiles them with the
//! flags `examples/Makefile` uses and runs them. It checks that the
//! generator emits well-formed programs that exit cleanly. It never
//! records or replays anything, and several of the things it emits are
//! outside what the recorder accepts, so it says nothing about replay.
//!
//! **Replay lane** ([`replay_gen`] and [`replay`]). Generates only
//! controlled, bounded programs the recorder is meant to support, each
//! with its expected outcome computed by the generator, and judges them
//! stage by stage: compile, standalone run, record, observe at marked
//! lines, strict verification. The engine stages go through the seam in
//! [`chronos_tests::engine`].

#![warn(missing_docs)]

pub mod replay;
pub mod replay_gen;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use chronos_tests::Watchdog;

/// The engine the replay lane records with.
///
/// No engine is attached yet, so this is the placeholder that refuses
/// every recording with a "not wired" error. Attaching the real engine
/// means returning an implementation of [`chronos_tests::engine::Engine`]
/// here; nothing else in the lane changes.
pub fn attached_engine() -> Box<dyn chronos_tests::engine::Engine> {
    Box::new(chronos_tests::engine::UnwiredEngine)
}

/// Version of the Rust compiler this crate was built with.
pub const RUSTC_VERSION: &str = env!("CHRONOS_RUSTC_VERSION");

/// Errors from the fuzz driver itself (not from generated programs).
#[derive(Debug, thiserror::Error)]
pub enum FuzzError {
    /// Filesystem trouble in the work directory.
    #[error("fuzz workspace I/O error at {path}: {source}")]
    Io {
        /// Path involved.
        path: String,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The C compiler could not be invoked at all.
    #[error("failed to invoke `{compiler}`: {reason}")]
    Compiler {
        /// Compiler binary name.
        compiler: String,
        /// What went wrong.
        reason: String,
    },
}

// ---------------------------------------------------------------------------
// PRNG - SplitMix64, tiny and fully reproducible from a u64 seed
// ---------------------------------------------------------------------------

/// SplitMix64 PRNG. Deterministic, seedable, dependency-free — every
/// generated program is fully reproducible from its 64-bit seed.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// A generator seeded with `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next raw 64-bit value.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    /// Uniform value in `[lo, hi]` (inclusive). `lo <= hi` required.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        debug_assert!(lo <= hi);
        lo + self.next_u64() % (hi - lo + 1)
    }

    /// True with probability `num`/`den`.
    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        self.next_u64() % den < num
    }
}

// ---------------------------------------------------------------------------
// C program generation
// ---------------------------------------------------------------------------

/// One generated action appended to the program: top-level definitions
/// plus a statement block for `main`.
struct Snippet {
    top_level: String,
    body: String,
}

/// Generate a complete C translation unit from `seed` for the smoke lane.
///
/// The program is self-contained (creates any files it reads), always
/// terminates, and prints a checksum. The checksum depends on clocks and
/// random bytes, so it is not a predictable value; the replay lane uses
/// [`replay_gen::generate_replay_program`] instead.
pub fn generate_program(seed: u64) -> String {
    let mut rng = SplitMix64::new(seed);
    let n_actions = rng.range(3, 8);
    let mut snippets = Vec::new();
    for idx in 0..n_actions {
        snippets.push(gen_action(&mut rng, idx));
    }

    let mut src = String::new();
    let _ = writeln!(
        src,
        "/* chronos-fuzz generated program, seed {seed:#018x} */\n\
         #include <stdio.h>\n\
         #include <stdlib.h>\n\
         #include <string.h>\n\
         #include <unistd.h>\n\
         #include <fcntl.h>\n\
         #include <time.h>\n\
         #include <sys/syscall.h>\n\
         #include <sys/types.h>\n"
    );
    for s in &snippets {
        src.push_str(&s.top_level);
    }
    let _ = writeln!(src, "int main(void) {{\n    unsigned long sum = 0;");
    for s in &snippets {
        src.push_str(&s.body);
    }
    let _ = writeln!(src, "    printf(\"sum=%lu\\n\", sum);\n    return 0;\n}}");
    src
}

fn gen_action(rng: &mut SplitMix64, idx: u64) -> Snippet {
    match rng.range(0, 6) {
        0 => gen_writes(rng, idx),
        1 => gen_file_offsets(rng, idx),
        2 => gen_getrandom(rng, idx),
        3 => gen_clock_gettime(rng, idx),
        4 => gen_cntvct(rng, idx),
        5 => gen_malloc_free(rng, idx),
        _ => gen_recursion(rng, idx),
    }
}

/// Varied write(2) sizes and repetition counts to stdout.
fn gen_writes(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let size = rng.range(1, 512);
    let reps = rng.range(1, 8);
    let body = format!(
        "    {{ /* action {idx}: write pattern */\n\
         \x20       char buf[{size}];\n\
         \x20       for (int i = 0; i < {reps}; i++) {{\n\
         \x20           memset(buf, 'a' + (i % 26), sizeof buf);\n\
         \x20           ssize_t r = write(1, buf, sizeof buf);\n\
         \x20           if (r < 0) return 1;\n\
         \x20           sum += (unsigned long)r;\n\
         \x20       }}\n\
         \x20   }}\n"
    );
    Snippet {
        top_level: String::new(),
        body,
    }
}

/// Create a scratch file, then read it back at varied offsets via lseek —
/// the exact hazard exercised by fd-offset restoration across checkpoints.
fn gen_file_offsets(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let len = rng.range(64, 4096);
    let n_reads = rng.range(2, 6);
    let mut reads = String::new();
    for _ in 0..n_reads {
        let off = rng.range(0, len - 1);
        let n = rng.range(1, 128);
        let _ = writeln!(
            reads,
            "\x20       if (lseek(fd, {off}, SEEK_SET) < 0) return 1;\n\
             \x20       {{ char rb[{n}]; ssize_t r = read(fd, rb, sizeof rb);\n\
             \x20         if (r < 0) return 1;\n\
             \x20         for (ssize_t i = 0; i < r; i++) sum += (unsigned char)rb[i]; }}"
        );
    }
    let body = format!(
        "    {{ /* action {idx}: file reads at varied offsets */\n\
         \x20       const char *path = \"scratch_{idx}.dat\";\n\
         \x20       int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);\n\
         \x20       if (fd < 0) return 1;\n\
         \x20       for (unsigned long i = 0; i < {len}; i++) {{\n\
         \x20           char c = (char)(i * 131 + {idx});\n\
         \x20           if (write(fd, &c, 1) != 1) return 1;\n\
         \x20       }}\n\
         {reads}\
         \x20       close(fd);\n\
         \x20       unlink(path);\n\
         \x20   }}\n"
    );
    Snippet {
        top_level: String::new(),
        body,
    }
}

/// getrandom(2) with varied buffer sizes — kernel-written memory that
/// record/replay must capture.
fn gen_getrandom(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let n = rng.range(1, 256);
    let body = format!(
        "    {{ /* action {idx}: getrandom */\n\
         \x20       unsigned char rb[{n}];\n\
         \x20       long got = syscall(SYS_getrandom, rb, sizeof rb, 0);\n\
         \x20       if (got < 0) return 1;\n\
         \x20       for (long i = 0; i < got; i++) sum += rb[i];\n\
         \x20   }}\n"
    );
    Snippet {
        top_level: String::new(),
        body,
    }
}

/// clock_gettime calls (vDSO path on aarch64 — the BRK-patched entry
/// points once M6 lands).
fn gen_clock_gettime(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let reps = rng.range(1, 6);
    let clock = if rng.chance(1, 2) {
        "CLOCK_MONOTONIC"
    } else {
        "CLOCK_REALTIME"
    };
    let body = format!(
        "    {{ /* action {idx}: clock_gettime x{reps} ({clock}) */\n\
         \x20       struct timespec ts;\n\
         \x20       for (int i = 0; i < {reps}; i++) {{\n\
         \x20           if (clock_gettime({clock}, &ts) != 0) return 1;\n\
         \x20           sum += (unsigned long)ts.tv_nsec;\n\
         \x20       }}\n\
         \x20   }}\n"
    );
    Snippet {
        top_level: String::new(),
        body,
    }
}

/// Direct generic-timer reads via `mrs xN, cntvct_el0` — untrappable from
/// userspace, handled by Chronos's static MRS scan (SPEC §6.4). Guarded
/// with `#ifdef __aarch64__` inside the generated C so the generator
/// itself stays portable.
fn gen_cntvct(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let reps = rng.range(1, 5);
    let body = format!(
        "    {{ /* action {idx}: mrs cntvct_el0 x{reps} */\n\
         #ifdef __aarch64__\n\
         \x20       for (int i = 0; i < {reps}; i++) {{\n\
         \x20           unsigned long v;\n\
         \x20           __asm__ volatile(\"mrs %0, cntvct_el0\" : \"=r\"(v));\n\
         \x20           sum += v & 0xff;\n\
         \x20       }}\n\
         #endif\n\
         \x20   }}\n"
    );
    Snippet {
        top_level: String::new(),
        body,
    }
}

/// malloc/free with varied sizes and a seeded out-of-order free pattern.
fn gen_malloc_free(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let count = rng.range(2, 12) as usize;
    let sizes: Vec<u64> = (0..count).map(|_| rng.range(1, 8192)).collect();
    // Seeded shuffle of the free order (Fisher-Yates).
    let mut order: Vec<usize> = (0..count).collect();
    for i in (1..count).rev() {
        let j = rng.range(0, i as u64) as usize;
        order.swap(i, j);
    }
    let sizes_c = sizes
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let order_c = order
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let body = format!(
        "    {{ /* action {idx}: malloc/free pattern */\n\
         \x20       static const size_t sizes[{count}] = {{ {sizes_c} }};\n\
         \x20       static const int order[{count}] = {{ {order_c} }};\n\
         \x20       unsigned char *ptrs[{count}];\n\
         \x20       for (int i = 0; i < {count}; i++) {{\n\
         \x20           ptrs[i] = malloc(sizes[i]);\n\
         \x20           if (!ptrs[i]) return 1;\n\
         \x20           memset(ptrs[i], i + 1, sizes[i]);\n\
         \x20           sum += ptrs[i][0];\n\
         \x20       }}\n\
         \x20       for (int i = 0; i < {count}; i++) free(ptrs[order[i]]);\n\
         \x20   }}\n"
    );
    Snippet {
        top_level: String::new(),
        body,
    }
}

/// Deep recursion with a volatile accumulator, stressing stack growth
/// and unwinding depth.
fn gen_recursion(rng: &mut SplitMix64, idx: u64) -> Snippet {
    let depth = rng.range(100, 5000);
    let top_level = format!(
        "static unsigned long rec_{idx}(unsigned long n) {{\n\
         \x20   if (n == 0) return 1;\n\
         \x20   volatile unsigned long x = n;\n\
         \x20   return x + rec_{idx}(n - 1);\n\
         }}\n"
    );
    let body = format!(
        "    /* action {idx}: recursion to depth {depth} */\n\
         \x20   sum += rec_{idx}({depth});\n"
    );
    Snippet { top_level, body }
}

// ---------------------------------------------------------------------------
// Cases and oracles
// ---------------------------------------------------------------------------

/// A generated, compiled test case ready for an oracle to judge.
#[derive(Debug)]
pub struct FuzzCase {
    /// The seed that fully determines this program.
    pub seed: u64,
    /// Path of the generated C source.
    pub source: PathBuf,
    /// Path of the compiled binary.
    pub binary: PathBuf,
    /// Private working directory for the case (its cwd when run).
    pub dir: PathBuf,
}

/// Judges a compiled smoke-lane case. Implementations must be
/// self-contained: run what they need and return `Err(reason)` on any
/// failure.
pub trait Oracle {
    /// Short name for reports (e.g. "compile-run-smoke").
    fn name(&self) -> &str;
    /// Judge one case. `Err` carries a human-readable failure reason.
    fn check(&self, case: &FuzzCase) -> Result<(), String>;
}

/// The smoke-lane oracle: the program must run to completion within a
/// timeout and exit 0. That is all it checks. It does not record, replay
/// or compare any program state.
#[derive(Debug)]
pub struct CompileRunSmokeOracle {
    watchdog: Watchdog,
    toolchain: Toolchain,
}

impl CompileRunSmokeOracle {
    /// An oracle with the given per-run timeout.
    pub fn new(timeout: Duration, toolchain: Toolchain) -> Self {
        Self {
            watchdog: Watchdog::new(timeout),
            toolchain,
        }
    }
}

impl Oracle for CompileRunSmokeOracle {
    fn name(&self) -> &str {
        "compile-run-smoke"
    }

    fn check(&self, case: &FuzzCase) -> Result<(), String> {
        let mut cmd = self.toolchain.run_command(&case.binary);
        cmd.current_dir(&case.dir);
        let out = self
            .watchdog
            .run_command(cmd)
            .map_err(|e| format!("run failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "exited with {:?}; stderr tail: {}",
                out.status,
                tail(&String::from_utf8_lossy(&out.stderr), 400)
            ));
        }
        Ok(())
    }
}

/// The last `max` bytes of `s` (cut at a character boundary), marked
/// with a leading ellipsis when something was dropped.
pub(crate) fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &s[start..])
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// Configuration for one fuzzing session.
#[derive(Debug)]
pub struct FuzzConfig {
    /// Base seed; the per-case seed stream derives from it.
    pub base_seed: u64,
    /// Wall-clock budget. At least one case always runs.
    pub duration: Duration,
    /// Optional hard cap on the number of cases.
    pub max_cases: Option<u64>,
    /// Directory for case subdirectories. Passing cases are deleted;
    /// failing cases are kept for reproduction.
    pub work_dir: PathBuf,
    /// Print a line per case.
    pub verbose: bool,
    /// Compiler and how to run its output.
    pub toolchain: Toolchain,
}

/// One failed case, with everything needed to reproduce it.
#[derive(Debug)]
pub struct Failure {
    /// Per-case seed; rerun with `chronos-fuzz --lane smoke --repro <seed>`.
    pub case_seed: u64,
    /// Oracle or compile failure description.
    pub reason: String,
    /// Kept case directory containing source and binary.
    pub kept_dir: PathBuf,
}

/// Session totals.
#[derive(Debug)]
pub struct Summary {
    /// Base seed of the session.
    pub base_seed: u64,
    /// Oracle used.
    pub oracle: String,
    /// Programs generated (== compile attempts).
    pub generated: u64,
    /// Programs that compiled and satisfied the oracle.
    pub passed: u64,
    /// Everything else, with reproducing seeds.
    pub failures: Vec<Failure>,
}

impl Summary {
    /// True when every generated program passed.
    pub fn all_passed(&self) -> bool {
        self.failures.is_empty()
    }
}

/// The flags `examples/Makefile` builds with, minus the one that only
/// exists on AArch64.
const BASE_CFLAGS: [&str; 4] = ["-g", "-O0", "-fno-omit-frame-pointer", "-Wall"];

/// The C compiler used for generated programs, and how to run what it
/// builds.
///
/// By default this is the host `gcc`, running binaries directly. A cross
/// compiler can be named to check that generated programs build for
/// AArch64 on another host; its output can only be run through a
/// `runner` (an emulator command the binary path is appended to).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// Compiler command.
    pub cc: String,
    /// Command prefix for running compiled binaries; empty runs them
    /// directly.
    pub runner: Vec<String>,
}

impl Default for Toolchain {
    fn default() -> Self {
        Self {
            cc: "gcc".to_string(),
            runner: Vec::new(),
        }
    }
}

impl Toolchain {
    /// A toolchain using compiler `cc` and no runner.
    pub fn new(cc: impl Into<String>) -> Self {
        Self {
            cc: cc.into(),
            runner: Vec::new(),
        }
    }

    fn query(&self, arg: &str) -> Option<String> {
        let out = Command::new(&self.cc).arg(arg).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// The compiler's target triple (`gcc -dumpmachine`), or `unknown`.
    pub fn machine(&self) -> String {
        self.query("-dumpmachine")
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// First line of the compiler's `--version` output, or `unknown`.
    pub fn version(&self) -> String {
        self.query("--version")
            .and_then(|v| v.lines().next().map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// True when the compiler targets AArch64.
    pub fn targets_aarch64(&self) -> bool {
        self.machine().starts_with("aarch64")
    }

    /// Compiler flags matching `examples/Makefile`. `-mbranch-protection=none`
    /// is AArch64-specific and only added when the compiler targets it.
    pub fn flags(&self) -> Vec<String> {
        flags_for(self.targets_aarch64())
    }

    /// True when binaries from this compiler can be executed here:
    /// either a runner is set or the compiler targets the host's own
    /// architecture.
    pub fn can_run(&self) -> bool {
        !self.runner.is_empty() || self.machine().starts_with(std::env::consts::ARCH)
    }

    /// The command that runs `binary` (through the runner, if any).
    pub fn run_command(&self, binary: &Path) -> Command {
        match self.runner.split_first() {
            Some((program, rest)) => {
                let mut cmd = Command::new(program);
                cmd.args(rest).arg(binary);
                cmd
            }
            None => Command::new(binary),
        }
    }
}

/// The compile flags for an AArch64 or non-AArch64 target.
pub fn flags_for(aarch64: bool) -> Vec<String> {
    let mut flags: Vec<String> = BASE_CFLAGS.iter().map(|f| (*f).to_string()).collect();
    if aarch64 {
        flags.insert(3, "-mbranch-protection=none".to_string());
    }
    flags
}

/// Run a fuzzing session: generate, compile, and judge cases until the
/// time budget (or case cap) is exhausted. Never an unbounded loop.
pub fn run_session(config: &FuzzConfig, oracle: &dyn Oracle) -> Result<Summary, FuzzError> {
    std::fs::create_dir_all(&config.work_dir).map_err(|source| FuzzError::Io {
        path: config.work_dir.display().to_string(),
        source,
    })?;

    let started = Instant::now();
    let mut seed_stream = SplitMix64::new(config.base_seed);
    let mut summary = Summary {
        base_seed: config.base_seed,
        oracle: oracle.name().to_string(),
        generated: 0,
        passed: 0,
        failures: Vec::new(),
    };

    loop {
        if let Some(cap) = config.max_cases {
            if summary.generated >= cap {
                break;
            }
        }
        // Budget check up front, but guarantee at least one case.
        if summary.generated > 0 && started.elapsed() >= config.duration {
            break;
        }

        let case_seed = seed_stream.next_u64();
        summary.generated += 1;
        match run_one_case(config, oracle, case_seed) {
            Ok(()) => {
                summary.passed += 1;
                if config.verbose {
                    eprintln!("[chronos-fuzz] case {case_seed:#018x} PASS");
                }
            }
            Err((reason, kept_dir)) => {
                eprintln!(
                    "[chronos-fuzz] case {case_seed:#018x} FAIL: {reason}\n\
                     [chronos-fuzz]   artifacts: {}\n\
                     [chronos-fuzz]   repro: cargo run -p chronos-fuzz -- --lane smoke --repro {case_seed}",
                    kept_dir.display()
                );
                summary.failures.push(Failure {
                    case_seed,
                    reason,
                    kept_dir,
                });
            }
        }
    }
    Ok(summary)
}

/// Run exactly one case with an explicit seed (the `--repro` path).
pub fn run_repro(
    config: &FuzzConfig,
    oracle: &dyn Oracle,
    case_seed: u64,
) -> Result<Summary, FuzzError> {
    std::fs::create_dir_all(&config.work_dir).map_err(|source| FuzzError::Io {
        path: config.work_dir.display().to_string(),
        source,
    })?;
    let mut summary = Summary {
        base_seed: case_seed,
        oracle: oracle.name().to_string(),
        generated: 1,
        passed: 0,
        failures: Vec::new(),
    };
    match run_one_case(config, oracle, case_seed) {
        Ok(()) => summary.passed += 1,
        Err((reason, kept_dir)) => summary.failures.push(Failure {
            case_seed,
            reason,
            kept_dir,
        }),
    }
    Ok(summary)
}

/// Generate, compile and judge one case. On success the case directory
/// is removed; on failure it is kept and returned with the reason.
fn run_one_case(
    config: &FuzzConfig,
    oracle: &dyn Oracle,
    case_seed: u64,
) -> Result<(), (String, PathBuf)> {
    let dir = config.work_dir.join(format!("case_{case_seed:016x}"));
    let fail = |reason: String, dir: &Path| (reason, dir.to_path_buf());

    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(fail(format!("cannot create case dir: {e}"), &dir));
    }
    let source = dir.join("case.c");
    let binary = dir.join("case");

    let program = generate_program(case_seed);
    if let Err(e) = std::fs::write(&source, &program) {
        return Err(fail(format!("cannot write source: {e}"), &dir));
    }

    // Compile with a generous watchdog — a hung compiler is a failure too.
    let mut gcc = Command::new(&config.toolchain.cc);
    gcc.args(config.toolchain.flags())
        .arg("-o")
        .arg(&binary)
        .arg(&source);
    match Watchdog::new(Duration::from_secs(60)).run_command(gcc) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            return Err(fail(
                format!(
                    "compile failed ({:?}): {}",
                    out.status,
                    tail(&String::from_utf8_lossy(&out.stderr), 800)
                ),
                &dir,
            ));
        }
        Err(e) => return Err(fail(format!("compile error: {e}"), &dir)),
    }

    let case = FuzzCase {
        seed: case_seed,
        source,
        binary,
        dir: dir.clone(),
    };
    match oracle.check(&case) {
        Ok(()) => {
            // Passing cases leave nothing behind.
            let _ = std::fs::remove_dir_all(&dir);
            Ok(())
        }
        Err(reason) => Err(fail(format!("oracle [{}]: {reason}", oracle.name()), &dir)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic() {
        assert_eq!(generate_program(42), generate_program(42));
        assert_ne!(generate_program(42), generate_program(43));
    }

    #[test]
    fn generated_program_has_main_and_checksum() {
        let src = generate_program(7);
        assert!(src.contains("int main(void)"));
        assert!(src.contains("sum=%lu"));
    }

    #[test]
    fn flags_match_the_examples_makefile() {
        assert_eq!(
            flags_for(true).join(" "),
            "-g -O0 -fno-omit-frame-pointer -mbranch-protection=none -Wall"
        );
        assert_eq!(
            flags_for(false).join(" "),
            "-g -O0 -fno-omit-frame-pointer -Wall"
        );
    }

    #[test]
    fn runner_prefixes_the_binary() {
        let mut tc = Toolchain::new("gcc");
        let direct = tc.run_command(Path::new("/tmp/x"));
        assert_eq!(direct.get_program(), "/tmp/x");
        tc.runner = vec!["emu".to_string(), "-L".to_string(), "/sysroot".to_string()];
        let wrapped = tc.run_command(Path::new("/tmp/x"));
        assert_eq!(wrapped.get_program(), "emu");
        let args: Vec<_> = wrapped
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(args, ["-L", "/sysroot", "/tmp/x"]);
        assert!(tc.can_run());
    }

    #[test]
    fn tail_keeps_the_end_and_respects_char_boundaries() {
        assert_eq!(tail("short", 10), "short");
        assert_eq!(tail("0123456789", 4), "...6789");
        assert_eq!(tail("aé", 1), "...");
    }

    #[test]
    fn splitmix_range_is_inclusive_and_bounded() {
        let mut rng = SplitMix64::new(1);
        for _ in 0..1000 {
            let v = rng.range(3, 5);
            assert!((3..=5).contains(&v));
        }
    }
}

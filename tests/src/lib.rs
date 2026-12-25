//! Test harness for the Chronos integration and fuzz test suites.
//!
//! Every live-process test in this workspace goes through this crate:
//!
//! - [`Watchdog`] runs a child process (or a closure) under a hard timeout
//!   and kills the child's entire process group on expiry, so a hung target
//!   can never wedge the suite.
//! - [`LeakCheck`] snapshots this process's children before a test and
//!   asserts an empty delta afterwards, killing and reporting any leaked
//!   pids (SPEC §6: "after every integration test, assert no orphaned
//!   checkpoint processes and no surviving target processes").
//! - [`aarch64_linux_only!`] skips a test with a clear message on any
//!   platform other than aarch64-linux.
//! - [`workspace_root`], [`chronos_binary`], [`example_fixture`] and
//!   [`dwarf_fixture`] locate on-disk artifacts with actionable errors
//!   when they are missing.
//! - [`engine`] is the seam to the recording engine: the two traits the
//!   evidence tooling drives, the adapter over the real recorder (AArch64
//!   Linux only), a refusing placeholder for other hosts and a scripted fake.
//! - [`fixture_check`] records an observation fixture through that seam
//!   and compares every named point with its table.
//! - [`obs`] holds observation tables: the expected state of a fixture at
//!   named points, a comparison that names every differing field, and
//!   deliberate mismatches to prove the comparison can fail.

#![warn(missing_docs)]

pub mod engine;
pub mod fixture_check;
pub mod obs;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Serializes tests that spawn child processes.
///
/// `cargo test` runs tests concurrently inside one process, so a
/// [`LeakCheck`] in one test would otherwise see (and kill!) children
/// spawned by a sibling test. Every test that spawns processes or uses
/// [`LeakCheck`] must hold this guard for its whole body:
///
/// ```ignore
/// let _guard = chronos_tests::process_test_guard();
/// ```
static PROCESS_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Acquire the process-test serialization lock (see [`PROCESS_TEST_LOCK`]).
/// A poisoned lock (a previous test panicked while holding it) is
/// recovered, since the lock protects no data.
pub fn process_test_guard() -> MutexGuard<'static, ()> {
    PROCESS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Errors produced by the test harness.
///
/// Every variant carries enough context to act on the failure without
/// re-running under a debugger.
#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    /// A watched child process exceeded its deadline and was killed.
    #[error(
        "watchdog: `{command}` still running after {timeout:?}; \
         killed its process group (pgid {pgid})"
    )]
    Timeout {
        /// Rendered command line of the child.
        command: String,
        /// The deadline that expired.
        timeout: Duration,
        /// Process group that was killed.
        pgid: i32,
    },

    /// A watched closure exceeded its deadline.
    ///
    /// Threads cannot be killed, so the runaway closure is left detached;
    /// any processes it spawned in the caller's process group are NOT
    /// killed. Prefer [`Watchdog::run_command`] for anything that forks.
    #[error("watchdog: closure `{name}` still running after {timeout:?} (thread detached)")]
    FnTimeout {
        /// Label the caller gave the closure.
        name: String,
        /// The deadline that expired.
        timeout: Duration,
    },

    /// Spawning or waiting on a child failed at the OS level.
    #[error("failed to run `{command}`: {source}")]
    Spawn {
        /// Rendered command line of the child.
        command: String,
        /// Underlying OS error.
        source: std::io::Error,
    },

    /// A test leaked child processes; they have been killed.
    #[error(
        "leaked {} child process(es), now killed: {}",
        leaked.len(),
        leaked
            .iter()
            .map(|(pid, comm)| format!("{pid} ({comm})"))
            .collect::<Vec<_>>()
            .join(", ")
    )]
    LeakedProcesses {
        /// `(pid, comm)` of every leaked child, killed before reporting.
        leaked: Vec<(i32, String)>,
    },

    /// A required on-disk artifact is missing.
    #[error("{what} not found at {path}\nhint: {hint}")]
    MissingArtifact {
        /// Human name of the artifact ("chronos binary", "example fixture `hello`", ...).
        what: String,
        /// Path that was checked.
        path: String,
        /// The command to run to produce it.
        hint: String,
    },

    /// The harness itself failed (a panicked worker thread, an unreadable
    /// /proc entry, ...).
    #[error("harness internal error: {0}")]
    Internal(String),
}

// ---------------------------------------------------------------------------
// Watchdog
// ---------------------------------------------------------------------------

/// Runs child processes or closures under a hard deadline.
///
/// Children are placed in their own process group so that on expiry the
/// whole tree (the child and anything it forked) is killed with SIGKILL.
///
/// ```no_run
/// use std::process::Command;
/// use std::time::Duration;
/// use chronos_tests::Watchdog;
///
/// let wd = Watchdog::new(Duration::from_secs(5));
/// let out = wd.run_command(Command::new("true")).unwrap();
/// assert!(out.status.success());
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Watchdog {
    timeout: Duration,
}

impl Watchdog {
    /// A watchdog that fires after `timeout`.
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// The configured deadline.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Run `cmd` to completion, capturing stdout/stderr.
    ///
    /// The child is spawned in a fresh process group with stdin closed.
    /// If it has not exited within the deadline, its entire process group
    /// receives SIGKILL and [`HarnessError::Timeout`] is returned.
    pub fn run_command(&self, mut cmd: Command) -> Result<Output, HarnessError> {
        use std::os::unix::process::CommandExt;

        let rendered = render_command(&cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // pgid 0 => the child becomes the leader of a new process group
            // whose pgid equals its pid, so kill(-pid) reaches the whole tree.
            .process_group(0);

        let child = cmd.spawn().map_err(|source| HarnessError::Spawn {
            command: rendered.clone(),
            source,
        })?;
        let pid = child.id() as i32;

        // wait_with_output() blocks, so run it on a helper thread and race
        // it against the deadline.
        let (tx, rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });

        match rx.recv_timeout(self.timeout) {
            Ok(result) => {
                join_waiter(waiter)?;
                result.map_err(|source| HarnessError::Spawn {
                    command: rendered,
                    source,
                })
            }
            Err(_) => {
                // Deadline expired: kill the whole process group, then join
                // the waiter (the kill unblocks it) so the child is reaped.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                join_waiter(waiter)?;
                Err(HarnessError::Timeout {
                    command: rendered,
                    timeout: self.timeout,
                    pgid: pid,
                })
            }
        }
    }

    /// Run `f` on a helper thread, failing if it does not finish in time.
    ///
    /// On expiry the thread is left detached (threads cannot be killed) and
    /// [`HarnessError::FnTimeout`] is returned; `name` labels the closure in
    /// that error. Anything the closure spawned is not cleaned up — pair
    /// with [`LeakCheck`], or use [`Watchdog::run_command`] for subprocesses.
    pub fn run_fn<T, F>(&self, name: &str, f: F) -> Result<T, HarnessError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(self.timeout)
            .map_err(|_| HarnessError::FnTimeout {
                name: name.to_string(),
                timeout: self.timeout,
            })
    }
}

fn join_waiter(waiter: thread::JoinHandle<()>) -> Result<(), HarnessError> {
    waiter
        .join()
        .map_err(|_| HarnessError::Internal("watchdog waiter thread panicked".to_string()))
}

fn render_command(cmd: &Command) -> String {
    let mut s = cmd.get_program().to_string_lossy().into_owned();
    for arg in cmd.get_args() {
        s.push(' ');
        s.push_str(&arg.to_string_lossy());
    }
    s
}

// ---------------------------------------------------------------------------
// Process-leak detection
// ---------------------------------------------------------------------------

/// Detects child processes leaked by a test.
///
/// [`LeakCheck::start`] snapshots the current children of this process
/// (via a /proc scan for entries whose PPid is us); [`LeakCheck::finish`]
/// rescans, kills every new child with SIGKILL, reaps it, and reports the
/// leak as an error.
///
/// Note: `cargo test` runs tests concurrently inside one process, so a
/// leak reported here may belong to a sibling test in the same binary.
/// The kill is still correct — nothing a test spawns should outlive it.
#[derive(Debug)]
pub struct LeakCheck {
    before: BTreeSet<i32>,
}

impl LeakCheck {
    /// Snapshot the current set of child pids.
    pub fn start() -> Result<Self, HarnessError> {
        Ok(Self {
            before: children_of_self()?,
        })
    }

    /// Child pids present now but not at [`LeakCheck::start`] time.
    pub fn leaked_children(&self) -> Result<Vec<i32>, HarnessError> {
        let after = children_of_self()?;
        Ok(after.difference(&self.before).copied().collect())
    }

    /// Assert that no new children survived the test.
    ///
    /// Any leaked child is SIGKILLed and reaped (zombies count as leaks —
    /// an unreaped child is still an unreaped child), then reported via
    /// [`HarnessError::LeakedProcesses`].
    pub fn finish(self) -> Result<(), HarnessError> {
        let leaked = self.leaked_children()?;
        if leaked.is_empty() {
            return Ok(());
        }
        let mut report = Vec::with_capacity(leaked.len());
        for pid in leaked {
            let comm = read_comm(pid).unwrap_or_else(|| "<gone>".to_string());
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            reap(pid);
            report.push((pid, comm));
        }
        Err(HarnessError::LeakedProcesses { leaked: report })
    }
}

/// Scan /proc for direct children of the current process.
fn children_of_self() -> Result<BTreeSet<i32>, HarnessError> {
    let me = std::process::id() as i32;
    let entries = std::fs::read_dir("/proc")
        .map_err(|e| HarnessError::Internal(format!("cannot read /proc: {e}")))?;
    let mut children = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        // A process may vanish between readdir and read; ignore races.
        if ppid_of(pid) == Some(me) {
            children.insert(pid);
        }
    }
    Ok(children)
}

/// Parent pid from /proc/<pid>/stat, robust to spaces/parens in comm:
/// everything up to the *last* ')' is `pid (comm`, field 4 (ppid) is the
/// second token after it.
fn ppid_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    // rest = " <state> <ppid> ..."
    rest.split_ascii_whitespace().nth(1)?.parse().ok()
}

fn read_comm(pid: i32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim_end().to_string())
}

/// Reap a child with a short bounded waitpid(WNOHANG) loop so a killed
/// leak does not linger as a zombie (which would trip later LeakChecks).
fn reap(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut status: libc::c_int = 0;
    while Instant::now() < deadline {
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r != 0 {
            // r == pid (reaped) or r == -1 (not our child / already gone).
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// Platform guard
// ---------------------------------------------------------------------------

/// True when running on aarch64 Linux, the only platform Chronos targets.
pub fn is_aarch64_linux() -> bool {
    cfg!(all(target_arch = "aarch64", target_os = "linux"))
}

/// Skip the enclosing `#[test]` fn unless running on aarch64 Linux.
///
/// Expands to an early `return` after an explanatory `eprintln!`, so tests
/// on other platforms pass (as skipped) rather than fail.
///
/// ```ignore
/// #[test]
/// fn hits_breakpoint() {
///     chronos_tests::aarch64_linux_only!();
///     // ... live-process test body ...
/// }
/// ```
#[macro_export]
macro_rules! aarch64_linux_only {
    () => {
        if !$crate::is_aarch64_linux() {
            eprintln!(
                "SKIP {}: NOT RUN on this architecture; requires aarch64-linux, this host is {}-{}",
                module_path!(),
                std::env::consts::ARCH,
                std::env::consts::OS,
            );
            return;
        }
    };
}

// ---------------------------------------------------------------------------
// Artifact location
// ---------------------------------------------------------------------------

/// Absolute path of the workspace root (the directory containing the
/// top-level Cargo.toml, SPEC.md, examples/, ...).
pub fn workspace_root() -> Result<PathBuf, HarnessError> {
    // This crate lives at <root>/tests, so the root is our parent.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .ok_or_else(|| {
            HarnessError::Internal(format!(
                "CARGO_MANIFEST_DIR {} has no parent",
                manifest_dir.display()
            ))
        })?
        .to_path_buf();
    if !root.join("Cargo.toml").is_file() {
        return Err(HarnessError::Internal(format!(
            "expected workspace root at {} but found no Cargo.toml there",
            root.display()
        )));
    }
    Ok(root)
}

/// Path of the compiled debugger binary (`target/debug/chronos`),
/// honouring a `CARGO_TARGET_DIR` override.
pub fn chronos_binary() -> Result<PathBuf, HarnessError> {
    let target_dir = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => workspace_root()?.join("target"),
    };
    let bin = target_dir.join("debug").join("chronos");
    require_file(
        bin,
        "chronos binary",
        "run `cargo build --workspace` from the repository root first",
    )
}

/// Path of a compiled example target, e.g. `example_fixture("hello")`
/// -> `<root>/examples/build/hello`.
pub fn example_fixture(name: &str) -> Result<PathBuf, HarnessError> {
    let path = workspace_root()?.join("examples").join("build").join(name);
    require_file(
        path,
        &format!("example fixture `{name}`"),
        "run `make -C examples` (or `make examples`) from the repository root first",
    )
}

/// Path of a committed DWARF fixture binary in `tests/fixtures/`.
///
/// These are prebuilt copies of selected examples so DWARF unit tests do
/// not depend on the host gcc; regenerate with `scripts/regen_fixtures.sh`.
pub fn dwarf_fixture(name: &str) -> Result<PathBuf, HarnessError> {
    let path = workspace_root()?.join("tests").join("fixtures").join(name);
    require_file(
        path,
        &format!("DWARF fixture `{name}`"),
        "run `make fixtures` (scripts/regen_fixtures.sh) to rebuild and copy fixtures",
    )
}

fn require_file(path: PathBuf, what: &str, hint: &str) -> Result<PathBuf, HarnessError> {
    if path.is_file() {
        Ok(path)
    } else {
        Err(HarnessError::MissingArtifact {
            what: what.to_string(),
            path: path.display().to_string(),
            hint: hint.to_string(),
        })
    }
}

/// Write a machine-readable result file for the evidence directory.
///
/// Does nothing unless `CHRONOS_EVIDENCE_DIR` is set; then `value` is
/// written as pretty JSON to `<dir>/<relative>`. Tests call this with
/// what they actually observed, so the committed files under `evidence/`
/// are the output of a run and not hand-written.
pub fn write_evidence<T: serde::Serialize>(
    relative: &str,
    value: &T,
) -> Result<Option<PathBuf>, HarnessError> {
    let Some(dir) = std::env::var_os("CHRONOS_EVIDENCE_DIR") else {
        return Ok(None);
    };
    let path = PathBuf::from(dir).join(relative);
    let failed = |e: String| {
        HarnessError::Internal(format!("writing evidence file {}: {e}", path.display()))
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| failed(e.to_string()))?;
    }
    let mut text = serde_json::to_string_pretty(value).map_err(|e| failed(e.to_string()))?;
    text.push('\n');
    std::fs::write(&path, text).map_err(|e| failed(e.to_string()))?;
    Ok(Some(path))
}

/// Facts about where a result was produced, for evidence files: the
/// kernel, the platform, and whether it is a QEMU software-emulated
/// machine (QEMU's CPU model reports implementer 0x00, and the platform
/// names itself QEMU).
pub fn environment_note() -> serde_json::Value {
    let read = |p: &str| {
        std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let cpuinfo = read("/proc/cpuinfo");
    let implementer = cpuinfo
        .lines()
        .find(|l| l.starts_with("CPU implementer"))
        .and_then(|l| l.split(':').nth(1))
        .map(|v| v.trim().to_string());
    let vendor = read("/sys/class/dmi/id/sys_vendor");
    let product = read("/sys/class/dmi/id/product_name");
    let qemu_cpu = implementer.as_deref() == Some("0x00");
    let qemu_platform = vendor.contains("QEMU") || product.contains("QEMU");
    serde_json::json!({
        "arch": std::env::consts::ARCH,
        "os": std::env::consts::OS,
        "kernel": read("/proc/sys/kernel/osrelease"),
        "platform_vendor": vendor,
        "platform_product": product,
        "cpu_implementer": implementer,
        "software_emulated_cpu": qemu_cpu,
        "qemu_guest": qemu_platform,
        "real_arm64_hardware": if qemu_cpu || qemu_platform { "no" } else { "not determined" },
    })
}

//! Smoke tests for the harness itself: the watchdog, the leak detector,
//! the platform guard and the artifact locators. These must stay green
//! before any milestone test can be trusted.

use std::process::Command;
use std::time::{Duration, Instant};

use chronos_tests::{
    aarch64_linux_only, chronos_binary, example_fixture, process_test_guard, workspace_root,
    HarnessError, LeakCheck, Watchdog,
};

/// The watchdog must kill a hung child (and its process group) promptly.
#[test]
fn watchdog_kills_hung_process() {
    let _guard = process_test_guard();
    let wd = Watchdog::new(Duration::from_secs(2));
    let mut cmd = Command::new("sleep");
    cmd.arg("100");

    let started = Instant::now();
    let err = wd.run_command(cmd).expect_err("sleep 100 must time out");
    let elapsed = started.elapsed();

    let (pgid, timeout) = match &err {
        HarnessError::Timeout { pgid, timeout, .. } => (*pgid, *timeout),
        other => panic!("expected Timeout, got: {other}"),
    };
    assert_eq!(timeout, Duration::from_secs(2));
    assert!(
        elapsed < Duration::from_secs(30),
        "watchdog took {elapsed:?} to fire"
    );
    // The child must be dead and reaped: kill(pid, 0) fails once it is gone.
    let alive = unsafe { libc::kill(pgid, 0) } == 0;
    assert!(!alive, "pid {pgid} still alive after watchdog kill");
    let msg = err.to_string();
    assert!(
        msg.contains("sleep 100") && msg.contains("killed"),
        "timeout message not actionable: {msg}"
    );
}

/// A fast child passes through with its output captured.
#[test]
fn watchdog_passes_fast_process() {
    let _guard = process_test_guard();
    let wd = Watchdog::new(Duration::from_secs(10));
    let mut cmd = Command::new("echo");
    cmd.arg("watchdog-ok");
    let out = wd.run_command(cmd).expect("echo must succeed");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "watchdog-ok");
}

/// Closure variant: success within the deadline returns the value.
#[test]
fn watchdog_run_fn_returns_value() {
    let wd = Watchdog::new(Duration::from_secs(10));
    let v = wd.run_fn("quick", || 6 * 7).expect("closure must finish");
    assert_eq!(v, 42);
}

/// Closure variant: an over-deadline closure yields FnTimeout.
#[test]
fn watchdog_run_fn_times_out() {
    let wd = Watchdog::new(Duration::from_millis(200));
    let err = wd
        .run_fn("slow", || std::thread::sleep(Duration::from_secs(30)))
        .expect_err("slow closure must time out");
    match err {
        HarnessError::FnTimeout { ref name, .. } => assert_eq!(name, "slow"),
        other => panic!("expected FnTimeout, got: {other}"),
    }
}

/// The leak detector must catch a deliberately leaked child, kill it,
/// reap it, and name it in the error.
#[test]
fn leak_detector_catches_leaked_child() {
    let _guard = process_test_guard();
    let check = LeakCheck::start().expect("snapshot children");

    // Deliberately leak: spawn and drop the handle without wait/kill.
    let child = Command::new("sleep")
        .arg("100")
        .spawn()
        .expect("spawn sleep");
    let leaked_pid = child.id() as i32;
    drop(child);

    let err = check.finish().expect_err("leak must be detected");
    let leaked = match &err {
        HarnessError::LeakedProcesses { leaked } => leaked,
        other => panic!("expected LeakedProcesses, got: {other}"),
    };
    assert!(
        leaked.iter().any(|(pid, _)| *pid == leaked_pid),
        "leak report {leaked:?} does not contain pid {leaked_pid}"
    );

    // finish() must have killed AND reaped it: no process, no zombie.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let gone = !std::path::Path::new(&format!("/proc/{leaked_pid}")).exists();
        if gone || Instant::now() > deadline {
            assert!(gone, "leaked pid {leaked_pid} still present after finish()");
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// With nothing leaked, finish() is clean even across a spawn+wait cycle.
#[test]
fn leak_detector_clean_after_waited_child() {
    let _guard = process_test_guard();
    let check = LeakCheck::start().expect("snapshot children");
    let status = Command::new("true").status().expect("run true");
    assert!(status.success());
    check.finish().expect("no leak expected");
}

/// The platform guard must not skip on this project's target platform.
#[test]
fn platform_guard_passes_here() {
    aarch64_linux_only!();
    assert!(chronos_tests::is_aarch64_linux());
}

/// workspace_root() finds the actual repository root.
#[test]
fn workspace_root_is_real() {
    let root = workspace_root().expect("workspace root");
    assert!(root.join("Cargo.toml").is_file());
    assert!(root.join("SPEC.md").is_file(), "SPEC.md missing at root");
}

/// The hello example exists, runs under the watchdog, and prints its
/// known greeting ("hello, chronos" — verified against the binary).
#[test]
fn hello_fixture_runs() {
    aarch64_linux_only!();
    let _guard = process_test_guard();
    let hello = match example_fixture("hello") {
        Ok(p) => p,
        Err(e) => panic!("{e}"),
    };
    let wd = Watchdog::new(Duration::from_secs(10));
    let out = wd.run_command(Command::new(hello)).expect("hello runs");
    assert!(out.status.success(), "hello exited with {:?}", out.status);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "hello, chronos"
    );
}

/// chronos_binary() either resolves to a real file or fails with an
/// actionable hint (the CLI may not be built yet in early milestones).
#[test]
fn chronos_binary_lookup_is_actionable() {
    match chronos_binary() {
        Ok(p) => assert!(p.is_file()),
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains("cargo build --workspace"),
                "missing-binary error lacks build hint: {msg}"
            );
        }
    }
}

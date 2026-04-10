//! M5 acceptance (part 1): CFI-based backtraces against recursion.c.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_core::{Inferior, StopReason};
use std::path::PathBuf;

fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

#[test]
fn backtrace_at_recursion_depth_has_correct_frames() {
    // recurse(5) calls recurse(4) ... recurse(0). Break at the base case (n==0),
    // which is reached at the deepest recursion, and expect 6 recurse frames plus
    // main below them.
    let mut inf = Inferior::launch(&example("recursion"), &[]).expect("launch");
    // Line 4 (`int local = n * 2;`) runs on every call; break there and continue
    // until we are at the deepest call. Simpler: break at line 7 (`return local;`),
    // the base-case return, which executes exactly once at n==0.
    inf.set_breakpoint_source("recursion.c", 7).expect("bp");
    match inf.resume().expect("resume") {
        StopReason::Breakpoint { .. } => {}
        other => panic!("expected breakpoint, got {other:?}"),
    }

    let frames = inf.backtrace().expect("backtrace");
    // Frames: recurse (x6, n=0..5) then main.
    let recurse_frames: Vec<_> = frames
        .iter()
        .filter(|f| f.function.as_deref() == Some("recurse"))
        .collect();
    assert_eq!(
        recurse_frames.len(),
        6,
        "six recurse frames (n=0..5); got {}: {:#?}",
        recurse_frames.len(),
        frames
            .iter()
            .map(|f| (f.index, f.function.clone(), f.line))
            .collect::<Vec<_>>()
    );
    assert!(
        frames.iter().any(|f| f.function.as_deref() == Some("main")),
        "main present at the base of the stack"
    );

    // The innermost frame is at recursion.c:7.
    assert_eq!(frames[0].function.as_deref(), Some("recurse"));
    assert_eq!(frames[0].line, Some(7));

    // Return addresses were sane (no PAC bits with -mbranch-protection=none).
    assert!(
        frames.iter().all(|f| !f.pac_stripped),
        "no PAC bits expected"
    );
}

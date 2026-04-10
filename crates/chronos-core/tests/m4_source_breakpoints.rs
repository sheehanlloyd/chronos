//! M4 acceptance: source-level breakpoints resolve and hit, including the
//! multi-CU case and a loop-body breakpoint that fires once per iteration.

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
fn loop_body_breakpoint_hits_once_per_iteration() {
    // loop_counter.c:7 is `counter += i`, executed 100 times.
    let mut inf = Inferior::launch(&example("loop_counter"), &[]).expect("launch");
    let (id, _addr) = inf
        .set_breakpoint_source("loop_counter.c", 7)
        .expect("set src bp");

    let mut hits = 0;
    loop {
        match inf.resume().expect("resume") {
            StopReason::Breakpoint { .. } => hits += 1,
            StopReason::Exited { code } => {
                assert_eq!(code, 0, "clean exit");
                break;
            }
            other => panic!("unexpected stop: {other:?}"),
        }
        assert!(hits <= 1000, "runaway; breakpoint not advancing");
    }
    assert_eq!(hits, 100, "loop body hit once per iteration");
    let recorded = inf.breakpoints().find(|b| b.id == id).map(|b| b.hits);
    assert_eq!(recorded, Some(100));
}

#[test]
fn multi_cu_breakpoint_resolves_and_hits() {
    // The breakpoint is in the *second* compilation unit — the multi-CU case.
    let mut inf = Inferior::launch(&example("multi_cu"), &[]).expect("launch");
    let (_id, addr) = inf
        .set_breakpoint_source("multi_cu_b.c", 2)
        .expect("set src bp");

    match inf.resume().expect("resume") {
        StopReason::Breakpoint { addr: hit } => {
            assert_eq!(hit, addr, "hit the resolved address");
            // The source position at the stop is multi_cu_b.c:2.
            let row = inf.source_at(hit).expect("source at stop");
            assert_eq!(row.line, 2);
            assert_eq!(row.file.rsplit('/').next().unwrap(), "multi_cu_b.c");
        }
        other => panic!("expected breakpoint, got {other:?}"),
    }
    let final_stop = inf.resume().expect("resume 2");
    assert!(matches!(final_stop, StopReason::Exited { code: 0 }));
}

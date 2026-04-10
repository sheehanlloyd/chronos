//! M4 source-level `step`/`next` semantics.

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

fn line_at(inf: &Inferior) -> Option<u64> {
    inf.source_at(inf.pc().ok()?).map(|r| r.line)
}

#[test]
fn next_advances_source_lines_and_steps_over_printf() {
    // loop_counter: break at main (post-prologue), then `next` should walk the
    // source lines without descending into printf's libc code.
    let mut inf = Inferior::launch(&example("loop_counter"), &[]).expect("launch");
    inf.set_breakpoint_function("main").expect("bp main");
    inf.resume().expect("resume to main");

    let start_line = line_at(&inf).expect("line at main");
    // Take several source-line steps; each must land on a known line, and we must
    // never end up in a file other than loop_counter.c (which would mean we dived
    // into libc).
    let mut seen_lines = vec![start_line];
    for _ in 0..6 {
        match inf.next_line().expect("next") {
            StopReason::SingleStep => {
                let row = inf.source_at(inf.pc().unwrap()).expect("row after next");
                assert_eq!(
                    row.file.rsplit('/').next().unwrap(),
                    "loop_counter.c",
                    "next stayed in the user's source file"
                );
                seen_lines.push(row.line);
            }
            StopReason::Exited { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
    // The line moved at least once.
    assert!(
        seen_lines.iter().any(|&l| l != start_line),
        "source line advanced: {seen_lines:?}"
    );
}

#[test]
fn step_descends_into_called_function_with_line_info() {
    // recursion: at the recursive call line, `step` enters `recurse` again.
    let mut inf = Inferior::launch(&example("recursion"), &[]).expect("launch");
    inf.set_breakpoint_source("recursion.c", 10)
        .expect("bp line 10"); // return local + recurse(n-1)
    inf.resume().expect("resume");
    assert_eq!(line_at(&inf), Some(10));

    // Step into the recursive call: we should arrive inside recurse (line 3 or 4).
    inf.step_line().expect("step");
    let row = inf.source_at(inf.pc().unwrap()).expect("row");
    assert_eq!(row.file.rsplit('/').next().unwrap(), "recursion.c");
    assert!(
        row.line == 3 || row.line == 4,
        "stepped into recurse, got line {}",
        row.line
    );
}

//! M5 acceptance (part 2): variable inspection — `print` in a chosen frame, and
//! reading a struct through a pointer.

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
fn print_parameter_in_a_selected_frame() {
    // recurse(5)..recurse(0). Break at line 4 (`int local = n * 2;`) and continue
    // to the deepest call (n==0). Then n should be 0 in frame 0, 1 in frame 1, etc.
    let mut inf = Inferior::launch(&example("recursion"), &[]).expect("launch");
    inf.set_breakpoint_source("recursion.c", 4).expect("bp");
    // Advance to n==0: keep going until `print n` reads 0.
    loop {
        match inf.resume().expect("resume") {
            StopReason::Breakpoint { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
        if inf.print_expression("n").expect("print n") == "0" {
            break;
        }
    }

    // Frame 0 is recurse(0). Selecting frame 3 should show n == 3.
    assert_eq!(inf.print_expression("n").unwrap(), "0", "frame 0 n");
    inf.select_frame(3).expect("select frame 3");
    assert_eq!(inf.print_expression("n").unwrap(), "3", "frame 3 n");
    // `local` in frame 3 is n*2 == 6.
    assert_eq!(inf.print_expression("local").unwrap(), "6", "frame 3 local");
}

#[test]
fn print_struct_through_pointer_after_free() {
    // use_after_free: after free, `*p` still shows the (dangling) struct contents.
    let mut inf = Inferior::launch(&example("use_after_free"), &[]).expect("launch");
    // Break at the printf line (line 24), by which point value=1337, tag="corrupted".
    inf.set_breakpoint_source("use_after_free.c", 24)
        .expect("bp");
    match inf.resume().expect("resume") {
        StopReason::Breakpoint { .. } => {}
        other => panic!("unexpected: {other:?}"),
    }

    let deref = inf.print_expression("*p").expect("print *p");
    assert!(deref.contains("value = 1337"), "struct value: {deref}");
    assert!(deref.contains("corrupted"), "struct tag: {deref}");

    // Field access and arrow forms too.
    assert_eq!(inf.print_expression("p->value").unwrap(), "1337");
    assert_eq!(inf.print_expression("(*p).value").unwrap(), "1337");
}

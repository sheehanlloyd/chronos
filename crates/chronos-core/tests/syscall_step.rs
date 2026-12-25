//! Live `stepi` across system calls: one instruction per step, the system
//! call included.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_arch::encoding::is_svc;
use chronos_core::{Inferior, StopReason};
use chronos_dwarf::ElfImage;
use std::path::PathBuf;

fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

/// Step `loop_counter` one instruction at a time from `main` to its exit.
/// `printf` makes system calls that return (`write` among them) before the
/// final `exit_group`. Every step has to report a completed step and move the
/// program counter, and the instruction after an `svc` has to run on the very
/// next step.
#[test]
fn stepi_over_a_system_call_is_one_step() {
    let bin = example("loop_counter");
    let main = ElfImage::load(&bin)
        .unwrap()
        .symbol("main")
        .unwrap()
        .expect("main symbol present");
    let mut inf = Inferior::launch(&bin, &[]).expect("launch");
    inf.set_breakpoint_module(main, None).expect("set bp");
    inf.resume().expect("resume to main");

    let mut returned_svcs = 0u32;
    let mut exit = None;
    for n in 1..=500_000u32 {
        let pc = inf.pc().unwrap();
        let bytes = inf.read_mem(pc, 4).expect("read instruction");
        let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let stop = inf.step_instruction().expect("stepi");
        if let StopReason::Exited { code } = stop {
            assert!(is_svc(word), "the process exits from a system call");
            exit = Some(code);
            break;
        }
        assert_eq!(
            stop,
            StopReason::SingleStep,
            "stepi {n} over {word:#010x} at {pc} (svc: {})",
            is_svc(word)
        );
        let now = inf.pc().unwrap();
        assert_ne!(now, pc, "stepi {n} at {pc} did not run an instruction");
        if is_svc(word) {
            assert_eq!(now.raw(), pc.raw() + 4, "a system call returns to pc + 4");
            returned_svcs += 1;
        }
    }
    assert_eq!(exit, Some(0), "loop_counter exits with status 0");
    assert!(
        returned_svcs >= 1,
        "the run stepped over at least one system call that returned"
    );
    println!("stepped over {returned_svcs} returning system call(s)");
}

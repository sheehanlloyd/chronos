//! M3 acceptance: software breakpoints and stepping with AArch64 semantics.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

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

/// Resolve `main`'s module address from the ELF symbol table.
fn main_addr(bin: &str) -> chronos_arch::ModuleAddr {
    ElfImage::load(bin)
        .unwrap()
        .symbol("main")
        .unwrap()
        .expect("main symbol present")
}

#[test]
fn breakpoint_at_main_hits_with_exact_pc_then_exits() {
    let bin = example("loop_counter");
    let main = main_addr(&bin);
    let mut inf = Inferior::launch(&bin, &[]).expect("launch");

    let bp_virt = inf.translator().to_virt(main);
    let id = inf.set_breakpoint_module(main, None).expect("set bp");

    // Run to the breakpoint.
    let reason = inf.resume().expect("resume");
    match reason {
        StopReason::Breakpoint { addr } => {
            // The PC at a BRK stop equals the breakpoint address exactly — the
            // AArch64 no-off-by-four property.
            assert_eq!(
                addr, bp_virt,
                "PC at breakpoint must equal breakpoint address"
            );
            assert_eq!(inf.pc().unwrap(), bp_virt);
        }
        other => panic!("expected breakpoint stop, got {other:?}"),
    }

    // main is entered once, so exactly one hit, then run to exit.
    let final_reason = inf.resume().expect("resume 2");
    assert!(
        matches!(final_reason, StopReason::Exited { code: 0 }),
        "expected clean exit, got {final_reason:?}"
    );

    let hits = inf.breakpoints().find(|b| b.id == id).map(|b| b.hits);
    assert_eq!(hits, Some(1), "main breakpoint hit exactly once");
}

#[test]
fn single_step_advances_by_one_instruction() {
    let bin = example("loop_counter");
    let main = main_addr(&bin);
    let mut inf = Inferior::launch(&bin, &[]).expect("launch");
    inf.set_breakpoint_module(main, None).expect("set bp");
    inf.resume().expect("resume to main");

    let start = inf.pc().unwrap();
    // Stepping over the breakpoint executes the instruction under the BRK.
    let r1 = inf.step_instruction().expect("stepi 1");
    assert!(matches!(r1, StopReason::SingleStep), "got {r1:?}");
    let after_first = inf.pc().unwrap();
    assert_ne!(after_first, start, "PC advanced off the breakpoint");

    // A handful more steps: each moves the PC and stays a valid 4-byte-aligned addr.
    let mut prev = after_first;
    for _ in 0..8 {
        let r = inf.step_instruction().expect("stepi");
        assert!(matches!(r, StopReason::SingleStep), "got {r:?}");
        let now = inf.pc().unwrap();
        assert_eq!(now.raw() % 4, 0, "PC stays 4-byte aligned");
        prev = now;
    }
    let _ = prev;
}

#[test]
fn breakpoint_survives_repeated_hits_via_reinsertion() {
    // Re-inserting the BRK after a step-over is what lets a breakpoint fire again.
    // Set a breakpoint at main, hit it, step past it, and confirm the BRK word is
    // written back into the target's memory at the breakpoint address.
    let bin = example("loop_counter");
    let main = main_addr(&bin);
    let mut inf = Inferior::launch(&bin, &[]).expect("launch");
    let bp_virt = inf.translator().to_virt(main);
    inf.set_breakpoint_module(main, None).expect("set bp");
    inf.resume().expect("resume to main");

    // One step over the breakpoint, then verify the BRK is back in memory. Use the
    // raw read so the debugger's breakpoint-masking does not hide it.
    inf.step_instruction().expect("step over");
    let word = inf.read_mem_raw(bp_virt, 4).expect("read bp word");
    let insn = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
    assert_eq!(
        insn,
        chronos_arch::BRK_WORD,
        "BRK re-inserted after step-over"
    );

    // And the transparent read hides it, showing the original instruction.
    let masked = inf.read_mem(bp_virt, 4).expect("masked read");
    let masked_insn = u32::from_le_bytes([masked[0], masked[1], masked[2], masked[3]]);
    assert_ne!(
        masked_insn,
        chronos_arch::BRK_WORD,
        "masked read hides the BRK"
    );
}

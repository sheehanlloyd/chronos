//! M2 acceptance: for both a PIE and a non-PIE build of the same source, the ELF
//! `e_entry` translated through the resolved load base lands inside an executable
//! mapping of the live process.

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

use chronos_arch::VirtAddr;
use chronos_dwarf::{proc, resolve_load_base, ElfImage};
use chronos_ptrace::Tracee;
use std::path::PathBuf;

fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

fn assert_entry_in_executable_mapping(binary: &str, expect_pie: bool) {
    let elf = ElfImage::load(binary).expect("load elf");
    assert_eq!(elf.is_pie(), expect_pie, "PIE-ness of {binary}");

    let tracee = Tracee::launch(binary, &[]).expect("launch");
    let pid = tracee.pid();

    let translator = resolve_load_base(pid, &elf).expect("resolve load base");
    if !expect_pie {
        assert_eq!(translator.base(), 0, "non-PIE base must be 0");
    }

    let entry_virt: VirtAddr = translator.to_virt(elf.entry());
    let maps = proc::read_maps(pid).expect("read maps");
    let in_exec = maps
        .iter()
        .any(|m| m.x && entry_virt.raw() >= m.start && entry_virt.raw() < m.end);
    assert!(
        in_exec,
        "translated entry {entry_virt} (base {:#x}, e_entry {}) not in any executable mapping",
        translator.base(),
        elf.entry()
    );

    // Reverse translation is exact.
    assert_eq!(translator.to_module(entry_virt), elf.entry());
}

#[test]
fn pie_entry_translates_into_executable_mapping() {
    assert_entry_in_executable_mapping(&example("hello"), true);
}

#[test]
fn non_pie_entry_translates_into_executable_mapping() {
    assert_entry_in_executable_mapping(&example("hello_nopie"), false);
}

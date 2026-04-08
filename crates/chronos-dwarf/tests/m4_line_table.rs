//! M4 line-table tests against the committed example binaries. Ground truth was
//! taken from `readelf --debug-dump=decodedline`.

use chronos_arch::ModuleAddr;
use chronos_dwarf::{ElfImage, LineTable};
use std::path::PathBuf;

fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

fn table(name: &str) -> LineTable {
    let elf = ElfImage::load(&example(name)).expect("load");
    LineTable::build(&elf).expect("build line table")
}

#[test]
fn loop_counter_specific_mappings() {
    let lt = table("loop_counter");
    // Line 7 (`counter += i`) begins at 0x76c.
    assert_eq!(lt.addresses_for_line("loop_counter.c", 7), vec![0x76c]);
    // Address 0x76c maps back to line 7.
    let row = lt
        .line_for_address(ModuleAddr(0x76c))
        .expect("row at 0x76c");
    assert_eq!(row.line, 7);
    // Address 0x760 is line 4 (`long counter = 0`).
    assert_eq!(lt.line_for_address(ModuleAddr(0x760)).unwrap().line, 4);
}

#[test]
fn multi_cu_both_units_present() {
    // The classic single-CU bug would drop one of these files.
    let lt = table("multi_cu");
    let files = lt.files();
    assert!(
        files.iter().any(|f| f == "multi_cu_a.c"),
        "files: {files:?}"
    );
    assert!(
        files.iter().any(|f| f == "multi_cu_b.c"),
        "files: {files:?}"
    );

    // multi_cu_b.c line 2 (`sum = a + b`) is at 0x798.
    assert_eq!(lt.addresses_for_line("multi_cu_b.c", 2), vec![0x798]);
    let row = lt
        .line_for_address(ModuleAddr(0x798))
        .expect("row at 0x798");
    assert_eq!(row.line, 2);
    assert_eq!(row.file.rsplit('/').next().unwrap(), "multi_cu_b.c");
}

#[test]
fn is_stmt_rows_round_trip() {
    // Property (over the fixture): every is_stmt row's address resolves back to a
    // row with the same line. This guards the address→line lookup.
    for name in ["loop_counter", "recursion", "multi_cu", "use_after_free"] {
        let lt = table(name);
        for row in lt.rows() {
            if row.end_sequence || !row.is_stmt {
                continue;
            }
            let looked = lt
                .line_for_address(ModuleAddr(row.addr))
                .unwrap_or_else(|| panic!("{name}: no row for {:#x}", row.addr));
            assert_eq!(
                looked.line, row.line,
                "{name}: address {:#x} expected line {} got {}",
                row.addr, row.line, looked.line
            );
        }
    }
}

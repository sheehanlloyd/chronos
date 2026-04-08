//! M4 DIE-index and type-model tests against committed fixtures.

use chronos_dwarf::types::{Encoding, Type};
use chronos_dwarf::{DwarfInfo, ElfImage};
use std::path::PathBuf;

fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

fn info(name: &str) -> DwarfInfo {
    let elf = ElfImage::load(&example(name)).expect("load");
    DwarfInfo::build(&elf).expect("build dwarf info")
}

#[test]
fn recurse_subprogram_and_parameter() {
    let di = info("recursion");
    let sp = di.subprogram_by_name("recurse").expect("recurse present");
    // frame_base is normally DW_OP_call_frame_cfa (single opcode 0x9c).
    assert_eq!(
        sp.frame_base.as_deref(),
        Some(&[0x9c][..]),
        "frame_base is call_frame_cfa"
    );

    // Parameter `n` is an int (signed, 4 bytes).
    let n = sp
        .variables
        .iter()
        .find(|v| v.name == "n" && v.is_param)
        .expect("param n");
    let ty = n.ty.expect("n has a type");
    match di.types.strip(ty).expect("strip n").0 {
        Type::Base {
            name,
            encoding,
            size,
        } => {
            assert_eq!(name, "int");
            assert_eq!(*encoding, Encoding::Signed);
            assert_eq!(*size, 4);
        }
        other => panic!("n should be a base int, got {other:?}"),
    }
    assert!(n.location.is_some(), "n has a location expression");
    // The local `local` is present too.
    assert!(sp
        .variables
        .iter()
        .any(|v| v.name == "local" && !v.is_param));
}

#[test]
fn use_after_free_struct_layout_and_unsigned_char() {
    let di = info("use_after_free");
    let mut found = None;
    // Scan the main function's `p` pointer type down to the struct.
    let main = di.subprogram_by_name("main").expect("main");
    let p = main
        .variables
        .iter()
        .find(|v| v.name == "p")
        .expect("var p");
    let (pty, _) = di.types.strip(p.ty.expect("p typed")).expect("strip p");
    if let Type::Pointer {
        target: Some(t), ..
    } = pty
    {
        if let Some((
            Type::Struct {
                name,
                members,
                size,
            },
            _,
        )) = di.types.strip(*t)
        {
            found = Some((name.clone(), members.clone(), *size));
        }
    }
    let (name, members, size) = found.expect("payload struct reachable from p");
    assert_eq!(name, "payload");
    assert!(size >= 20, "struct at least int + char[16]");

    // Member `value` is int; member `tag` is char[16] with UNSIGNED char on AArch64.
    let value = members
        .iter()
        .find(|m| m.name == "value")
        .expect("value member");
    match di.types.strip(value.ty.unwrap()).unwrap().0 {
        Type::Base {
            encoding: Encoding::Signed,
            size: 4,
            ..
        } => {}
        other => panic!("value should be signed int, got {other:?}"),
    }
    let tag = members
        .iter()
        .find(|m| m.name == "tag")
        .expect("tag member");
    match di.types.strip(tag.ty.unwrap()).unwrap().0 {
        Type::Array {
            element: Some(elem),
            count,
        } => {
            assert_eq!(*count, Some(16), "tag is char[16]");
            match di.types.strip(*elem).unwrap().0 {
                Type::Base { encoding, .. } => assert_eq!(
                    *encoding,
                    Encoding::UnsignedChar,
                    "plain char is unsigned on AArch64 (trust DW_AT_encoding)"
                ),
                other => panic!("tag element should be a char base type, got {other:?}"),
            }
        }
        other => panic!("tag should be an array, got {other:?}"),
    }
    // tag begins at offset 4 (after the int).
    assert_eq!(tag.offset, 4);
}

//! The DIE index: subprograms, their parameters and locals with scope ranges, and
//! the resolved type table.
//!
//! Built in two passes per compilation unit — first every type DIE, then the
//! subprogram tree with lexical-block scoping — so that a variable's `DW_AT_type`
//! reference always resolves. Locations are kept as raw DWARF expression bytes (or
//! a location-list offset) for the evaluator in `chronos-core`; nothing here evaluates them.

use crate::dwarf::{with_dwarf, Reader};
use crate::elf::ElfImage;
use crate::error::Result;
use crate::types::{Enumerator, Member, Type, TypeIndex, TypeKey};
use chronos_arch::ModuleAddr;
use gimli::AttributeValue;

/// A variable's location: either an inline DWARF expression or a reference into
/// the location lists (resolved per-PC at evaluation time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationExpr {
    /// An inline `DW_AT_location` expression (raw opcode bytes).
    Expr(Vec<u8>),
    /// A `.debug_loclists`/`.debug_loc` offset.
    LocList(u64),
}

/// A parameter or local variable.
#[derive(Clone, Debug)]
pub struct Variable {
    /// Variable name (may be empty for anonymous).
    pub name: String,
    /// The variable's type.
    pub ty: Option<TypeKey>,
    /// Where the variable lives, if a location was recorded.
    pub location: Option<LocationExpr>,
    /// The module-relative PC range over which the variable is in scope.
    pub scope: (u64, u64),
    /// True for a formal parameter, false for a local.
    pub is_param: bool,
}

/// A function.
#[derive(Clone, Debug)]
pub struct Subprogram {
    /// Function name.
    pub name: String,
    /// Module-relative low PC (inclusive).
    pub low_pc: u64,
    /// Module-relative high PC (exclusive).
    pub high_pc: u64,
    /// `DW_AT_frame_base` expression bytes (normally `DW_OP_call_frame_cfa`).
    pub frame_base: Option<Vec<u8>>,
    /// Compilation-unit index (for resolving type keys).
    pub unit_index: usize,
    /// Parameters and locals.
    pub variables: Vec<Variable>,
}

impl Subprogram {
    /// Whether `addr` (module-relative) lies within this function.
    pub fn contains(&self, addr: u64) -> bool {
        addr >= self.low_pc && addr < self.high_pc
    }
}

/// The resolved debug-information index for a module.
#[derive(Default)]
pub struct DwarfInfo {
    /// All functions with debug info.
    pub subprograms: Vec<Subprogram>,
    /// The resolved type table.
    pub types: TypeIndex,
    /// File-scope variables that have a location, as `(compilation-unit index,
    /// variable)`. Declarations without storage (`extern`) are not listed.
    pub globals: Vec<(usize, Variable)>,
}

impl DwarfInfo {
    /// Build the DIE index and type table for `elf`.
    pub fn build(elf: &ElfImage) -> Result<DwarfInfo> {
        let mut info = DwarfInfo::default();
        with_dwarf(elf, |dwarf, _| {
            let mut units = dwarf.units();
            let mut unit_index = 0usize;
            while let Some(header) = units.next()? {
                let unit = dwarf.unit(header)?;
                collect_types(dwarf, &unit, unit_index, &mut info.types)?;
                collect_subprograms(dwarf, &unit, unit_index, &mut info.subprograms)?;
                collect_globals(dwarf, &unit, unit_index, &mut info.globals)?;
                unit_index += 1;
            }
            Ok(())
        })?;
        tracing::debug!(
            target: "chronos::die",
            subprograms = info.subprograms.len(),
            types = info.types.len(),
            "DIE index built"
        );
        Ok(info)
    }

    /// The innermost subprogram containing `addr` (module-relative).
    pub fn subprogram_at(&self, addr: ModuleAddr) -> Option<&Subprogram> {
        self.subprograms
            .iter()
            .filter(|s| s.contains(addr.raw()))
            .min_by_key(|s| s.high_pc - s.low_pc)
    }

    /// A file-scope variable by name. When several compilation units define one
    /// with this name (file-local `static`s), the one in `prefer_unit` wins,
    /// otherwise the first found.
    pub fn global_by_name(&self, name: &str, prefer_unit: Option<usize>) -> Option<&Variable> {
        let mut matching = self.globals.iter().filter(|(_, v)| v.name == name);
        let first = matching.next()?;
        if Some(first.0) == prefer_unit {
            return Some(&first.1);
        }
        matching
            .find(|(unit, _)| Some(*unit) == prefer_unit)
            .map(|(_, v)| v)
            .or(Some(&first.1))
    }

    /// A subprogram by exact name.
    pub fn subprogram_by_name(&self, name: &str) -> Option<&Subprogram> {
        self.subprograms.iter().find(|s| s.name == name)
    }
}

// ---- type collection -------------------------------------------------------

fn collect_types(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    types: &mut TypeIndex,
) -> Result<()> {
    let mut tree = unit.entries_tree(None)?;
    let root = tree.root()?;
    walk_types(dwarf, unit, unit_index, root, types)
}

fn walk_types(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    node: gimli::EntriesTreeNode<Reader<'_>>,
    types: &mut TypeIndex,
) -> Result<()> {
    let entry = node.entry();
    let offset = entry.offset().0;
    if let Some(ty) = build_type(dwarf, unit, unit_index, entry)? {
        types.insert((unit_index, offset), ty);
    }
    let mut children = node.children();
    while let Some(child) = children.next()? {
        walk_types(dwarf, unit, unit_index, child, types)?;
    }
    Ok(())
}

fn build_type(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Result<Option<Type>> {
    let ty = match entry.tag() {
        gimli::DW_TAG_base_type => Type::Base {
            name: name_of(dwarf, unit, entry).unwrap_or_default(),
            encoding: crate::types::Encoding::from_raw(encoding_attr(entry).unwrap_or(0)),
            size: udata(entry, gimli::DW_AT_byte_size).unwrap_or(0),
        },
        gimli::DW_TAG_pointer_type => Type::Pointer {
            target: type_ref(entry, unit_index),
            size: udata(entry, gimli::DW_AT_byte_size).unwrap_or(8),
        },
        gimli::DW_TAG_typedef => Type::Typedef {
            name: name_of(dwarf, unit, entry).unwrap_or_default(),
            target: type_ref(entry, unit_index),
        },
        gimli::DW_TAG_const_type => Type::Const {
            target: type_ref(entry, unit_index),
        },
        gimli::DW_TAG_volatile_type => Type::Volatile {
            target: type_ref(entry, unit_index),
        },
        gimli::DW_TAG_structure_type => Type::Struct {
            name: name_of(dwarf, unit, entry).unwrap_or_default(),
            size: udata(entry, gimli::DW_AT_byte_size).unwrap_or(0),
            members: members_of(dwarf, unit, unit_index, entry)?,
        },
        gimli::DW_TAG_union_type => Type::Union {
            name: name_of(dwarf, unit, entry).unwrap_or_default(),
            size: udata(entry, gimli::DW_AT_byte_size).unwrap_or(0),
            members: members_of(dwarf, unit, unit_index, entry)?,
        },
        gimli::DW_TAG_enumeration_type => Type::Enum {
            name: name_of(dwarf, unit, entry).unwrap_or_default(),
            size: udata(entry, gimli::DW_AT_byte_size).unwrap_or(4),
            enumerators: enumerators_of(dwarf, unit, entry)?,
        },
        gimli::DW_TAG_array_type => Type::Array {
            element: type_ref(entry, unit_index),
            count: array_count(unit, entry)?,
        },
        _ => return Ok(None),
    };
    Ok(Some(ty))
}

/// Read the members of a struct/union by iterating its `DW_TAG_member` children.
fn members_of(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Result<Vec<Member>> {
    let mut tree = unit.entries_tree(Some(entry.offset()))?;
    let root = tree.root()?;
    let mut members = Vec::new();
    let mut children = root.children();
    while let Some(child) = children.next()? {
        let ce = child.entry();
        if ce.tag() != gimli::DW_TAG_member {
            continue;
        }
        members.push(Member {
            name: name_of(dwarf, unit, ce).unwrap_or_default(),
            ty: type_ref(ce, unit_index),
            offset: udata(ce, gimli::DW_AT_data_member_location).unwrap_or(0),
        });
    }
    Ok(members)
}

fn enumerators_of(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Result<Vec<Enumerator>> {
    let mut tree = unit.entries_tree(Some(entry.offset()))?;
    let root = tree.root()?;
    let mut out = Vec::new();
    let mut children = root.children();
    while let Some(child) = children.next()? {
        let ce = child.entry();
        if ce.tag() != gimli::DW_TAG_enumerator {
            continue;
        }
        let value = ce
            .attr_value(gimli::DW_AT_const_value)
            .ok()
            .flatten()
            .and_then(|v| {
                v.sdata_value()
                    .or_else(|| v.udata_value().map(|u| u as i64))
            })
            .unwrap_or(0);
        out.push(Enumerator {
            name: name_of(dwarf, unit, ce).unwrap_or_default(),
            value,
        });
    }
    Ok(out)
}

/// The element count of an array from its `DW_TAG_subrange_type` child.
fn array_count(
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Result<Option<u64>> {
    let mut tree = unit.entries_tree(Some(entry.offset()))?;
    let root = tree.root()?;
    let mut children = root.children();
    while let Some(child) = children.next()? {
        let ce = child.entry();
        if ce.tag() != gimli::DW_TAG_subrange_type {
            continue;
        }
        if let Some(count) = udata(ce, gimli::DW_AT_count) {
            return Ok(Some(count));
        }
        if let Some(upper) = udata(ce, gimli::DW_AT_upper_bound) {
            return Ok(Some(upper + 1));
        }
    }
    Ok(None)
}

// ---- subprogram collection -------------------------------------------------

fn collect_subprograms(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    out: &mut Vec<Subprogram>,
) -> Result<()> {
    let mut tree = unit.entries_tree(None)?;
    let root = tree.root()?;
    let mut children = root.children();
    while let Some(child) = children.next()? {
        walk_for_subprograms(dwarf, unit, unit_index, child, out)?;
    }
    Ok(())
}

fn walk_for_subprograms(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    node: gimli::EntriesTreeNode<Reader<'_>>,
    out: &mut Vec<Subprogram>,
) -> Result<()> {
    let entry = node.entry();
    if entry.tag() == gimli::DW_TAG_subprogram {
        if let Some(low) = addr_attr(entry, gimli::DW_AT_low_pc) {
            let high = high_pc(entry, low);
            let mut sp = Subprogram {
                name: name_of(dwarf, unit, entry).unwrap_or_default(),
                low_pc: low,
                high_pc: high,
                frame_base: exprloc(entry, gimli::DW_AT_frame_base),
                unit_index,
                variables: Vec::new(),
            };
            let scope = (low, high);
            collect_vars(dwarf, unit, unit_index, node, scope, &mut sp.variables)?;
            out.push(sp);
            return Ok(());
        }
    }
    // Descend into non-subprogram nodes (namespaces, CU root) to find functions.
    let mut children = node.children();
    while let Some(child) = children.next()? {
        walk_for_subprograms(dwarf, unit, unit_index, child, out)?;
    }
    Ok(())
}

/// Collect the variables declared directly under the compilation unit that have
/// storage (a `DW_AT_location`). Their scope is the whole address space.
fn collect_globals(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    out: &mut Vec<(usize, Variable)>,
) -> Result<()> {
    let mut tree = unit.entries_tree(None)?;
    let root = tree.root()?;
    let mut children = root.children();
    while let Some(child) = children.next()? {
        let ce = child.entry();
        if ce.tag() != gimli::DW_TAG_variable {
            continue;
        }
        let Some(location) = location_of(ce) else {
            continue;
        };
        out.push((
            unit_index,
            Variable {
                name: name_of(dwarf, unit, ce).unwrap_or_default(),
                ty: type_ref(ce, unit_index),
                location: Some(location),
                scope: (0, u64::MAX),
                is_param: false,
            },
        ));
    }
    Ok(())
}

/// Collect variables under a subprogram (or lexical block) subtree, tracking the
/// scope PC range as lexical blocks narrow it.
fn collect_vars(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    unit_index: usize,
    node: gimli::EntriesTreeNode<Reader<'_>>,
    scope: (u64, u64),
    out: &mut Vec<Variable>,
) -> Result<()> {
    let mut children = node.children();
    while let Some(child) = children.next()? {
        let ce = child.entry();
        match ce.tag() {
            gimli::DW_TAG_formal_parameter | gimli::DW_TAG_variable => {
                out.push(Variable {
                    name: name_of(dwarf, unit, ce).unwrap_or_default(),
                    ty: type_ref(ce, unit_index),
                    location: location_of(ce),
                    scope,
                    is_param: ce.tag() == gimli::DW_TAG_formal_parameter,
                });
            }
            gimli::DW_TAG_lexical_block => {
                let inner = match addr_attr(ce, gimli::DW_AT_low_pc) {
                    Some(low) => (low, high_pc(ce, low)),
                    None => scope,
                };
                collect_vars(dwarf, unit, unit_index, child, inner, out)?;
            }
            _ => {
                collect_vars(dwarf, unit, unit_index, child, scope, out)?;
            }
        }
    }
    Ok(())
}

// ---- attribute helpers -----------------------------------------------------

fn name_of(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
) -> Option<String> {
    let value = entry.attr_value(gimli::DW_AT_name).ok().flatten()?;
    dwarf
        .attr_string(unit, value)
        .ok()
        .map(|s| s.to_string_lossy().into_owned())
}

fn udata(entry: &gimli::DebuggingInformationEntry<Reader<'_>>, name: gimli::DwAt) -> Option<u64> {
    entry
        .attr_value(name)
        .ok()
        .flatten()
        .and_then(|v| v.udata_value())
}

fn addr_attr(
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    name: gimli::DwAt,
) -> Option<u64> {
    match entry.attr_value(name).ok().flatten()? {
        AttributeValue::Addr(a) => Some(a),
        _ => None,
    }
}

/// `DW_AT_high_pc` is either an absolute address or an offset from `low`.
fn high_pc(entry: &gimli::DebuggingInformationEntry<Reader<'_>>, low: u64) -> u64 {
    match entry.attr_value(gimli::DW_AT_high_pc).ok().flatten() {
        Some(AttributeValue::Addr(a)) => a,
        Some(v) => v.udata_value().map(|off| low + off).unwrap_or(low),
        None => low,
    }
}

fn type_ref(
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    unit_index: usize,
) -> Option<TypeKey> {
    match entry.attr_value(gimli::DW_AT_type).ok().flatten()? {
        AttributeValue::UnitRef(off) => Some((unit_index, off.0)),
        _ => None,
    }
}

/// `DW_AT_encoding` is reported by gimli as an `Encoding(DwAte)` value, not a raw
/// integer, so read it explicitly (falling back to any integer form).
fn encoding_attr(entry: &gimli::DebuggingInformationEntry<Reader<'_>>) -> Option<u16> {
    match entry.attr_value(gimli::DW_AT_encoding).ok().flatten()? {
        AttributeValue::Encoding(e) => Some(e.0 as u16),
        other => other.udata_value().map(|u| u as u16),
    }
}

/// A single-location DWARF expression can arrive as either an `Exprloc` or a
/// `Block` form (`DW_FORM_block*`); accept both.
fn exprloc(
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    name: gimli::DwAt,
) -> Option<Vec<u8>> {
    match entry.attr_value(name).ok().flatten()? {
        AttributeValue::Exprloc(expr) => Some(expr.0.slice().to_vec()),
        AttributeValue::Block(data) => Some(data.slice().to_vec()),
        _ => None,
    }
}

fn location_of(entry: &gimli::DebuggingInformationEntry<Reader<'_>>) -> Option<LocationExpr> {
    match entry.attr_value(gimli::DW_AT_location).ok().flatten()? {
        AttributeValue::Exprloc(expr) => Some(LocationExpr::Expr(expr.0.slice().to_vec())),
        AttributeValue::Block(data) => Some(LocationExpr::Expr(data.slice().to_vec())),
        AttributeValue::LocationListsRef(off) => Some(LocationExpr::LocList(off.0 as u64)),
        AttributeValue::SecOffset(off) => Some(LocationExpr::LocList(off as u64)),
        _ => None,
    }
}

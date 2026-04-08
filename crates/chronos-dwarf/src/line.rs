//! The line-number table.
//!
//! Built by iterating **every** compilation unit (a single-CU assumption is a
//! classic bug; `multi_cu_a.c`/`multi_cu_b.c` exist to catch it) and both the
//! DWARF 4 and DWARF 5 file-index conventions, which differ in how the primary
//! source file is numbered. The result is two indices: address → line and
//! (file, line) → addresses.

use crate::dwarf::with_dwarf;
use crate::elf::ElfImage;
use crate::error::Result;
use chronos_arch::ModuleAddr;
use std::collections::HashMap;

/// One row of the line-number program: an address mapped to a source position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineRow {
    /// Module-relative address of the row.
    pub addr: u64,
    /// Resolved source file path (as recorded in DWARF).
    pub file: String,
    /// 1-based line number (0 if the producer emitted line 0).
    pub line: u64,
    /// 1-based column, or 0 for "left edge".
    pub column: u64,
    /// Whether this row is a recommended breakpoint location (`is_stmt`).
    pub is_stmt: bool,
    /// Whether this row marks the end of a sequence (no active line here).
    pub end_sequence: bool,
}

/// A bidirectional line table over all compilation units.
pub struct LineTable {
    /// All rows, sorted by address (including end-of-sequence markers).
    rows: Vec<LineRow>,
    /// (file basename, line) → addresses of statement rows.
    by_file_line: HashMap<(String, u64), Vec<u64>>,
}

impl LineTable {
    /// Build the line table for `elf`.
    pub fn build(elf: &ElfImage) -> Result<LineTable> {
        let mut rows = with_dwarf(elf, |dwarf, _| collect_rows(dwarf))?;
        rows.sort_by_key(|r| r.addr);

        let mut by_file_line: HashMap<(String, u64), Vec<u64>> = HashMap::new();
        for r in &rows {
            if r.end_sequence {
                continue;
            }
            let base = basename(&r.file);
            by_file_line.entry((base, r.line)).or_default().push(r.addr);
        }
        for v in by_file_line.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        tracing::debug!(target: "chronos::line", rows = rows.len(), keys = by_file_line.len(), "line table built");
        Ok(LineTable { rows, by_file_line })
    }

    /// The number of rows (including end-of-sequence markers).
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// All rows (address-sorted), for testing and iteration.
    pub fn rows(&self) -> &[LineRow] {
        &self.rows
    }

    /// The source position active at `addr`, or `None` if the address is not
    /// covered or falls in a gap between sequences.
    pub fn line_for_address(&self, addr: ModuleAddr) -> Option<&LineRow> {
        let a = addr.raw();
        // The active row is the last row whose address is <= a.
        let idx = self.rows.partition_point(|r| r.addr <= a);
        if idx == 0 {
            return None;
        }
        let row = &self.rows[idx - 1];
        if row.end_sequence {
            None
        } else {
            Some(row)
        }
    }

    /// The addresses at which a `file:line` statement begins. Matching is by file
    /// basename. If the exact line has no row, the smallest line greater than it in
    /// the same file is used (gdb's "next line with code" behaviour).
    pub fn addresses_for_line(&self, file: &str, line: u64) -> Vec<u64> {
        let base = basename(file);
        if let Some(addrs) = self.by_file_line.get(&(base.clone(), line)) {
            return addrs.clone();
        }
        // Fall back to the next line that has code in this file.
        let mut candidate: Option<(u64, &Vec<u64>)> = None;
        for ((f, l), addrs) in &self.by_file_line {
            if *f == base && *l > line {
                match candidate {
                    Some((best, _)) if best <= *l => {}
                    _ => candidate = Some((*l, addrs)),
                }
            }
        }
        candidate.map(|(_, a)| a.clone()).unwrap_or_default()
    }

    /// The distinct source file basenames present in the table.
    pub fn files(&self) -> Vec<String> {
        let mut set: Vec<String> = self
            .by_file_line
            .keys()
            .map(|(f, _)| f.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        set.sort();
        set
    }
}

/// Iterate every CU's line program and collect rows, resolving file names under
/// both DWARF 4 and DWARF 5 conventions (gimli's `file(index)` handles the
/// difference; we prepend the directory when present).
fn collect_rows(dwarf: &gimli::Dwarf<crate::dwarf::Reader<'_>>) -> Result<Vec<LineRow>> {
    let mut out = Vec::new();
    let mut units = dwarf.units();
    while let Some(header) = units.next()? {
        let unit = dwarf.unit(header)?;
        let Some(program) = unit.line_program.clone() else {
            continue;
        };
        let comp_dir = unit
            .comp_dir
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        let header_ref = program.header().clone();
        let mut rows = program.rows();
        while let Some((_, row)) = rows.next_row()? {
            let addr = row.address();
            if row.end_sequence() {
                out.push(LineRow {
                    addr,
                    file: String::new(),
                    line: 0,
                    column: 0,
                    is_stmt: false,
                    end_sequence: true,
                });
                continue;
            }
            let file = resolve_file(dwarf, &unit, &header_ref, row, &comp_dir);
            let line = row.line().map(|l| l.get()).unwrap_or(0);
            let column = match row.column() {
                gimli::ColumnType::LeftEdge => 0,
                gimli::ColumnType::Column(c) => c.get(),
            };
            out.push(LineRow {
                addr,
                file,
                line,
                column,
                is_stmt: row.is_stmt(),
                end_sequence: false,
            });
        }
    }
    Ok(out)
}

/// Resolve a row's file to a path string, joining the directory if present.
fn resolve_file(
    dwarf: &gimli::Dwarf<crate::dwarf::Reader<'_>>,
    unit: &gimli::Unit<crate::dwarf::Reader<'_>>,
    header: &gimli::LineProgramHeader<crate::dwarf::Reader<'_>>,
    row: &gimli::LineRow,
    comp_dir: &str,
) -> String {
    let Some(file) = header.file(row.file_index()) else {
        return String::new();
    };
    let name = dwarf
        .attr_string(unit, file.path_name())
        .ok()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // If the file name is already absolute, use it as-is.
    if name.starts_with('/') {
        return name;
    }
    // Otherwise prepend the file's directory (and the comp dir if that is relative).
    let dir = file
        .directory(header)
        .and_then(|d| dwarf.attr_string(unit, d).ok())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if dir.starts_with('/') {
        format!("{dir}/{name}")
    } else if !dir.is_empty() {
        format!("{comp_dir}/{dir}/{name}")
    } else if !comp_dir.is_empty() {
        format!("{comp_dir}/{name}")
    } else {
        name
    }
}

/// The final path component (file basename).
pub fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

//! Minimal `/proc/<pid>` parsers used for load-base resolution and cross-checks.
//! These read files only; they never touch ptrace.

use crate::error::{DwarfError, Result};
use chronos_arch::Pid;

/// One line of `/proc/<pid>/maps`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapEntry {
    /// Start virtual address (inclusive).
    pub start: u64,
    /// End virtual address (exclusive).
    pub end: u64,
    /// Whether the mapping is readable.
    pub r: bool,
    /// Whether the mapping is writable.
    pub w: bool,
    /// Whether the mapping is executable.
    pub x: bool,
    /// File offset of the mapping.
    pub offset: u64,
    /// Backing path or pseudo-name (e.g. `[vdso]`, `[stack]`), if any.
    pub path: Option<String>,
}

/// Parse `/proc/<pid>/maps` into entries.
pub fn read_maps(pid: Pid) -> Result<Vec<MapEntry>> {
    let path = format!("/proc/{}/maps", pid.as_raw());
    let text = std::fs::read_to_string(&path).map_err(|e| DwarfError::LoadBase {
        pid,
        reason: format!("reading {path}: {e}"),
    })?;
    Ok(parse_maps(&text))
}

/// Pure parser for the maps text, split out for unit testing.
pub fn parse_maps(text: &str) -> Vec<MapEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(range) = it.next() else { continue };
        let Some(perms) = it.next() else { continue };
        let Some(offset) = it.next() else { continue };
        let Some((lo, hi)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (u64::from_str_radix(lo, 16), u64::from_str_radix(hi, 16))
        else {
            continue;
        };
        let offset = u64::from_str_radix(offset, 16).unwrap_or(0);
        let p = perms.as_bytes();
        // The path is the remainder after dev and inode fields; join the tail.
        let path = {
            let _dev = it.next();
            let _inode = it.next();
            let rest: Vec<&str> = it.collect();
            if rest.is_empty() {
                None
            } else {
                Some(rest.join(" "))
            }
        };
        out.push(MapEntry {
            start,
            end,
            r: p.first() == Some(&b'r'),
            w: p.get(1) == Some(&b'w'),
            x: p.get(2) == Some(&b'x'),
            offset,
            path,
        });
    }
    out
}

/// Read `AT_ENTRY` (auxv key 9) from `/proc/<pid>/auxv`. The auxv is a sequence of
/// (u64 key, u64 value) pairs on AArch64.
pub fn read_at_entry(pid: Pid) -> Result<u64> {
    const AT_ENTRY: u64 = 9;
    let path = format!("/proc/{}/auxv", pid.as_raw());
    let bytes = std::fs::read(&path).map_err(|e| DwarfError::LoadBase {
        pid,
        reason: format!("reading {path}: {e}"),
    })?;
    let mut i = 0;
    while i + 16 <= bytes.len() {
        let key = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap_or([0; 8]));
        let val = u64::from_ne_bytes(bytes[i + 8..i + 16].try_into().unwrap_or([0; 8]));
        if key == AT_ENTRY {
            return Ok(val);
        }
        // AT_NULL (0) terminates.
        if key == 0 {
            break;
        }
        i += 16;
    }
    Err(DwarfError::LoadBase {
        pid,
        reason: "AT_ENTRY not present in auxv".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_maps_snippet() {
        let text = "\
aaaaaaaa0000-aaaaaaaa1000 r-xp 00000000 00:1d 12345 /home/u/a.out
fffff7fd8000-fffff7fd9000 r-xp 00000000 00:00 0 [vdso]
fffffffff000-1000000000000 rw-p 00000000 00:00 0 [stack]
";
        let maps = parse_maps(text);
        assert_eq!(maps.len(), 3);
        assert_eq!(maps[0].start, 0xaaaaaaaa0000);
        assert!(maps[0].x && maps[0].r && !maps[0].w);
        assert_eq!(maps[0].path.as_deref(), Some("/home/u/a.out"));
        assert_eq!(maps[1].path.as_deref(), Some("[vdso]"));
        assert!(maps[2].w && !maps[2].x);
    }
}

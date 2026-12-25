//! The benchmark fixtures and the marked lines inside them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chronos_tests::engine::Location;
use chronos_tests::obs::scan_markers;

/// A benchmark fixture as it is known before looking at the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixtureSpec {
    /// Name of the example (source `examples/<name>.c`, binary
    /// `examples/build/<name>`).
    pub name: &'static str,
    /// Name of the `#define` holding the loop count.
    pub iters_define: &'static str,
    /// Loop count: how often the `dense` line is reached.
    pub dense_hits: u64,
    /// How often the `sparse` line is reached.
    pub sparse_hits: u64,
}

/// `examples/bench_short.c`: a few hundred steps.
pub const BENCH_SHORT: FixtureSpec = FixtureSpec {
    name: "bench_short",
    iters_define: "BENCH_SHORT_ITERS",
    dense_hits: 16,
    sparse_hits: 1,
};

/// `examples/bench_long.c`: a few hundred thousand steps.
pub const BENCH_LONG: FixtureSpec = FixtureSpec {
    name: "bench_long",
    iters_define: "BENCH_LONG_ITERS",
    dense_hits: 16_384,
    sparse_hits: 8,
};

/// Look a fixture up by name (`short`, `long`, or the full example name).
pub fn spec_by_name(name: &str) -> Option<FixtureSpec> {
    match name {
        "short" | "bench_short" => Some(BENCH_SHORT),
        "long" | "bench_long" => Some(BENCH_LONG),
        _ => None,
    }
}

/// A fixture with its marked lines located in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixture {
    /// The static description.
    pub spec: FixtureSpec,
    /// Source path.
    pub source: PathBuf,
    /// Binary path (may not exist yet).
    pub binary: PathBuf,
    /// Source file base name, as breakpoints name it.
    pub file: String,
    /// Line reached once before the loop.
    pub start_line: u64,
    /// Line reached on every iteration.
    pub dense_line: u64,
    /// Line reached rarely.
    pub sparse_line: u64,
    /// Line where recordings stop.
    pub end_line: u64,
}

impl Fixture {
    /// Locate the markers of `spec` under the workspace `root`.
    pub fn resolve(root: &Path, spec: FixtureSpec) -> Result<Self, String> {
        let source = root.join("examples").join(format!("{}.c", spec.name));
        let text = std::fs::read_to_string(&source)
            .map_err(|e| format!("cannot read {}: {e}", source.display()))?;
        Self::from_source(
            spec,
            &text,
            source,
            root.join("examples/build").join(spec.name),
        )
    }

    /// Locate the markers in already loaded source text.
    pub fn from_source(
        spec: FixtureSpec,
        text: &str,
        source: PathBuf,
        binary: PathBuf,
    ) -> Result<Self, String> {
        let mut lines: BTreeMap<String, u64> = BTreeMap::new();
        for (name, line) in scan_markers(text, "BENCH") {
            if lines.insert(name.clone(), line).is_some() {
                return Err(format!("{}: marker `{name}` appears twice", spec.name));
            }
        }
        let line_of = |name: &str| {
            lines
                .get(name)
                .copied()
                .ok_or_else(|| format!("{}: no `/* BENCH: {name} */` marker", spec.name))
        };
        let declared = parse_define(text, spec.iters_define)
            .ok_or_else(|| format!("{}: no `#define {}`", spec.name, spec.iters_define))?;
        if declared != spec.dense_hits {
            return Err(format!(
                "{}: {} is {declared} in the source but the harness expects {}",
                spec.name, spec.iters_define, spec.dense_hits
            ));
        }
        Ok(Self {
            spec,
            file: format!("{}.c", spec.name),
            start_line: line_of("start")?,
            dense_line: line_of("dense")?,
            sparse_line: line_of("sparse")?,
            end_line: line_of("end")?,
            source,
            binary,
        })
    }

    /// Breakpoint location of the dense line.
    pub fn dense(&self) -> Location {
        Location::line(&self.file, self.dense_line)
    }

    /// Breakpoint location of the sparse line.
    pub fn sparse(&self) -> Location {
        Location::line(&self.file, self.sparse_line)
    }

    /// Location where recordings stop.
    pub fn end(&self) -> Location {
        Location::line(&self.file, self.end_line)
    }
}

/// The value of an unsigned `#define NAME 123u` in C source text.
pub fn parse_define(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next()? != "#define" || words.next()? != name {
            return None;
        }
        let value = words.next()?;
        value.trim_end_matches(['u', 'U', 'l', 'L']).parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        chronos_tests::workspace_root().unwrap()
    }

    #[test]
    fn both_fixtures_resolve_with_distinct_ordered_lines() {
        for spec in [BENCH_SHORT, BENCH_LONG] {
            let f = Fixture::resolve(&root(), spec).unwrap();
            assert!(f.start_line < f.dense_line, "{}", spec.name);
            assert!(f.dense_line < f.sparse_line, "{}", spec.name);
            assert!(f.sparse_line < f.end_line, "{}", spec.name);
            assert_eq!(f.file, format!("{}.c", spec.name));
            assert!(f.binary.ends_with(format!("examples/build/{}", spec.name)));
            assert_eq!(f.end(), Location::line(&f.file, f.end_line));
        }
    }

    #[test]
    fn sparse_hit_count_of_the_long_fixture_follows_from_its_defines() {
        let text = std::fs::read_to_string(root().join("examples/bench_long.c")).unwrap();
        let iters = parse_define(&text, "BENCH_LONG_ITERS").unwrap();
        let every = parse_define(&text, "BENCH_SPARSE_EVERY").unwrap();
        assert_eq!(iters, BENCH_LONG.dense_hits);
        assert_eq!(iters / every, BENCH_LONG.sparse_hits);
        assert!(every.is_power_of_two(), "the source masks with EVERY - 1");
    }

    #[test]
    fn a_changed_loop_count_is_noticed() {
        let text = "#define BENCH_SHORT_ITERS 17u\n x = 1; /* BENCH: start */\n";
        let err = Fixture::from_source(BENCH_SHORT, text, "a.c".into(), "a".into()).unwrap_err();
        assert!(err.contains("17"), "{err}");
    }

    #[test]
    fn missing_or_repeated_markers_are_errors() {
        let base = "#define BENCH_SHORT_ITERS 16u\n a; /* BENCH: start */\n b; /* BENCH: dense */\n c; /* BENCH: sparse */\n";
        let err = Fixture::from_source(BENCH_SHORT, base, "a.c".into(), "a".into()).unwrap_err();
        assert!(err.contains("end"), "{err}");
        let twice = format!("{base} d; /* BENCH: end */\n e; /* BENCH: end */\n");
        let err = Fixture::from_source(BENCH_SHORT, &twice, "a.c".into(), "a".into()).unwrap_err();
        assert!(err.contains("twice"), "{err}");
    }

    #[test]
    fn defines_parse_with_and_without_suffix() {
        assert_eq!(parse_define("#define N 12u\n", "N"), Some(12));
        assert_eq!(parse_define("#define N 12\n", "N"), Some(12));
        assert_eq!(parse_define("#define NN 12\n", "N"), None);
        assert_eq!(parse_define("#define N (1 + 2)\n", "N"), None);
    }

    #[test]
    fn fixtures_are_found_by_short_and_full_name() {
        assert_eq!(spec_by_name("short"), Some(BENCH_SHORT));
        assert_eq!(spec_by_name("bench_long"), Some(BENCH_LONG));
        assert_eq!(spec_by_name("nope"), None);
    }
}

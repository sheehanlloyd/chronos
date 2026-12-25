//! Which source files a debug session may show, and how they are read.
//!
//! The web UI never names a file by path. A backend builds a [`SourceSet`]
//! once from the file names in the target's debug info plus a list of
//! permitted root directories; every file that survives gets an opaque id,
//! and `GET /api/source?id=` can only ever resolve one of those ids.
//!
//! # Rules
//!
//! - A file is admitted only if it is named by the debug info, exists, is a
//!   regular file, and its canonical path (symlinks and `..` resolved) lies
//!   inside one of the canonical roots.
//! - Relative debug-info names are tried against each root, never against
//!   the process working directory unless that directory is itself a root.
//! - Reading re-checks that the path still canonicalizes to the same place,
//!   and refuses anything larger than [`MAX_SOURCE_BYTES`].
//! - Nothing here logs file contents.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::types::{SourceEntry, SourceError, SourceFile};

/// Largest source file the server will send (2 MiB).
pub const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

/// One admitted source file.
#[derive(Debug, Clone)]
struct Entry {
    id: String,
    display: String,
    /// Canonical absolute path, inside a canonical root.
    path: PathBuf,
}

/// The source files of one debug session, addressed by opaque id.
#[derive(Debug, Clone)]
pub struct SourceSet {
    entries: Vec<Entry>,
    /// Debug-info file name (exactly as given to `build`) -> index.
    by_debug_path: HashMap<String, usize>,
    max_bytes: u64,
}

impl Default for SourceSet {
    fn default() -> Self {
        Self::empty()
    }
}

impl SourceSet {
    /// A set with no files: every id is unknown.
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            by_debug_path: HashMap::new(),
            max_bytes: MAX_SOURCE_BYTES,
        }
    }

    /// Admit the files of `debug_files` that resolve inside one of `roots`.
    ///
    /// `debug_files` are file names as the debug info records them (absolute,
    /// or relative to some root). `roots` are the only directories files may
    /// be read from; roots that do not exist are ignored. Ids are assigned in
    /// canonical-path order, so the same inputs always give the same ids.
    pub fn build<I, S>(debug_files: I, roots: &[PathBuf]) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let roots = canonical_roots(roots);
        // canonical path -> (root it was admitted under, debug names).
        let mut admitted: Vec<(PathBuf, PathBuf, Vec<String>)> = Vec::new();
        for name in debug_files {
            let name = name.as_ref();
            if name.is_empty() {
                continue;
            }
            let Some((path, root)) = resolve(name, &roots) else {
                continue;
            };
            match admitted.iter_mut().find(|(p, _, _)| *p == path) {
                Some((_, _, names)) => names.push(name.to_owned()),
                None => admitted.push((path, root, vec![name.to_owned()])),
            }
        }
        admitted.sort_by(|a, b| a.0.cmp(&b.0));

        let mut set = Self::empty();
        let mut seen_display: HashMap<String, usize> = HashMap::new();
        for (index, (path, root, names)) in admitted.into_iter().enumerate() {
            let relative = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let count = seen_display.entry(relative.clone()).or_insert(0);
            *count += 1;
            let display = if *count == 1 {
                relative
            } else {
                format!("{relative} ({count})")
            };
            for name in names {
                set.by_debug_path.insert(name, index);
            }
            set.entries.push(Entry {
                id: format!("src-{index}"),
                display,
                path,
            });
        }
        set
    }

    /// The default policy for a live session: files may come from the
    /// directory tree of the target binary, from the working directory the
    /// debugger was started in, and from any `extra_roots` the user named
    /// (`--source-root`). A default root that resolves to `/` is dropped so
    /// that starting the debugger from the filesystem root does not open up
    /// the whole disk; an explicit extra root is taken as given.
    pub fn for_target<I, S>(
        binary: &Path,
        cwd: &Path,
        extra_roots: &[PathBuf],
        debug_files: I,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut roots: Vec<PathBuf> = Vec::new();
        let binary_dir = fs::canonicalize(binary)
            .ok()
            .and_then(|b| b.parent().map(Path::to_path_buf));
        for default_root in [binary_dir, fs::canonicalize(cwd).ok()]
            .into_iter()
            .flatten()
        {
            if default_root.parent().is_some() {
                roots.push(default_root);
            }
        }
        roots.extend(extra_roots.iter().cloned());
        Self::build(debug_files, &roots)
    }

    /// Lower the size cap (tests only need small files to hit it).
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Number of admitted files.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no file was admitted.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The admitted files, for `GET /api/sources`.
    pub fn list(&self) -> Vec<SourceEntry> {
        self.entries
            .iter()
            .map(|e| SourceEntry {
                id: e.id.clone(),
                file: e.display.clone(),
            })
            .collect()
    }

    /// The id of a debug-info file name, if that file was admitted. The name
    /// must be spelled exactly as it was given to [`SourceSet::build`].
    pub fn id_for(&self, debug_file: &str) -> Option<&str> {
        self.by_debug_path
            .get(debug_file)
            .map(|&i| self.entries[i].id.as_str())
    }

    /// The id of the one admitted file whose file name (last path
    /// component) is `name`; `None` when no file or more than one matches.
    /// For engine APIs that only report a base name.
    pub fn id_for_basename(&self, name: &str) -> Option<&str> {
        let mut matches = self
            .entries
            .iter()
            .filter(|e| e.path.file_name().is_some_and(|f| f == name));
        let first = matches.next()?;
        matches.next().is_none().then_some(first.id.as_str())
    }

    /// A debug-info file name of the admitted file whose display name (as
    /// listed by [`SourceSet::list`]) is `display`. This is how a file name
    /// the UI shows is turned back into one the debug info knows, without
    /// the client ever supplying a path. When the debug info spells the file
    /// in several ways, the shortest spelling is returned (then the
    /// alphabetically first), so the answer does not depend on map order.
    pub fn debug_name_for_display(&self, display: &str) -> Option<&str> {
        let index = self.entries.iter().position(|e| e.display == display)?;
        self.by_debug_path
            .iter()
            .filter(|(_, &i)| i == index)
            .map(|(name, _)| name.as_str())
            .min_by_key(|name| (name.len(), *name))
    }

    /// The display name for an id.
    pub fn display_for(&self, id: &str) -> Option<&str> {
        self.entry(id).map(|e| e.display.as_str())
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Read the file behind `id`. Anything that is not an admitted id fails
    /// with [`SourceError::NotFound`]; so does a file that has since moved,
    /// vanished, or been replaced by a link pointing somewhere else.
    pub fn read(&self, id: &str) -> Result<SourceFile, SourceError> {
        let entry = self.entry(id).ok_or(SourceError::NotFound)?;
        // The path was canonical when admitted. If it no longer resolves to
        // itself, something on disk changed under us: fail closed.
        let now = fs::canonicalize(&entry.path).map_err(|_| SourceError::NotFound)?;
        if now != entry.path {
            return Err(SourceError::NotFound);
        }
        let file = fs::File::open(&entry.path).map_err(|_| SourceError::NotFound)?;
        let meta = file.metadata().map_err(|_| SourceError::NotFound)?;
        if !meta.is_file() {
            return Err(SourceError::NotFound);
        }
        if meta.len() > self.max_bytes {
            return Err(SourceError::TooLarge);
        }
        // Bound the read itself too, in case the file grows after the check.
        let mut bytes = Vec::new();
        file.take(self.max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| SourceError::NotFound)?;
        if bytes.len() as u64 > self.max_bytes {
            return Err(SourceError::TooLarge);
        }
        let text = String::from_utf8_lossy(&bytes);
        Ok(SourceFile {
            id: entry.id.clone(),
            file: entry.display.clone(),
            lines: text.lines().map(str::to_owned).collect(),
        })
    }
}

/// Canonicalize the roots, dropping ones that are missing or not directories
/// and removing duplicates.
fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(canon) = fs::canonicalize(root) else {
            continue;
        };
        if canon.is_dir() && !out.contains(&canon) {
            out.push(canon);
        }
    }
    out
}

/// Resolve one debug-info file name to `(canonical path, root)` if it is a
/// regular file inside a root.
fn resolve(name: &str, roots: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    let raw = Path::new(name);
    let candidates: Vec<PathBuf> = if raw.is_absolute() {
        vec![raw.to_path_buf()]
    } else {
        roots.iter().map(|r| r.join(raw)).collect()
    };
    for candidate in candidates {
        let Ok(canon) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon.is_file() {
            continue;
        }
        // `Path::starts_with` compares whole components, so `/src-evil` is
        // not inside `/src`.
        if let Some(root) = roots.iter().find(|r| canon.starts_with(r)) {
            return Some((canon, root.clone()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A project tree plus an unrelated "secret" outside it.
    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(tmp.path()).expect("canonical tempdir");
        let root = base.join("project");
        let outside = base.join("elsewhere");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            root.join("src/main.c"),
            "int main(void) {\n  return 0;\n}\n",
        )
        .unwrap();
        fs::write(root.join("util.c"), "void util(void) {}\n").unwrap();
        fs::write(outside.join("secret.txt"), "do not serve me\n").unwrap();
        Fixture {
            _tmp: tmp,
            root,
            outside,
        }
    }

    fn abs(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn two_files_with_the_same_name_keep_separate_ids_and_map_back() {
        let fx = fixture();
        fs::create_dir_all(fx.root.join("left")).unwrap();
        fs::create_dir_all(fx.root.join("right")).unwrap();
        fs::write(fx.root.join("left/part.c"), "int left;\n").unwrap();
        fs::write(fx.root.join("right/part.c"), "int right;\n").unwrap();
        let left = abs(&fx.root.join("left/part.c"));
        let right = abs(&fx.root.join("right/part.c"));
        let set = SourceSet::build(
            [left.as_str(), right.as_str()],
            std::slice::from_ref(&fx.root),
        );
        let left_id = set.id_for(&left).expect("left id");
        let right_id = set.id_for(&right).expect("right id");
        assert_ne!(left_id, right_id);
        assert_eq!(set.read(left_id).unwrap().lines, ["int left;"]);
        assert_eq!(set.read(right_id).unwrap().lines, ["int right;"]);
        // The base name alone does not pick one.
        assert_eq!(set.id_for_basename("part.c"), None);
        // A display name leads back to the debug-info name it came from.
        assert_eq!(set.display_for(left_id), Some("left/part.c"));
        assert_eq!(
            set.debug_name_for_display("left/part.c"),
            Some(left.as_str())
        );
        assert_eq!(
            set.debug_name_for_display("right/part.c"),
            Some(right.as_str())
        );
        assert_eq!(set.debug_name_for_display("part.c"), None);
        assert_eq!(set.debug_name_for_display(&left), None);
    }

    #[test]
    fn a_file_inside_a_root_is_listed_and_readable() {
        let fx = fixture();
        let main = abs(&fx.root.join("src/main.c"));
        let set = SourceSet::build([main.as_str()], std::slice::from_ref(&fx.root));
        let list = set.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].file, "src/main.c");
        let id = set.id_for(&main).expect("id for debug path");
        assert_eq!(id, list[0].id);
        let file = set.read(id).expect("readable");
        assert_eq!(file.id, id);
        assert_eq!(file.file, "src/main.c");
        assert_eq!(file.lines, ["int main(void) {", "  return 0;", "}"]);
    }

    #[test]
    fn relative_names_resolve_against_roots_only() {
        let fx = fixture();
        let set = SourceSet::build(["src/main.c", "util.c"], std::slice::from_ref(&fx.root));
        assert_eq!(set.len(), 2);
        assert!(set.id_for("src/main.c").is_some());
        assert!(set.id_for("util.c").is_some());
        // With no roots a relative name resolves to nothing, whatever the
        // process working directory happens to contain.
        let none = SourceSet::build(["Cargo.toml", "src/lib.rs"], &[]);
        assert!(none.is_empty());
    }

    #[test]
    fn a_file_outside_every_root_is_never_admitted() {
        let fx = fixture();
        let secret = abs(&fx.outside.join("secret.txt"));
        let set = SourceSet::build([secret.as_str()], std::slice::from_ref(&fx.root));
        assert!(set.is_empty());
        assert!(set.id_for(&secret).is_none());
        // Naming it explicitly (path as id) does not help either.
        assert_eq!(set.read(&secret), Err(SourceError::NotFound));
    }

    #[test]
    fn dot_dot_traversal_is_rejected() {
        let fx = fixture();
        let sneaky_abs = format!("{}/src/../../elsewhere/secret.txt", abs(&fx.root));
        let set = SourceSet::build(
            [sneaky_abs.as_str(), "../elsewhere/secret.txt"],
            std::slice::from_ref(&fx.root),
        );
        assert!(set.is_empty());
        // `..` that stays inside the root is fine and resolves to one entry.
        let inside = format!("{}/src/../util.c", abs(&fx.root));
        let set = SourceSet::build([inside.as_str(), "util.c"], std::slice::from_ref(&fx.root));
        assert_eq!(set.len(), 1);
        assert_eq!(set.list()[0].file, "util.c");
        assert_eq!(set.id_for(&inside), set.id_for("util.c"));
    }

    #[test]
    fn a_sibling_directory_sharing_the_root_prefix_is_outside() {
        let fx = fixture();
        let evil = fx.root.parent().unwrap().join("project-evil");
        fs::create_dir_all(&evil).unwrap();
        fs::write(evil.join("x.c"), "x\n").unwrap();
        let set = SourceSet::build([abs(&evil.join("x.c"))], std::slice::from_ref(&fx.root));
        assert!(set.is_empty());
    }

    #[test]
    fn a_symlink_escaping_the_root_is_rejected() {
        let fx = fixture();
        let link = fx.root.join("src/link.c");
        symlink(fx.outside.join("secret.txt"), &link).unwrap();
        let dir_link = fx.root.join("linked_dir");
        symlink(&fx.outside, &dir_link).unwrap();
        let set = SourceSet::build(
            [abs(&link), abs(&dir_link.join("secret.txt"))],
            std::slice::from_ref(&fx.root),
        );
        assert!(set.is_empty());
        // A link that stays inside the root is served under its real name.
        let ok_link = fx.root.join("alias.c");
        symlink(fx.root.join("util.c"), &ok_link).unwrap();
        let set = SourceSet::build([abs(&ok_link)], std::slice::from_ref(&fx.root));
        assert_eq!(set.list()[0].file, "util.c");
    }

    #[test]
    fn a_file_swapped_for_an_escaping_symlink_after_admission_is_refused() {
        let fx = fixture();
        let util = fx.root.join("util.c");
        let set = SourceSet::build([abs(&util)], std::slice::from_ref(&fx.root));
        let id = set.id_for(&abs(&util)).unwrap().to_owned();
        assert!(set.read(&id).is_ok());
        fs::remove_file(&util).unwrap();
        symlink(fx.outside.join("secret.txt"), &util).unwrap();
        assert_eq!(set.read(&id), Err(SourceError::NotFound));
        // And a file that simply disappears is not found either.
        fs::remove_file(&util).unwrap();
        assert_eq!(set.read(&id), Err(SourceError::NotFound));
    }

    #[test]
    fn unknown_and_path_shaped_ids_fail_closed() {
        let fx = fixture();
        let set = SourceSet::build(["util.c"], std::slice::from_ref(&fx.root));
        for id in [
            "",
            "src-1",
            "src-99",
            "SRC-0",
            "util.c",
            "../util.c",
            "/etc/passwd",
            "src-0/../../etc/passwd",
            "src-0\0",
        ] {
            assert_eq!(set.read(id), Err(SourceError::NotFound), "{id:?}");
        }
        assert!(set.read("src-0").is_ok());
        assert_eq!(SourceSet::empty().read("src-0"), Err(SourceError::NotFound));
    }

    #[test]
    fn directories_and_missing_files_are_not_sources() {
        let fx = fixture();
        let set = SourceSet::build(
            [abs(&fx.root.join("src")), abs(&fx.root.join("nope.c"))],
            std::slice::from_ref(&fx.root),
        );
        assert!(set.is_empty());
    }

    #[test]
    fn oversized_files_are_refused() {
        let fx = fixture();
        let big = fx.root.join("big.c");
        fs::write(&big, vec![b'a'; 64]).unwrap();
        let set = SourceSet::build(
            [abs(&big), abs(&fx.root.join("util.c"))],
            std::slice::from_ref(&fx.root),
        )
        .with_max_bytes(32);
        let big_id = set.id_for(&abs(&big)).unwrap();
        assert_eq!(set.read(big_id), Err(SourceError::TooLarge));
        let small_id = set.id_for(&abs(&fx.root.join("util.c"))).unwrap();
        assert!(set.read(small_id).is_ok());
        assert_eq!(MAX_SOURCE_BYTES, 2 * 1024 * 1024);
    }

    #[test]
    fn ids_are_deterministic_and_duplicates_collapse() {
        let fx = fixture();
        let main = abs(&fx.root.join("src/main.c"));
        let util = abs(&fx.root.join("util.c"));
        let a = SourceSet::build([&main, &util, &main], std::slice::from_ref(&fx.root));
        let b = SourceSet::build([&util, &main], std::slice::from_ref(&fx.root));
        assert_eq!(a.list(), b.list());
        assert_eq!(a.len(), 2);
        assert_eq!(a.display_for(a.id_for(&main).unwrap()), Some("src/main.c"));
    }

    #[test]
    fn basename_lookup_needs_a_unique_match() {
        let fx = fixture();
        fs::write(fx.root.join("main.c"), "int other;\n").unwrap();
        let util = abs(&fx.root.join("util.c"));
        let files = [
            abs(&fx.root.join("src/main.c")),
            abs(&fx.root.join("main.c")),
            util.clone(),
        ];
        let set = SourceSet::build(&files, std::slice::from_ref(&fx.root));
        assert_eq!(set.id_for_basename("util.c"), set.id_for(&util));
        assert_eq!(set.id_for_basename("main.c"), None, "ambiguous");
        assert_eq!(set.id_for_basename("secret.txt"), None);
        assert_eq!(set.id_for_basename("../util.c"), None);
    }

    #[test]
    fn default_roots_are_the_binary_tree_and_the_working_directory() {
        let fx = fixture();
        let bin_dir = fx.root.join("build");
        fs::create_dir_all(&bin_dir).unwrap();
        let binary = bin_dir.join("prog");
        fs::write(&binary, b"\x7fELF").unwrap();
        fs::write(bin_dir.join("gen.c"), "int gen;\n").unwrap();
        let files = [
            abs(&bin_dir.join("gen.c")),         // under the binary's dir
            abs(&fx.root.join("src/main.c")),    // under the cwd
            abs(&fx.outside.join("secret.txt")), // under neither
        ];
        let set = SourceSet::for_target(&binary, &fx.root, &[], &files);
        assert!(set.id_for(&files[0]).is_some());
        assert!(set.id_for(&files[1]).is_some());
        assert!(set.id_for(&files[2]).is_none());
        // An explicit extra root admits the third file.
        let set =
            SourceSet::for_target(&binary, &fx.root, std::slice::from_ref(&fx.outside), &files);
        assert!(set.id_for(&files[2]).is_some());
        // The filesystem root is never a default root.
        let set = SourceSet::for_target(&binary, Path::new("/"), &[], &files);
        assert!(set.id_for(&files[0]).is_some());
        assert!(set.id_for(&files[1]).is_none());
    }
}

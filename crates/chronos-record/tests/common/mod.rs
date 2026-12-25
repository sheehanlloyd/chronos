//! Helpers shared by the engine tests in this directory.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// Path of a built example binary (`examples/build/<name>`).
pub fn example(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("examples/build");
    p.push(name);
    p.to_str().unwrap().to_string()
}

/// One process found under this test process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descendant {
    pub pid: i32,
    pub ppid: i32,
    /// The state letter from `/proc/<pid>/stat` (`Z` = zombie, `t` = traced stop).
    pub state: char,
    pub comm: String,
}

/// Every process that descends from this test process (children, grandchildren,
/// and so on), read from `/proc`, zombies included.
pub fn descendants() -> Vec<Descendant> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("read /proc").flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        // A process can vanish between listing and reading; that is fine.
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // Format: `pid (comm) state ppid ...`; comm may contain spaces and parens,
        // so split at the last `)`.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = stat[open + 1..close].to_string();
        let mut rest = stat[close + 1..].split_whitespace();
        let state = rest.next().and_then(|s| s.chars().next()).unwrap_or('?');
        let ppid = rest.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
        all.push(Descendant {
            pid,
            ppid,
            state,
            comm,
        });
    }
    let me = std::process::id() as i32;
    let mut family = vec![me];
    let mut out = Vec::new();
    let mut grew = true;
    while grew {
        grew = false;
        for d in &all {
            if family.contains(&d.ppid) && !family.contains(&d.pid) {
                family.push(d.pid);
                out.push(d.clone());
                grew = true;
            }
        }
    }
    out
}

/// The zombies among [`descendants`].
pub fn zombies() -> Vec<Descendant> {
    descendants()
        .into_iter()
        .filter(|d| d.state == 'Z')
        .collect()
}

/// Assert that this test process has no descendants at all.
pub fn assert_no_descendants(context: &str) {
    let left = descendants();
    assert!(
        left.is_empty(),
        "{context}: processes left behind: {left:?}"
    );
}

static SERIAL: Mutex<()> = Mutex::new(());

/// Hold this for the whole body of a test that counts descendants, so tests in
/// the same binary do not see each other's processes.
pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

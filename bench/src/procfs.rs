//! Process facts read from `/proc`: memory high-water marks, resident
//! sizes and the process tree.

use std::collections::{BTreeMap, BTreeSet};

/// Extract a `<key>:   <n> kB` value from `/proc/<pid>/status` text.
pub fn parse_status_kb(status: &str, key: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?.strip_prefix(':')?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// Peak resident set size of this process in kB (`VmHWM`).
pub fn self_peak_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_status_kb(&status, "VmHWM")
}

/// Current resident set size of `pid` in kB (`VmRSS`).
pub fn rss_kb(pid: i32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_status_kb(&status, "VmRSS")
}

/// Sum of the resident sizes of `pids`, and how many could be read.
pub fn sum_rss_kb(pids: &[i32]) -> (u64, usize) {
    let sizes: Vec<u64> = pids.iter().filter_map(|p| rss_kb(*p)).collect();
    (sizes.iter().sum(), sizes.len())
}

/// One line of the process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcEntry {
    /// Process id.
    pub pid: i32,
    /// Parent process id.
    pub ppid: i32,
    /// State letter from `/proc/<pid>/stat` (`Z` is a zombie).
    pub state: char,
    /// Command name.
    pub comm: String,
}

/// Parse the contents of `/proc/<pid>/stat`.
///
/// The command name sits in parentheses and may itself contain spaces
/// and parentheses, so the fields after it are located from the last
/// closing parenthesis.
pub fn parse_stat(stat: &str) -> Option<ProcEntry> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let pid = stat[..open].trim().parse().ok()?;
    let comm = stat[open + 1..close].to_string();
    let mut rest = stat[close + 1..].split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some(ProcEntry {
        pid,
        ppid,
        state,
        comm,
    })
}

/// Every process currently listed in `/proc`.
pub fn process_table() -> Vec<ProcEntry> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
        .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok())
        .filter_map(|text| parse_stat(&text))
        .collect()
}

/// All descendants of `root` in `table` (children, their children, ...),
/// not including `root` itself.
pub fn descendants_in(table: &[ProcEntry], root: i32) -> Vec<ProcEntry> {
    let mut children: BTreeMap<i32, Vec<&ProcEntry>> = BTreeMap::new();
    for entry in table {
        children.entry(entry.ppid).or_default().push(entry);
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        for child in children.get(&pid).into_iter().flatten() {
            if seen.insert(child.pid) {
                out.push((*child).clone());
                queue.push(child.pid);
            }
        }
    }
    out.sort_by_key(|e| e.pid);
    out
}

/// What is left of a session's processes after it was closed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CleanupReport {
    /// Descendant processes that did not exist before the run and are
    /// still alive.
    pub leftover_pids: Vec<i32>,
    /// Descendants that are zombies (dead but not reaped).
    pub zombie_pids: Vec<i32>,
    /// True when both lists are empty.
    pub clean: bool,
}

/// Watches for processes left behind: take a snapshot before a session
/// starts and compare after it was closed.
#[derive(Debug, Clone)]
pub struct CleanupCheck {
    root: i32,
    before: BTreeSet<i32>,
}

impl CleanupCheck {
    /// Snapshot the descendants of this process.
    pub fn start() -> Self {
        Self::start_for(std::process::id() as i32, &process_table())
    }

    /// Snapshot the descendants of `root` in a given table.
    pub fn start_for(root: i32, table: &[ProcEntry]) -> Self {
        Self {
            root,
            before: descendants_in(table, root).iter().map(|e| e.pid).collect(),
        }
    }

    /// Compare the current process table with the snapshot.
    pub fn finish(&self) -> CleanupReport {
        self.finish_with(&process_table())
    }

    /// Compare a given table with the snapshot. Processes that already
    /// existed at the snapshot (and everything below them) are ignored.
    pub fn finish_with(&self, table: &[ProcEntry]) -> CleanupReport {
        let mut ignored = self.before.clone();
        for pid in &self.before {
            ignored.extend(descendants_in(table, *pid).iter().map(|e| e.pid));
        }
        let new: Vec<ProcEntry> = descendants_in(table, self.root)
            .into_iter()
            .filter(|e| !ignored.contains(&e.pid))
            .collect();
        let zombie_pids: Vec<i32> = new
            .iter()
            .filter(|e| e.state == 'Z')
            .map(|e| e.pid)
            .collect();
        let leftover_pids: Vec<i32> = new
            .iter()
            .filter(|e| e.state != 'Z')
            .map(|e| e.pid)
            .collect();
        CleanupReport {
            clean: zombie_pids.is_empty() && leftover_pids.is_empty(),
            leftover_pids,
            zombie_pids,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Name:\tchronos\nVmPeak:\t  123456 kB\nVmHWM:\t    9876 kB\nVmRSS:\t    4321 kB\nThreads:\t1\n";

    #[test]
    fn status_values_are_parsed_in_kb() {
        assert_eq!(parse_status_kb(STATUS, "VmHWM"), Some(9876));
        assert_eq!(parse_status_kb(STATUS, "VmRSS"), Some(4321));
        assert_eq!(parse_status_kb(STATUS, "VmSwap"), None);
        // A key that is a prefix of another must not match it.
        assert_eq!(parse_status_kb("VmHWMX:\t5 kB\n", "VmHWM"), None);
    }

    #[test]
    fn own_peak_rss_is_readable() {
        let hwm = self_peak_rss_kb().expect("VmHWM of this process");
        assert!(hwm > 0);
        let rss = rss_kb(std::process::id() as i32).expect("VmRSS of this process");
        assert!(rss > 0 && rss <= hwm + 1024);
        assert_eq!(sum_rss_kb(&[]), (0, 0));
        assert_eq!(sum_rss_kb(&[-1]).1, 0);
    }

    #[test]
    fn stat_lines_with_odd_command_names_parse() {
        let e = parse_stat("1234 (my (odd) name) Z 77 1234 1234 0 -1 4194560").unwrap();
        assert_eq!(
            e,
            ProcEntry {
                pid: 1234,
                ppid: 77,
                state: 'Z',
                comm: "my (odd) name".into()
            }
        );
        assert_eq!(parse_stat("garbage"), None);
        assert_eq!(parse_stat("12 (x)"), None);
    }

    fn entry(pid: i32, ppid: i32, state: char) -> ProcEntry {
        ProcEntry {
            pid,
            ppid,
            state,
            comm: "p".into(),
        }
    }

    #[test]
    fn descendants_follow_the_whole_subtree() {
        let table = [
            entry(1, 0, 'S'),
            entry(10, 1, 'S'),
            entry(11, 10, 'S'),
            entry(12, 11, 'Z'),
            entry(20, 1, 'S'),
            entry(21, 20, 'S'),
        ];
        let pids: Vec<i32> = descendants_in(&table, 10).iter().map(|e| e.pid).collect();
        assert_eq!(pids, [11, 12]);
        assert!(descendants_in(&table, 12).is_empty());
    }

    #[test]
    fn cleanup_check_reports_only_new_processes() {
        // Before: this process (100) already has a helper (101).
        let before = [entry(100, 1, 'S'), entry(101, 100, 'S')];
        let check = CleanupCheck::start_for(100, &before);
        assert!(check.finish_with(&before).clean);

        // After: the helper spawned something (ignored), a checkpoint
        // process is still alive (leftover) and another died unreaped.
        let after = [
            entry(100, 1, 'S'),
            entry(101, 100, 'S'),
            entry(102, 101, 'S'),
            entry(200, 100, 't'),
            entry(201, 200, 'S'),
            entry(300, 100, 'Z'),
        ];
        let report = check.finish_with(&after);
        assert!(!report.clean);
        assert_eq!(report.leftover_pids, [200, 201]);
        assert_eq!(report.zombie_pids, [300]);
    }

    #[test]
    fn live_cleanup_check_sees_a_running_and_a_reaped_child() {
        let _guard = chronos_tests::process_test_guard();
        let check = CleanupCheck::start();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let report = check.finish();
        assert_eq!(report.leftover_pids, [child.id() as i32]);
        assert!(!report.clean);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(check.finish().clean);
    }
}

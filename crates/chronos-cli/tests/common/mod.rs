//! Helpers shared by the `c*_*.rs` tests of the command-line program.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chronos_cli::session::{self, StopAt};
use chronos_cli::ui::RecorderBackend;
use chronos_server::{
    BreakTarget, Command, CommandError, DebugBackend, LocalsResponse, SessionState,
};
use serde_json::Value;

/// The repository root.
pub fn repo() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p
}

/// Path of a built example binary (`examples/build/<name>`).
pub fn example(name: &str) -> String {
    let p = repo().join("examples/build").join(name);
    assert!(
        p.is_file(),
        "{} is missing: build the fixtures with `make -C examples`",
        p.display()
    );
    p.to_str().unwrap().to_string()
}

/// A started live backend for an example, recorded to the default stop (the
/// last line of `main`) or to exit. Source names are relative to `examples/`.
pub fn live(name: &str, to_exit: bool) -> RecorderBackend {
    let program = example(name);
    let stop = if to_exit {
        StopAt::Exit
    } else {
        session::default_stop(&program).expect("default stop")
    };
    let mut backend = RecorderBackend::new(&program, stop, &[repo().join("examples")]);
    assert!(backend.startup(), "the live backend records in start()");
    backend.start();
    backend
}

/// Run a command that must succeed.
pub fn ok(backend: &mut RecorderBackend, cmd: Command) -> SessionState {
    let shown = format!("{cmd:?}");
    backend
        .command(cmd)
        .unwrap_or_else(|e| panic!("{shown} failed: {:?} {}", e.code, e.message))
}

/// Run a command that must fail.
pub fn err(backend: &mut RecorderBackend, cmd: Command) -> CommandError {
    let shown = format!("{cmd:?}");
    match backend.command(cmd) {
        Ok(state) => panic!("{shown} should have failed, got {state:?}"),
        Err(e) => e,
    }
}

/// `break file:line`.
pub fn brk(file: &str, line: u32) -> Command {
    Command::Break(BreakTarget::Line {
        file: file.to_owned(),
        line,
    })
}

/// The value of a local in a locals answer.
pub fn local(locals: &LocalsResponse, name: &str) -> String {
    locals
        .locals
        .iter()
        .chain(&locals.args)
        .find(|v| v.name == name)
        .unwrap_or_else(|| panic!("no variable {name} in {locals:?}"))
        .value
        .clone()
}

// ------------------------------------------------------------------ http

/// One HTTP response.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", self.body))
    }
}

/// A client for one `chronos ui` server, speaking plain HTTP/1.0.
#[derive(Debug, Clone)]
pub struct Api {
    pub port: u16,
    pub token: String,
}

impl Api {
    /// Parse `http://127.0.0.1:<port>/?token=<hex>` out of the launcher's
    /// "listening on" line.
    pub fn from_listening_line(line: &str) -> Option<Api> {
        let rest = line.split("http://127.0.0.1:").nth(1)?;
        let (port, rest) = rest.split_once('/')?;
        let token = rest.split("token=").nth(1)?.trim();
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Api {
            port: port.parse().ok()?,
            token: token.to_owned(),
        })
    }

    fn exchange(&self, request: String) -> Reply {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        stream.write_all(request.as_bytes()).expect("send");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {head:?}"));
        Reply {
            status,
            body: body.to_owned(),
        }
    }

    /// GET with the session token.
    pub fn get(&self, path: &str) -> Reply {
        self.get_with(path, Some(&self.token))
    }

    /// GET with the given token, or none.
    pub fn get_with(&self, path: &str, token: Option<&str>) -> Reply {
        let auth = token
            .map(|t| format!("X-Chronos-Token: {t}\r\n"))
            .unwrap_or_default();
        self.exchange(format!(
            "GET {path} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\n{auth}\r\n",
            self.port
        ))
    }

    /// POST a command.
    pub fn command(&self, cmd: &str, arg: Option<&str>) -> Reply {
        let body = serde_json::json!({ "cmd": cmd, "arg": arg }).to_string();
        self.exchange(format!(
            "POST /api/command HTTP/1.0\r\nHost: 127.0.0.1:{}\r\nX-Chronos-Token: {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.port,
            self.token,
            body.len()
        ))
    }

    /// POST a command that must succeed; returns the state update.
    pub fn ok(&self, cmd: &str, arg: Option<&str>) -> Value {
        let reply = self.command(cmd, arg);
        assert_eq!(reply.status, 200, "{cmd} {arg:?}: {}", reply.body);
        reply.json()
    }

    /// Poll `/api/state` until the session has left `initializing`.
    pub fn wait_started(&self, limit: Duration) -> Value {
        let start = Instant::now();
        loop {
            let reply = self.get("/api/state");
            assert_eq!(reply.status, 200, "{}", reply.body);
            let state = reply.json();
            if state["status"] != "initializing" {
                return state;
            }
            assert!(
                start.elapsed() < limit,
                "still initializing after {limit:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// --------------------------------------------------------------- processes

/// One process from `/proc`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    /// The state letter (`Z` = zombie, `t` = stopped by a tracer).
    pub state: char,
    pub comm: String,
    /// Start time in clock ticks since boot: with the pid, identifies the
    /// process even if the pid is later reused.
    pub start: u64,
}

fn read_proc(pid: i32) -> Option<Proc> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ppid ...`; comm may contain spaces and parentheses.
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let comm = stat[open + 1..close].to_string();
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    Some(Proc {
        pid,
        ppid: rest.get(1)?.parse().ok()?,
        state: rest.first()?.chars().next()?,
        comm,
        // Field 22 of the line; `rest` starts at field 3.
        start: rest.get(19)?.parse().ok()?,
    })
}

/// Every process on the system, by pid.
pub fn all_procs() -> BTreeMap<i32, Proc> {
    let mut all = BTreeMap::new();
    for entry in std::fs::read_dir("/proc").expect("read /proc").flatten() {
        if let Some(p) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
            .and_then(read_proc)
        {
            all.insert(p.pid, p);
        }
    }
    all
}

/// Every process that descends from `root` (children, grandchildren, ...),
/// zombies included. `root` itself is not listed.
pub fn descendants_of(root: i32) -> Vec<Proc> {
    let all = all_procs();
    let mut family = vec![root];
    let mut out = Vec::new();
    let mut grew = true;
    while grew {
        grew = false;
        for p in all.values() {
            if family.contains(&p.ppid) && !family.contains(&p.pid) {
                family.push(p.pid);
                out.push(p.clone());
                grew = true;
            }
        }
    }
    out
}

/// Which of `procs` are still there (same pid and same start time), in any
/// state, zombies included.
pub fn survivors(procs: &[Proc]) -> Vec<Proc> {
    let now = all_procs();
    procs
        .iter()
        .filter(|p| now.get(&p.pid).is_some_and(|q| q.start == p.start))
        .cloned()
        .collect()
}

/// Wait up to `limit` for all of `procs` to be gone; returns what is left.
pub fn wait_gone(procs: &[Proc], limit: Duration) -> Vec<Proc> {
    let start = Instant::now();
    loop {
        let left = survivors(procs);
        if left.is_empty() || start.elapsed() > limit {
            return left;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

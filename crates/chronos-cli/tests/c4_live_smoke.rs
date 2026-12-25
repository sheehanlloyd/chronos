//! C4: one live smoke test through the official launcher.
//!
//! Starts the real `chronos ui examples/build/loop_counter --port 0`, reads
//! the tokenized URL it prints, and talks to it over real HTTP. The values it
//! expects are not copied from a previous run:
//!
//! - the step numbers and the PC come from a second recording made in this
//!   process directly with the engine (same program, address-space
//!   randomisation off, so the two recordings agree);
//! - the file and line come from that recording's line table lookup and from
//!   the source text (`counter += i;` is line 7 of `loop_counter.c`);
//! - the variable values come from the program's logic: when the loop body
//!   is about to run with `i == k`, `counter` is `0 + 1 + ... + (k - 1)`.
//!
//! It then runs the real `chronos replay` REPL with a piped script and checks
//! that it reports the same step, PC, file:line and values as the web API,
//! and finally stops the launcher with a signal and checks that no process it
//! started is left, not even as a zombie.
//!
//! Run it alone (it needs the example fixtures built):
//!
//! ```text
//! make -C examples
//! cargo test -p chronos-cli --test c4_live_smoke
//! ```

#![cfg(all(target_arch = "aarch64", target_os = "linux"))]

mod c_common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use c_common::{descendants_of, example, repo, wait_gone, Api, Proc};
use chronos_cli::session::{self, At, Op, Session, Stop};
use chronos_record::RecordOptions;
use chronos_server::BreakTarget;
use serde_json::Value;

/// The launcher under test, as cargo built it.
const CHRONOS: &str = env!("CARGO_BIN_EXE_chronos");
/// The target, relative to the repository root (the launcher's directory).
const TARGET: &str = "examples/build/loop_counter";
/// How the source file is named when chronos runs in the repository root.
const SOURCE: &str = "examples/loop_counter.c";
/// The line of `counter += i;`.
const BODY_LINE: u32 = 7;

/// Generous: the same test runs under software emulation.
const START_LIMIT: Duration = Duration::from_secs(300);
const EXIT_LIMIT: Duration = Duration::from_secs(60);

static SERIAL: Mutex<()> = Mutex::new(());

/// The tests count processes, so they must not overlap.
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// `0 + 1 + ... + (k - 1)`: the value of `counter` when the loop body is
/// about to run with `i == k`.
fn counter_before_iteration(k: i64) -> i64 {
    (0..k).sum()
}

/// What an independent, in-process recording says about the point where the
/// loop body is about to run with `i == k`.
#[derive(Debug, Clone)]
struct Expected {
    step: u64,
    pc: String,
}

/// Record the target in this process and find the step and PC of the loop
/// body for each requested iteration. The session is dropped (and its
/// processes reaped) before this returns.
fn engine_reference(iterations: &[u64]) -> Vec<Expected> {
    let program = example("loop_counter");
    let stop = session::default_stop(&program).expect("default stop");
    let sources = session::session_sources(&program, &[repo()]);
    let mut session =
        Session::record(&program, &stop, sources, RecordOptions::default()).expect("record");
    let id = session
        .add_breakpoint(&BreakTarget::Line {
            file: "loop_counter.c".into(),
            line: BODY_LINE,
        })
        .expect("breakpoint on the loop body");
    let addrs = session.breakpoint(id).expect("just added").info.addrs;
    assert_eq!(session.run(Op::Seek(0)).unwrap(), Stop::Seek);

    let mut out = Vec::new();
    let mut hit = 0u64; // how many times the body has been reached so far
    for &k in iterations {
        // The (k+1)-th hit is the body about to run with i == k.
        while hit <= k {
            assert_eq!(session.run(Op::Continue).unwrap(), Stop::Breakpoint(id.0));
            hit += 1;
        }
        let place = session.place().expect("place");
        let At::Live {
            pc,
            source: Some(src),
        } = place.at
        else {
            panic!("the loop body is a live point with a source line: {place}");
        };
        // The engine's own line table lookup agrees with the source text.
        assert_eq!(src.line, u64::from(BODY_LINE));
        assert!(src.file.ends_with("loop_counter.c"), "{}", src.file);
        assert!(addrs.contains(&pc), "{pc} is one of the line's addresses");
        // And the engine's view of the variables agrees with the program.
        assert_eq!(session.print("i").unwrap(), k.to_string());
        assert_eq!(
            session.print("counter").unwrap(),
            counter_before_iteration(k as i64).to_string()
        );
        out.push(Expected {
            step: place.step,
            pc: pc.to_string(),
        });
    }
    out
}

/// A running `chronos ui`.
struct Launcher {
    child: Child,
    api: Api,
}

impl Launcher {
    /// Start `chronos ui <target> --port 0` in the repository root and wait
    /// for the line with the URL.
    fn start(target: &str) -> Launcher {
        let mut child = Command::new(CHRONOS)
            .args(["ui", target, "--port", "0"])
            .current_dir(repo())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start chronos ui");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel();
        // The target shares the launcher's stdout, so keep reading until the
        // pipe closes: a full pipe would block the target.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("chronos ui listening on ") {
                    let _ = tx.send(line);
                }
            }
        });
        let line = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("chronos ui prints the address it listens on");
        let api = Api::from_listening_line(&line)
            .unwrap_or_else(|| panic!("no tokenized loopback URL in {line:?}"));
        Launcher { child, api }
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    /// Every process the launcher has started, directly or not.
    fn family(&self) -> Vec<Proc> {
        descendants_of(self.pid())
    }

    /// Send `signal` and wait for the launcher to exit.
    fn stop(mut self, signal: i32) -> ExitStatus {
        // SAFETY: plain kill(2) on a child this test started and still owns.
        let rc = unsafe { libc::kill(self.pid(), signal) };
        assert_eq!(rc, 0, "kill failed");
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status;
            }
            if start.elapsed() > EXIT_LIMIT {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("chronos ui did not exit within {EXIT_LIMIT:?} of signal {signal}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// After the launcher is gone: nothing it started is left, and this test
/// process has no stray children either.
fn assert_nothing_left(family: &[Proc], context: &str) {
    let left = wait_gone(family, Duration::from_secs(20));
    assert!(left.is_empty(), "{context}: still there: {left:?}");
    let mine = descendants_of(std::process::id() as i32);
    assert!(
        mine.is_empty(),
        "{context}: this test still has descendants: {mine:?}"
    );
}

fn value_of(locals: &Value, name: &str) -> String {
    locals["locals"]
        .as_array()
        .expect("locals")
        .iter()
        .find(|v| v["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {locals}"))["value"]
        .as_str()
        .expect("value")
        .to_owned()
}

/// Run `chronos replay` on the target with `script` on stdin; returns stdout.
fn replay_script(script: &str) -> String {
    let mut child = Command::new(CHRONOS)
        .args(["replay", TARGET])
        .current_dir(repo())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start chronos replay");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(script.as_bytes())
        .expect("write the script");
    let out = child.wait_with_output().expect("chronos replay output");
    assert!(out.status.success(), "chronos replay exited {}", out.status);
    String::from_utf8(out.stdout).expect("utf-8 output")
}

#[test]
fn live_session_through_the_launcher() {
    let _guard = serial();

    // ---- expectations, from an independent in-process recording ----------
    const LATE: u64 = 40; // loop body about to run with i == 40
    const EARLY: u64 = 7; // ... with i == 7
    let reference = engine_reference(&[EARLY, LATE - 1, LATE]);
    let (early, before_late, late) = (&reference[0], &reference[1], &reference[2]);
    assert!(early.step < before_late.step && before_late.step < late.step);
    assert_eq!(early.pc, late.pc, "the same instruction each time round");
    println!(
        "reference: i=={EARLY} at step {} pc {}; i=={LATE} at step {} pc {}",
        early.step, early.pc, late.step, late.pc
    );
    assert!(
        descendants_of(std::process::id() as i32).is_empty(),
        "the reference session is gone"
    );

    // ---- the launcher -----------------------------------------------------
    let ui = Launcher::start(TARGET);
    let api = &ui.api;

    // The address is printed before recording has finished; until then the
    // session says so. (On a fast machine this window can be missed.)
    let first = api.get("/api/state").json();
    if first["status"] == "initializing" {
        assert_eq!(first["seq"], 0);
        assert_eq!(first["stop_reason"], Value::Null);
        assert_eq!(api.get("/api/timeline").json()["recording"], false);
        let busy = api.get("/api/registers");
        assert!(busy.status == 503 || busy.status == 200, "{busy:?}");
    } else {
        println!("note: recording finished before the first request");
    }

    let state = api.wait_started(START_LIMIT);
    assert_eq!(state["status"], "stopped", "{state}");
    assert_eq!(state["seq"], 1, "the first real state");
    assert_eq!(state["error"], Value::Null);
    // A new session is at the end of the recording.
    assert_eq!(state["stop_reason"]["kind"], "end_of_recording");
    let timeline = api.get("/api/timeline").json();
    let total = timeline["total_steps"].as_u64().expect("total");
    assert_eq!(timeline["current_step"], total);
    assert!(late.step < total);

    let caps = api.get("/api/capabilities").json();
    assert_eq!(caps["backend"], "live");
    let verbs: Vec<&str> = caps["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(verbs.contains(&"next") && verbs.contains(&"reverse_next"));
    assert!(!verbs.contains(&"finish"));

    // ---- the token is required --------------------------------------------
    for path in ["/api/state", "/api/registers", "/api/sources"] {
        let reply = api.get_with(path, None);
        assert_eq!(reply.status, 401, "{path} without a token");
        assert_eq!(reply.json()["error"]["code"], "unauthorized");
        let reply = api.get_with(path, Some(&"0".repeat(64)));
        assert_eq!(reply.status, 401, "{path} with a wrong token");
    }

    // ---- seek to a fixed interior step: PC, file:line, variable ------------
    let update = api.ok("seek", Some(&late.step.to_string()));
    assert_eq!(update["state"]["status"], "stopped");
    assert_eq!(update["state"]["stop_reason"]["kind"], "seek");
    assert_eq!(update["timeline"]["current_step"], late.step);
    assert_eq!(update["state"]["pc"], late.pc.as_str());
    let location = &update["state"]["location"];
    assert_eq!(location["file"], SOURCE);
    assert_eq!(location["line"], BODY_LINE);
    let source_id = location["source_id"]
        .as_str()
        .expect("a readable source")
        .to_owned();
    let locals = api.get("/api/locals?frame=0").json();
    assert_eq!(locals["available"], true);
    assert_eq!(locals["seq"], update["seq"]);
    assert_eq!(value_of(&locals, "i"), LATE.to_string());
    assert_eq!(
        value_of(&locals, "counter"),
        counter_before_iteration(LATE as i64).to_string()
    );
    assert_eq!(counter_before_iteration(LATE as i64), 780);
    let registers = api.get("/api/registers").json();
    assert_eq!(registers["available"], true);
    let reg_pc = u64::from_str_radix(
        registers["pc"].as_str().unwrap().trim_start_matches("0x"),
        16,
    )
    .unwrap();
    assert_eq!(format!("{reg_pc:#x}"), late.pc);
    let frames = api.get("/api/stack").json();
    assert_eq!(frames["frames"][0]["function"], "main");
    assert_eq!(frames["frames"][0]["line"], BODY_LINE);

    // ---- seek backward: the earlier value ----------------------------------
    let update = api.ok("seek", Some(&early.step.to_string()));
    assert_eq!(update["timeline"]["current_step"], early.step);
    assert_eq!(update["state"]["pc"], early.pc.as_str());
    assert_eq!(update["state"]["location"]["line"], BODY_LINE);
    let locals = api.get("/api/locals").json();
    assert_eq!(value_of(&locals, "i"), EARLY.to_string());
    assert_eq!(
        value_of(&locals, "counter"),
        counter_before_iteration(EARLY as i64).to_string()
    );
    assert_eq!(counter_before_iteration(EARLY as i64), 21);

    // ---- reverse-continue to a breakpoint ----------------------------------
    // Set with the name the source list shows.
    let update = api.ok("break", Some(&format!("{SOURCE}:{BODY_LINE}")));
    let bp = update["state"]["breakpoints"][0].clone();
    assert_eq!(bp["line"], BODY_LINE);
    assert_eq!(bp["source_id"], source_id.as_str());
    assert_eq!(bp["hits"], 100);
    assert_eq!(bp["addrs"][0], late.pc.as_str());
    api.ok("seek", Some(&late.step.to_string()));
    let update = api.ok("reverse_continue", None);
    assert_eq!(update["state"]["stop_reason"]["kind"], "breakpoint");
    assert_eq!(update["state"]["stop_reason"]["breakpoint_id"], bp["id"]);
    // The hit before i == 40 is i == 39.
    assert_eq!(update["timeline"]["current_step"], before_late.step);
    let locals = api.get("/api/locals").json();
    assert_eq!(value_of(&locals, "i"), (LATE - 1).to_string());
    assert_eq!(
        value_of(&locals, "counter"),
        counter_before_iteration(LATE as i64 - 1).to_string()
    );

    // ---- a continue that hits nothing --------------------------------------
    let reply = api.command("delete", Some("999"));
    assert_eq!(reply.status, 404);
    assert_eq!(reply.json()["error"]["code"], "unknown_breakpoint");
    let update = api.ok("delete", Some(&bp["id"].to_string()));
    assert_eq!(update["state"]["breakpoints"], serde_json::json!([]));
    let update = api.ok("continue", None);
    assert_eq!(update["state"]["stop_reason"]["kind"], "end_of_recording");
    assert_eq!(update["timeline"]["current_step"], total);
    let reply = api.command("seek", Some(&(total + 1).to_string()));
    assert_eq!(reply.status, 409);
    assert_eq!(reply.json()["error"]["code"], "out_of_range");

    // ---- sources: by id only ------------------------------------------------
    let sources = api.get("/api/sources").json();
    let listed: Vec<&str> = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["file"].as_str().unwrap())
        .collect();
    assert_eq!(listed, [SOURCE], "only the target's own source is listed");
    let reply = api.get(&format!("/api/source?id={source_id}"));
    assert_eq!(reply.status, 200);
    let text = reply.json();
    assert_eq!(text["file"], SOURCE);
    assert_eq!(
        text["lines"][BODY_LINE as usize - 1]
            .as_str()
            .unwrap()
            .trim(),
        "counter += i;"
    );
    for (query, status) in [
        ("id=/etc/passwd", 404),
        ("id=..%2F..%2F..%2Fetc%2Fpasswd", 404),
        ("id=examples%2Floop_counter.c", 404),
        ("id=src-999", 404),
        ("path=/etc/passwd", 400),
        ("file=/etc/passwd", 400),
    ] {
        let reply = api.get(&format!("/api/source?{query}"));
        assert_eq!(reply.status, status, "{query}: {}", reply.body);
        assert!(!reply.body.contains("root:"), "{query}");
    }

    // ---- the REPL and the API agree ------------------------------------------
    let update = api.ok("seek", Some(&late.step.to_string()));
    let api_where = format!(
        "[{}/{}] {} at {}:{}",
        update["timeline"]["current_step"],
        update["timeline"]["total_steps"],
        update["state"]["pc"].as_str().unwrap(),
        update["state"]["location"]["file"].as_str().unwrap(),
        update["state"]["location"]["line"],
    );
    let api_locals = api.get("/api/locals").json();
    println!(
        "api and repl: {api_where}, counter = {}",
        value_of(&api_locals, "counter")
    );
    let script = format!(
        "seek {}\nwhere\nprint counter\nprint i\nseek {}\nquit\n",
        late.step,
        total + 1
    );
    let out = replay_script(&script);
    let lines: Vec<&str> = out.lines().collect();
    // `seek` prints where it landed, and `where` prints the same line again.
    let at = lines
        .iter()
        .position(|l| *l == api_where)
        .unwrap_or_else(|| panic!("REPL never printed {api_where:?}:\n{out}"));
    assert_eq!(
        lines[at + 1..at + 4],
        [
            api_where.as_str(),
            value_of(&api_locals, "counter").as_str(),
            value_of(&api_locals, "i").as_str(),
        ],
        "REPL output:\n{out}"
    );
    // The out-of-range seek prints the engine's typed error, the same text
    // the API sends.
    let api_error = api.command("seek", Some(&(total + 1).to_string())).json();
    assert_eq!(
        lines[at + 4],
        format!("error: {}", api_error["error"]["message"].as_str().unwrap()),
        "REPL output:\n{out}"
    );

    // ---- shut down: nothing is left ------------------------------------------
    let family = ui.family();
    let targets = family.iter().filter(|p| p.comm == "loop_counter").count();
    assert!(
        targets >= 2,
        "the session holds its live process and checkpoints: {family:?}"
    );
    let status = ui.stop(libc::SIGTERM);
    assert!(status.success(), "chronos ui exited {status} after SIGTERM");
    assert_nothing_left(&family, "after SIGTERM");
}

#[test]
fn stopping_the_launcher_while_it_records_leaves_nothing_behind() {
    let _guard = serial();
    let ui = Launcher::start(TARGET);
    // Wait until the target has been launched, so there is something to
    // clean up, then interrupt at once: normally in the middle of recording.
    let start = Instant::now();
    let family = loop {
        let family = ui.family();
        if !family.is_empty() || start.elapsed() > Duration::from_secs(30) {
            break family;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(!family.is_empty(), "the launcher started the target");
    let state = ui.api.get("/api/state").json();
    println!(
        "interrupting with status {} and {} processes",
        state["status"],
        family.len()
    );
    // Take the list again right before the signal: more may have appeared.
    let family = ui.family();
    let status = ui.stop(libc::SIGINT);
    assert!(status.success(), "chronos ui exited {status} after SIGINT");
    assert_nothing_left(&family, "after SIGINT while recording");
}

#[test]
fn a_refused_target_is_served_as_a_failed_session() {
    let _guard = serial();
    let ui = Launcher::start("examples/build/clock_reader");
    let state = ui.api.wait_started(START_LIMIT);
    assert_eq!(state["status"], "failed");
    let message = state["error"].as_str().expect("the engine's message");
    assert!(message.contains("clock_gettime"), "{message}");
    let registers = ui.api.get("/api/registers").json();
    assert_eq!(registers["available"], false);
    assert_eq!(registers["gprs"], serde_json::json!([]));
    let reply = ui.api.command("step", None);
    assert_eq!(reply.status, 409);
    assert_eq!(reply.json()["error"]["code"], "session_failed");
    let family = ui.family();
    let status = ui.stop(libc::SIGTERM);
    assert!(status.success(), "chronos ui exited {status}");
    assert_nothing_left(&family, "after a failed session");
}

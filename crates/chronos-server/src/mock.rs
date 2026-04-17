//! A mock [`DebugBackend`] simulating a recorded run of
//! `examples/loop_counter.c`.
//!
//! The mock precomputes a line-granular execution trace of the whole program
//! (entry, `counter = 0`, 100 loop iterations, `printf`, `return`) and keeps a
//! cursor into it. Forward commands move the cursor forward, reverse commands
//! and `seek` move it backward, breakpoints bind to source lines and are
//! honoured by `continue`/`reverse_continue`. Variables, registers and PSTATE
//! flags are derived from the trace entry under the cursor, so scrubbing the
//! timeline visibly changes `i` and `counter` in the UI.
//!
//! Nothing here talks to a real process; it exists so the M7 UI can be built
//! and demoed before M5/M6 land.

use crate::types::{
    Breakpoint, Checkpoint, Frame, Gpr, LocalsResponse, Location, Pstate, PstateFlags, Registers,
    SessionState, SourceFile, Status, StopReason, Timeline, TimelineHit, Variable,
};
use crate::{Command, DebugBackend};

/// Mirror of `examples/loop_counter.c` (kept inline so the crate builds even
/// if the examples tree is regenerated concurrently).
const LOOP_COUNTER_C: &str = "\
#include <stdio.h>

int main(void) {
    long counter = 0;

    for (int i = 0; i < 100; i++) {
        counter += i;
    }

    printf(\"counter = %ld\\n\", counter);
    return 0;
}
";

/// File name the mock session reports for all of `main`.
const FILE: &str = "loop_counter.c";

/// Fake load address of `main`; line N maps to `MAIN_BASE + 4 * N` so PCs look
/// like AArch64 text addresses and move as the line moves.
const MAIN_BASE: u64 = 0x0000_aaaa_aaaa_0740;

/// Fake stack pointer for `main`'s frame.
const MAIN_SP: u64 = 0x0000_ffff_ffff_f2a0;

/// One stop in the precomputed trace: the source line plus the variable
/// values observable at that stop.
#[derive(Debug, Clone, Copy)]
struct TraceEntry {
    /// 1-based source line of the stop.
    line: u32,
    /// Value of `i` if it is in scope, else `None`.
    i: Option<i32>,
    /// Value of `counter` if it has been initialised, else `None`.
    counter: Option<i64>,
}

/// Mock debug session over a synthetic recording of `loop_counter.c`.
#[derive(Debug)]
pub struct MockBackend {
    trace: Vec<TraceEntry>,
    /// Index into `trace` == the global step ordinal.
    cursor: usize,
    breakpoints: Vec<Breakpoint>,
    next_bp_id: u32,
    hits: Vec<TimelineHit>,
    stop_reason: StopReason,
    checkpoints: Vec<Checkpoint>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    /// Spacing of synthetic checkpoints along the trace, in steps.
    const CHECKPOINT_INTERVAL: usize = 40;

    /// Build the full synthetic recording, stopped at the entry point.
    pub fn new() -> Self {
        let trace = Self::build_trace();
        let checkpoints = (0..trace.len())
            .step_by(Self::CHECKPOINT_INTERVAL)
            .enumerate()
            .map(|(id, step)| Checkpoint {
                id: id as u32,
                step: step as u64,
            })
            .collect();
        Self {
            trace,
            cursor: 0,
            breakpoints: Vec::new(),
            next_bp_id: 1,
            hits: Vec::new(),
            stop_reason: StopReason::Entry,
            checkpoints,
        }
    }

    /// The line-granular trace of the whole program run.
    fn build_trace() -> Vec<TraceEntry> {
        let mut t = Vec::with_capacity(2 * 100 + 8);
        // Entry: stopped at the opening of main; nothing initialised yet.
        t.push(TraceEntry {
            line: 3,
            i: None,
            counter: None,
        });
        // About to execute `long counter = 0;`.
        t.push(TraceEntry {
            line: 4,
            i: None,
            counter: None,
        });
        let mut counter: i64 = 0;
        for i in 0..100_i32 {
            // Loop head: condition check with `i` current.
            t.push(TraceEntry {
                line: 6,
                i: Some(i),
                counter: Some(counter),
            });
            // Body: `counter += i;` about to execute.
            t.push(TraceEntry {
                line: 7,
                i: Some(i),
                counter: Some(counter),
            });
            counter += i64::from(i);
        }
        // Final condition check that fails (i == 100).
        t.push(TraceEntry {
            line: 6,
            i: Some(100),
            counter: Some(counter),
        });
        // printf, then return. `i` is out of scope again.
        t.push(TraceEntry {
            line: 10,
            i: None,
            counter: Some(counter),
        });
        t.push(TraceEntry {
            line: 11,
            i: None,
            counter: Some(counter),
        });
        // Closing brace: the "exited" pseudo-stop at the end of the recording.
        t.push(TraceEntry {
            line: 12,
            i: None,
            counter: Some(counter),
        });
        t
    }

    fn last_step(&self) -> usize {
        self.trace.len() - 1
    }

    fn entry(&self) -> TraceEntry {
        self.trace[self.cursor]
    }

    fn exited(&self) -> bool {
        self.cursor == self.last_step()
    }

    fn pc_value(&self) -> u64 {
        MAIN_BASE + 4 * u64::from(self.entry().line)
    }

    fn hex(v: u64) -> String {
        format!("0x{v:x}")
    }

    fn hex64(v: u64) -> String {
        format!("0x{v:016x}")
    }

    /// Move the cursor and record why we stopped there.
    fn stop_at(&mut self, step: usize, reason: StopReason) -> SessionState {
        self.cursor = step.min(self.last_step());
        self.stop_reason = if self.cursor == 0 {
            StopReason::Entry
        } else if self.exited() {
            StopReason::Exit
        } else {
            reason
        };
        self.session_state()
    }

    /// Find the next (or previous) trace index whose line has an enabled
    /// breakpoint, exclusive of the current cursor.
    fn scan_for_breakpoint(&self, forward: bool) -> Option<usize> {
        let lines: Vec<u32> = self
            .breakpoints
            .iter()
            .filter(|b| b.enabled)
            .map(|b| b.line)
            .collect();
        if lines.is_empty() {
            return None;
        }
        let hit = |idx: &usize| lines.contains(&self.trace[*idx].line);
        if forward {
            (self.cursor + 1..self.trace.len()).find(hit)
        } else {
            (0..self.cursor).rev().find(hit)
        }
    }

    /// Record a breakpoint hit at the current cursor (idempotent per step).
    fn record_hit(&mut self) {
        let line = self.entry().line;
        let step = self.cursor as u64;
        let Some(bp) = self
            .breakpoints
            .iter_mut()
            .find(|b| b.enabled && b.line == line)
        else {
            return;
        };
        bp.hits += 1;
        let id = bp.id;
        if !self
            .hits
            .iter()
            .any(|h| h.step == step && h.breakpoint_id == id)
        {
            self.hits.push(TimelineHit {
                step,
                breakpoint_id: id,
            });
            self.hits.sort_by_key(|h| h.step);
        }
    }

    /// Run forward/backward until a breakpoint or the end of the recording.
    fn do_continue(&mut self, forward: bool) -> Result<SessionState, String> {
        if forward && self.exited() {
            return Err("the program has exited; use reverse commands or seek".into());
        }
        match self.scan_for_breakpoint(forward) {
            Some(step) => {
                let reason = if forward {
                    StopReason::Breakpoint
                } else {
                    StopReason::Reverse
                };
                self.stop_at(step, reason);
                self.record_hit();
                // Re-derive: record_hit bumped the breakpoint's hit counter.
                Ok(self.session_state())
            }
            None if forward => Ok(self.stop_at(self.last_step(), StopReason::Exit)),
            None => Ok(self.stop_at(0, StopReason::Entry)),
        }
    }

    /// Single step in either direction. In this mock, `step`, `next` and
    /// `stepi` all advance one trace entry: the trace is line-granular and
    /// `main` never calls into code we pretend to have line info for.
    fn do_step(&mut self, forward: bool) -> Result<SessionState, String> {
        if forward {
            if self.exited() {
                return Err("the program has exited; use reverse commands or seek".into());
            }
            Ok(self.stop_at(self.cursor + 1, StopReason::Step))
        } else {
            if self.cursor == 0 {
                return Err("already at the start of the recording".into());
            }
            Ok(self.stop_at(self.cursor - 1, StopReason::Reverse))
        }
    }

    /// `finish`: run to the end of the current function. `main` is the only
    /// frame with source, so this stops at `return 0;`.
    fn do_finish(&mut self) -> Result<SessionState, String> {
        if self.exited() {
            return Err("the program has exited; use reverse commands or seek".into());
        }
        let ret = self.last_step() - 1; // line 11, `return 0;`
        Ok(self.stop_at(ret, StopReason::Step))
    }

    /// `break` with `file:line` or a function name (`main`).
    fn do_break(&mut self, arg: Option<String>) -> Result<SessionState, String> {
        let arg = arg.ok_or("break requires an argument: file:line or function name")?;
        let line = Self::resolve_break_target(&arg)?;
        if self.breakpoints.iter().any(|b| b.line == line) {
            return Err(format!("breakpoint already set at {FILE}:{line}"));
        }
        let id = self.next_bp_id;
        self.next_bp_id += 1;
        self.breakpoints.push(Breakpoint {
            id,
            file: FILE.to_owned(),
            line,
            addr: Self::hex(MAIN_BASE + 4 * u64::from(line)),
            enabled: true,
            hits: 0,
        });
        Ok(self.session_state())
    }

    /// Resolve a break target to a line of `loop_counter.c`.
    fn resolve_break_target(arg: &str) -> Result<u32, String> {
        if arg == "main" {
            return Ok(3);
        }
        let (file, line) = arg
            .rsplit_once(':')
            .ok_or_else(|| format!("unknown function {arg:?}; the mock only knows `main`"))?;
        if !FILE.ends_with(file.trim_start_matches("./")) && file != FILE {
            return Err(format!("no source file named {file:?} in the mock session"));
        }
        let line: u32 = line
            .parse()
            .map_err(|_| format!("invalid line number {line:?}"))?;
        let max = LOOP_COUNTER_C.lines().count() as u32;
        if line == 0 || line > max {
            return Err(format!("line {line} is outside {FILE} (1..={max})"));
        }
        Ok(line)
    }

    fn do_delete(&mut self, arg: Option<String>) -> Result<SessionState, String> {
        let arg = arg.ok_or("delete requires a breakpoint id")?;
        let id: u32 = arg
            .parse()
            .map_err(|_| format!("invalid breakpoint id {arg:?}"))?;
        let before = self.breakpoints.len();
        self.breakpoints.retain(|b| b.id != id);
        if self.breakpoints.len() == before {
            return Err(format!("no breakpoint with id {id}"));
        }
        Ok(self.session_state())
    }

    /// `seek`: jump the cursor to an absolute step (timeline scrub).
    fn do_seek(&mut self, arg: Option<String>) -> Result<SessionState, String> {
        let arg = arg.ok_or("seek requires a step number")?;
        let step: u64 = arg.parse().map_err(|_| format!("invalid step {arg:?}"))?;
        let target = (step as usize).min(self.last_step());
        let reason = if target < self.cursor {
            StopReason::Reverse
        } else {
            StopReason::Step
        };
        Ok(self.stop_at(target, reason))
    }

    /// PSTATE NZCV as the loop's `subs`-style compare `i - 100` would leave
    /// them: N set while `i < 100` (negative difference), Z at `i == 100`,
    /// C set only when the subtraction does not borrow (`i >= 100` unsigned).
    fn flags(&self) -> PstateFlags {
        let i = self.entry().i.unwrap_or(0);
        let diff = i - 100;
        PstateFlags {
            n: diff < 0,
            z: diff == 0,
            c: i as u32 >= 100,
            v: false,
        }
    }
}

impl DebugBackend for MockBackend {
    fn state(&mut self) -> SessionState {
        self.session_state()
    }

    fn source(&mut self, file: &str) -> Option<SourceFile> {
        let normalized = file.trim_start_matches("./");
        if normalized != FILE && !normalized.ends_with(&format!("/{FILE}")) {
            return None;
        }
        Some(SourceFile {
            file: FILE.to_owned(),
            lines: LOOP_COUNTER_C.lines().map(str::to_owned).collect(),
        })
    }

    fn stack(&mut self) -> Vec<Frame> {
        let mut frames = vec![Frame {
            index: 0,
            pc: Self::hex(self.pc_value()),
            function: "main".to_owned(),
            file: FILE.to_owned(),
            line: self.entry().line,
        }];
        // A plausible libc caller frame with no source available, so the UI's
        // missing-source path is exercised.
        frames.push(Frame {
            index: 1,
            pc: Self::hex(0x0000_ffff_a7b2_84c4),
            function: "__libc_start_call_main".to_owned(),
            file: "libc-start.c".to_owned(),
            line: 74,
        });
        frames
    }

    fn locals(&mut self, frame: usize) -> LocalsResponse {
        match frame {
            0 => self.main_locals(),
            1 => Self::libc_frame_vars(),
            _ => LocalsResponse::default(),
        }
    }

    fn registers(&mut self) -> Registers {
        let e = self.entry();
        let counter = e.counter.unwrap_or(0) as u64;
        let i = e.i.unwrap_or(0) as u64;
        let gprs = (0u64..=30)
            .map(|n| {
                // x0 tracks counter and x1 tracks i so scrubbing visibly
                // changes registers; the rest are stable, plausible values.
                let value = match n {
                    0 => counter,
                    1 => i,
                    29 => MAIN_SP,               // frame pointer
                    30 => 0x0000_ffff_a7b2_84c4, // link register -> libc
                    _ => 0x0000_aaaa_aaaa_0000 + n * 0x111,
                };
                Gpr {
                    name: format!("x{n}"),
                    value: Self::hex64(value),
                }
            })
            .collect();
        let f = self.flags();
        let raw = (u32::from(f.n) << 31)
            | (u32::from(f.z) << 30)
            | (u32::from(f.c) << 29)
            | (u32::from(f.v) << 28);
        Registers {
            gprs,
            sp: Self::hex64(MAIN_SP),
            pc: Self::hex64(self.pc_value()),
            pstate: Pstate {
                raw: format!("0x{raw:08x}"),
                flags: f,
            },
        }
    }

    fn timeline(&mut self) -> Timeline {
        Timeline {
            recording: true,
            current_step: self.cursor as u64,
            total_steps: self.last_step() as u64,
            checkpoints: self.checkpoints.clone(),
            hits: self.hits.clone(),
        }
    }

    fn command(&mut self, cmd: Command) -> Result<SessionState, String> {
        match cmd.cmd.as_str() {
            "continue" => self.do_continue(true),
            "reverse_continue" => self.do_continue(false),
            "step" | "next" | "stepi" => self.do_step(true),
            "reverse_step" | "reverse_next" | "reverse_stepi" => self.do_step(false),
            "finish" => self.do_finish(),
            "break" => self.do_break(cmd.arg),
            "delete" => self.do_delete(cmd.arg),
            "seek" => self.do_seek(cmd.arg),
            other => Err(format!("unknown command {other:?}")),
        }
    }
}

impl MockBackend {
    /// Session snapshot at the current cursor (the trait's `state` forwards
    /// here).
    fn session_state(&self) -> SessionState {
        let exited = self.exited();
        SessionState {
            status: if exited {
                Status::Exited
            } else {
                Status::Stopped
            },
            exit_code: exited.then_some(0),
            pc: Self::hex(self.pc_value()),
            location: (!exited).then(|| Location {
                file: FILE.to_owned(),
                line: self.entry().line,
                column: 5,
            }),
            stop_reason: self.stop_reason,
            breakpoints: self.breakpoints.clone(),
        }
    }

    fn main_locals(&self) -> LocalsResponse {
        let e = self.entry();
        let mut locals = vec![Variable {
            name: "counter".to_owned(),
            ty: "long".to_owned(),
            value: e
                .counter
                .map_or_else(|| "<uninitialized>".to_owned(), |c| c.to_string()),
            children: None,
        }];
        if let Some(i) = e.i {
            locals.push(Variable {
                name: "i".to_owned(),
                ty: "int".to_owned(),
                value: i.to_string(),
                children: None,
            });
        }
        LocalsResponse {
            args: vec![],
            locals,
        }
    }

    /// Arguments of the fake `__libc_start_call_main` frame; a nested struct
    /// so the UI's expandable-variable rendering is demonstrable.
    fn libc_frame_vars() -> LocalsResponse {
        let argv0 = Variable {
            name: "argv[0]".to_owned(),
            ty: "char *".to_owned(),
            value: "\"./loop_counter\"".to_owned(),
            children: None,
        };
        let args = vec![
            Variable {
                name: "main".to_owned(),
                ty: "int (*)(int, char **, char **)".to_owned(),
                value: Self::hex(MAIN_BASE + 12),
                children: None,
            },
            Variable {
                name: "argc".to_owned(),
                ty: "int".to_owned(),
                value: "1".to_owned(),
                children: None,
            },
            Variable {
                name: "argv".to_owned(),
                ty: "char **".to_owned(),
                value: "0xfffffffff408".to_owned(),
                children: Some(vec![argv0]),
            },
        ];
        LocalsResponse {
            args,
            locals: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(c: &str, arg: Option<&str>) -> Command {
        Command {
            cmd: c.to_owned(),
            arg: arg.map(str::to_owned),
        }
    }

    #[test]
    fn starts_at_entry() {
        let mut b = MockBackend::new();
        let s = DebugBackend::state(&mut b);
        assert_eq!(s.status, Status::Stopped);
        assert_eq!(s.stop_reason, StopReason::Entry);
        assert_eq!(s.location.unwrap().line, 3);
    }

    #[test]
    fn step_moves_forward_and_reverse_step_returns() {
        let mut b = MockBackend::new();
        let s1 = b.command(cmd("step", None)).unwrap();
        assert_eq!(s1.location.as_ref().unwrap().line, 4);
        let s2 = b.command(cmd("step", None)).unwrap();
        assert_eq!(s2.location.as_ref().unwrap().line, 6);
        let s3 = b.command(cmd("reverse_step", None)).unwrap();
        assert_eq!(s3.location.as_ref().unwrap().line, 4);
        assert_eq!(s3.stop_reason, StopReason::Reverse);
    }

    #[test]
    fn break_and_continue_hit_the_loop_body() {
        let mut b = MockBackend::new();
        let s = b.command(cmd("break", Some("loop_counter.c:7"))).unwrap();
        assert_eq!(s.breakpoints.len(), 1);
        let s = b.command(cmd("continue", None)).unwrap();
        assert_eq!(s.stop_reason, StopReason::Breakpoint);
        assert_eq!(s.location.as_ref().unwrap().line, 7);
        assert_eq!(s.breakpoints[0].hits, 1);
        // i == 0 at the first hit.
        let locals = DebugBackend::locals(&mut b, 0);
        let i = locals.locals.iter().find(|v| v.name == "i").unwrap();
        assert_eq!(i.value, "0");
        // Second hit: i == 1, and the timeline recorded both hits.
        let s = b.command(cmd("continue", None)).unwrap();
        assert_eq!(s.breakpoints[0].hits, 2);
        assert_eq!(DebugBackend::timeline(&mut b).hits.len(), 2);
    }

    #[test]
    fn reverse_continue_returns_to_previous_hit() {
        let mut b = MockBackend::new();
        b.command(cmd("break", Some("loop_counter.c:7"))).unwrap();
        b.command(cmd("continue", None)).unwrap();
        b.command(cmd("continue", None)).unwrap();
        let fwd = DebugBackend::timeline(&mut b).current_step;
        let s = b.command(cmd("reverse_continue", None)).unwrap();
        assert_eq!(s.stop_reason, StopReason::Reverse);
        assert!(DebugBackend::timeline(&mut b).current_step < fwd);
        assert_eq!(s.location.unwrap().line, 7);
    }

    #[test]
    fn seek_changes_variables() {
        let mut b = MockBackend::new();
        // Step 3 = first loop body stop (i=0); a later seek lands mid-loop.
        b.command(cmd("seek", Some("3"))).unwrap();
        let early = DebugBackend::locals(&mut b, 0);
        b.command(cmd("seek", Some("103"))).unwrap();
        let late = DebugBackend::locals(&mut b, 0);
        let counter_of = |l: &LocalsResponse| {
            l.locals
                .iter()
                .find(|v| v.name == "counter")
                .unwrap()
                .value
                .clone()
        };
        assert_ne!(counter_of(&early), counter_of(&late));
        // Seeking backwards reports a reverse stop.
        let s = b.command(cmd("seek", Some("3"))).unwrap();
        assert_eq!(s.stop_reason, StopReason::Reverse);
    }

    #[test]
    fn continue_without_breakpoints_exits_and_is_rewindable() {
        let mut b = MockBackend::new();
        let s = b.command(cmd("continue", None)).unwrap();
        assert_eq!(s.status, Status::Exited);
        assert_eq!(s.exit_code, Some(0));
        assert!(s.location.is_none());
        assert!(b.command(cmd("step", None)).is_err());
        let s = b.command(cmd("reverse_step", None)).unwrap();
        assert_eq!(s.status, Status::Stopped);
        assert_eq!(s.location.unwrap().line, 11);
    }

    #[test]
    fn delete_removes_breakpoint() {
        let mut b = MockBackend::new();
        let s = b.command(cmd("break", Some("main"))).unwrap();
        let id = s.breakpoints[0].id;
        let s = b.command(cmd("delete", Some(&id.to_string()))).unwrap();
        assert!(s.breakpoints.is_empty());
        assert!(b.command(cmd("delete", Some("42"))).is_err());
    }

    #[test]
    fn registers_track_the_loop() {
        let mut b = MockBackend::new();
        b.command(cmd("seek", Some("103"))).unwrap();
        let r = DebugBackend::registers(&mut b);
        assert_eq!(r.gprs.len(), 31);
        assert_eq!(r.gprs[0].name, "x0");
        assert_eq!(r.gprs[30].name, "x30");
        // While i < 100 the compare i-100 is negative: N set, C clear.
        assert!(r.pstate.flags.n);
        assert!(!r.pstate.flags.c);
        assert!(r.pstate.raw.starts_with("0x8"));
    }

    #[test]
    fn source_is_served_for_the_known_file_only() {
        let mut b = MockBackend::new();
        let src = DebugBackend::source(&mut b, "loop_counter.c").unwrap();
        assert_eq!(src.lines.len(), 12);
        assert!(src.lines[6].contains("counter += i"));
        assert!(DebugBackend::source(&mut b, "libc-start.c").is_none());
    }

    #[test]
    fn nested_variables_expose_children() {
        let mut b = MockBackend::new();
        let vars = DebugBackend::locals(&mut b, 1);
        let argv = vars.args.iter().find(|v| v.name == "argv").unwrap();
        let children = argv.children.as_ref().unwrap();
        assert_eq!(children[0].name, "argv[0]");
    }
}

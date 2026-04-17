//! Wire types for the chronos web UI JSON contract.
//!
//! These structs are the serde image of `docs/UI_API.md`. Field names are
//! `snake_case` on the wire; enums serialize as lowercase strings. Any change
//! here is a protocol change and must be reflected in `docs/UI_API.md` and in
//! `ui/dist/app.js`.

use serde::{Deserialize, Serialize};

/// Overall session status, as shown in the UI status pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Target is stopped at a live execution point.
    Stopped,
    /// Target is executing (transient; the UI rarely observes this).
    Running,
    /// Target has exited; `exit_code` carries the status.
    Exited,
    /// A recording is in progress.
    Recording,
    /// Execution is being replayed from the recording.
    Replaying,
}

/// Why the target most recently stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Stopped on a breakpoint.
    Breakpoint,
    /// Stopped after a forward step / next / finish.
    Step,
    /// Stopped on a signal.
    Signal,
    /// Stopped at the entry point (start of recorded history).
    Entry,
    /// Stopped because the target exited.
    Exit,
    /// Stopped after a reverse operation or timeline seek.
    Reverse,
}

/// A source position: file, 1-based line, 1-based column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// Source file name as the DWARF line table reports it.
    pub file: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number (0 when unknown).
    pub column: u32,
}

/// One user breakpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breakpoint {
    /// Stable identifier, used by the `delete` command.
    pub id: u32,
    /// Source file the breakpoint resolves to.
    pub file: String,
    /// 1-based resolved line.
    pub line: u32,
    /// Resolved virtual address, hex string (`0x...`).
    pub addr: String,
    /// Whether the breakpoint is armed.
    pub enabled: bool,
    /// Number of times execution has stopped here.
    pub hits: u64,
}

/// Session snapshot pushed on the WebSocket after every stop and returned by
/// `GET /api/state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    /// Overall status.
    pub status: Status,
    /// Exit status when `status == Exited`, else `null`.
    pub exit_code: Option<i32>,
    /// Current program counter, hex string (`0x...`).
    pub pc: String,
    /// Current source location, `null` when unknown (e.g. after exit).
    pub location: Option<Location>,
    /// Why the target stopped.
    pub stop_reason: StopReason,
    /// All user breakpoints.
    pub breakpoints: Vec<Breakpoint>,
}

/// Source text for one file, returned by `GET /api/source?file=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFile {
    /// File name as requested.
    pub file: String,
    /// Full text, one entry per line, without trailing newlines.
    pub lines: Vec<String>,
}

/// One call-stack frame. Frame 0 is the innermost (current) frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    /// Frame index; 0 is innermost.
    pub index: usize,
    /// Program counter in this frame, hex string.
    pub pc: String,
    /// Function name (demangled where applicable).
    pub function: String,
    /// Source file, empty string when unknown.
    pub file: String,
    /// 1-based line, 0 when unknown.
    pub line: u32,
}

/// One variable (argument or local). Aggregates carry `children`; scalars
/// omit the field entirely on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    /// Variable name.
    pub name: String,
    /// Rendered type name. Serialized as `"type"`.
    #[serde(rename = "type")]
    pub ty: String,
    /// Rendered value.
    pub value: String,
    /// Struct fields / array elements; absent for scalars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<Variable>>,
}

/// One general-purpose register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gpr {
    /// Register name, `x0`..`x30`.
    pub name: String,
    /// 64-bit value, zero-padded hex string.
    pub value: String,
}

/// Decoded PSTATE condition flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PstateFlags {
    /// Negative.
    pub n: bool,
    /// Zero.
    pub z: bool,
    /// Carry.
    pub c: bool,
    /// Overflow.
    pub v: bool,
}

/// PSTATE: raw value plus decoded NZCV flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pstate {
    /// Raw PSTATE value, hex string.
    pub raw: String,
    /// Decoded condition flags.
    pub flags: PstateFlags,
}

/// Full register file, returned by `GET /api/registers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registers {
    /// `x0`..`x30`, in order.
    pub gprs: Vec<Gpr>,
    /// Stack pointer, hex string.
    pub sp: String,
    /// Program counter, hex string.
    pub pc: String,
    /// PSTATE with decoded flags.
    pub pstate: Pstate,
}

/// One checkpoint marker on the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Checkpoint identifier.
    pub id: u32,
    /// Execution point (global step ordinal) the checkpoint was taken at.
    pub step: u64,
}

/// A recorded breakpoint hit, drawn as a tick on the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineHit {
    /// Execution point of the hit.
    pub step: u64,
    /// Which breakpoint was hit.
    pub breakpoint_id: u32,
}

/// Recording timeline, returned by `GET /api/timeline` and embedded in every
/// WebSocket push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timeline {
    /// Whether a recording exists / is being extended.
    pub recording: bool,
    /// Current execution point: steps since run start (global ordinal).
    pub current_step: u64,
    /// Known extent of the recording (grows while recording).
    pub total_steps: u64,
    /// Checkpoint markers.
    pub checkpoints: Vec<Checkpoint>,
    /// Recorded breakpoint hits.
    pub hits: Vec<TimelineHit>,
}

/// A UI command, the body of `POST /api/command`. `cmd` is one of the REPL
/// verbs listed in `docs/UI_API.md`; `arg` is verb-specific.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// Verb: `continue`, `step`, `next`, `stepi`, `finish`,
    /// `reverse_continue`, `reverse_step`, `reverse_next`, `reverse_stepi`,
    /// `break`, `delete`, `seek`.
    pub cmd: String,
    /// Verb argument (`file:line`/`func` for `break`, breakpoint id for
    /// `delete`, step ordinal for `seek`), `null` otherwise.
    #[serde(default)]
    pub arg: Option<String>,
}

/// Response body of `GET /api/locals?frame=n`, and the return type of
/// [`crate::DebugBackend::locals`].
///
/// NOTE: `docs/UI_API.md` declares the trait method as returning
/// `Vec<Variable>`, but the wire format splits arguments from locals and
/// `Variable` carries no arg/local discriminator, so a flat `Vec` cannot be
/// partitioned by the server. The trait therefore returns this struct
/// directly. The JSON on the wire is exactly as documented.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalsResponse {
    /// Formal parameters of the selected frame's function.
    pub args: Vec<Variable>,
    /// Local variables in scope at the frame's PC.
    pub locals: Vec<Variable>,
}

/// Response body of `GET /api/stack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackResponse {
    /// Frames, innermost first.
    pub frames: Vec<Frame>,
}

/// A message pushed to WebSocket clients after every stop / seek.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsPush {
    /// New session state plus the timeline it belongs to.
    State {
        /// Session snapshot after the stop.
        state: SessionState,
        /// Timeline after the stop.
        timeline: Timeline,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_str, json, to_value, Value};

    fn sample_state() -> SessionState {
        SessionState {
            status: Status::Stopped,
            exit_code: None,
            pc: "0xaaaaaaaa0760".into(),
            location: Some(Location {
                file: "loop_counter.c".into(),
                line: 7,
                column: 9,
            }),
            stop_reason: StopReason::Breakpoint,
            breakpoints: vec![Breakpoint {
                id: 1,
                file: "loop_counter.c".into(),
                line: 7,
                addr: "0xaaaaaaaa0758".into(),
                enabled: true,
                hits: 3,
            }],
        }
    }

    #[test]
    fn session_state_wire_format() {
        let v = to_value(sample_state()).unwrap();
        assert_eq!(
            v,
            json!({
                "status": "stopped",
                "exit_code": null,
                "pc": "0xaaaaaaaa0760",
                "location": { "file": "loop_counter.c", "line": 7, "column": 9 },
                "stop_reason": "breakpoint",
                "breakpoints": [{
                    "id": 1, "file": "loop_counter.c", "line": 7,
                    "addr": "0xaaaaaaaa0758", "enabled": true, "hits": 3
                }]
            })
        );
        // Round-trip.
        let back: SessionState = serde_json::from_value(v).unwrap();
        assert_eq!(back, sample_state());
    }

    #[test]
    fn status_and_stop_reason_are_lowercase() {
        for (s, txt) in [
            (Status::Stopped, "\"stopped\""),
            (Status::Running, "\"running\""),
            (Status::Exited, "\"exited\""),
            (Status::Recording, "\"recording\""),
            (Status::Replaying, "\"replaying\""),
        ] {
            assert_eq!(serde_json::to_string(&s).unwrap(), txt);
        }
        for (r, txt) in [
            (StopReason::Breakpoint, "\"breakpoint\""),
            (StopReason::Step, "\"step\""),
            (StopReason::Signal, "\"signal\""),
            (StopReason::Entry, "\"entry\""),
            (StopReason::Exit, "\"exit\""),
            (StopReason::Reverse, "\"reverse\""),
        ] {
            assert_eq!(serde_json::to_string(&r).unwrap(), txt);
        }
    }

    #[test]
    fn source_file_wire_format() {
        let s = SourceFile {
            file: "loop_counter.c".into(),
            lines: vec!["#include <stdio.h>".into(), String::new()],
        };
        assert_eq!(
            to_value(&s).unwrap(),
            json!({ "file": "loop_counter.c", "lines": ["#include <stdio.h>", ""] })
        );
    }

    #[test]
    fn frame_wire_format() {
        let f = Frame {
            index: 0,
            pc: "0xaaaaaaaa0760".into(),
            function: "main".into(),
            file: "loop_counter.c".into(),
            line: 7,
        };
        assert_eq!(
            to_value(StackResponse { frames: vec![f] }).unwrap(),
            json!({ "frames": [{
                "index": 0, "pc": "0xaaaaaaaa0760", "function": "main",
                "file": "loop_counter.c", "line": 7
            }]})
        );
    }

    #[test]
    fn variable_children_absent_for_scalars() {
        let scalar = Variable {
            name: "n".into(),
            ty: "int".into(),
            value: "5".into(),
            children: None,
        };
        let v = to_value(&scalar).unwrap();
        assert_eq!(v, json!({ "name": "n", "type": "int", "value": "5" }));
        assert!(v.get("children").is_none());

        let agg = Variable {
            name: "p".into(),
            ty: "struct point".into(),
            value: "{...}".into(),
            children: Some(vec![scalar.clone()]),
        };
        assert_eq!(
            to_value(&agg).unwrap(),
            json!({
                "name": "p", "type": "struct point", "value": "{...}",
                "children": [{ "name": "n", "type": "int", "value": "5" }]
            })
        );
        // Deserializing without `children` yields None.
        let back: Variable = from_str(r#"{"name":"n","type":"int","value":"5"}"#).unwrap();
        assert_eq!(back, scalar);
    }

    #[test]
    fn registers_wire_format() {
        let r = Registers {
            gprs: vec![Gpr {
                name: "x0".into(),
                value: "0x0000000000000005".into(),
            }],
            sp: "0xfffffffff2a0".into(),
            pc: "0xaaaaaaaa0760".into(),
            pstate: Pstate {
                raw: "0x60000000".into(),
                flags: PstateFlags {
                    n: false,
                    z: true,
                    c: true,
                    v: false,
                },
            },
        };
        assert_eq!(
            to_value(&r).unwrap(),
            json!({
                "gprs": [{ "name": "x0", "value": "0x0000000000000005" }],
                "sp": "0xfffffffff2a0",
                "pc": "0xaaaaaaaa0760",
                "pstate": { "raw": "0x60000000",
                            "flags": { "n": false, "z": true, "c": true, "v": false } }
            })
        );
    }

    #[test]
    fn timeline_wire_format() {
        let t = Timeline {
            recording: true,
            current_step: 12345,
            total_steps: 98765,
            checkpoints: vec![
                Checkpoint { id: 0, step: 0 },
                Checkpoint { id: 1, step: 10000 },
            ],
            hits: vec![TimelineHit {
                step: 4242,
                breakpoint_id: 1,
            }],
        };
        assert_eq!(
            to_value(&t).unwrap(),
            json!({
                "recording": true,
                "current_step": 12345,
                "total_steps": 98765,
                "checkpoints": [{ "id": 0, "step": 0 }, { "id": 1, "step": 10000 }],
                "hits": [{ "step": 4242, "breakpoint_id": 1 }]
            })
        );
    }

    #[test]
    fn command_arg_defaults_to_none() {
        let c: Command = from_str(r#"{"cmd":"step"}"#).unwrap();
        assert_eq!(c.cmd, "step");
        assert_eq!(c.arg, None);
        let c: Command = from_str(r#"{"cmd":"seek","arg":"120"}"#).unwrap();
        assert_eq!(c.arg.as_deref(), Some("120"));
    }

    #[test]
    fn locals_response_wire_format() {
        let l = LocalsResponse {
            args: vec![],
            locals: vec![Variable {
                name: "counter".into(),
                ty: "long".into(),
                value: "4950".into(),
                children: None,
            }],
        };
        assert_eq!(
            to_value(&l).unwrap(),
            json!({
                "args": [],
                "locals": [{ "name": "counter", "type": "long", "value": "4950" }]
            })
        );
    }

    #[test]
    fn ws_push_is_tagged_with_type_state() {
        let push = WsPush::State {
            state: sample_state(),
            timeline: Timeline {
                recording: true,
                current_step: 1,
                total_steps: 2,
                checkpoints: vec![],
                hits: vec![],
            },
        };
        let v = to_value(&push).unwrap();
        assert_eq!(v.get("type"), Some(&Value::String("state".into())));
        assert!(v.get("state").is_some());
        assert!(v.get("timeline").is_some());
    }
}

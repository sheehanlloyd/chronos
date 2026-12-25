//! Wire types for the chronos web UI JSON contract.
//!
//! These structs are the serde image of `docs/UI_API.md`. Field names are
//! `snake_case` on the wire; enums serialize as lowercase strings. Any change
//! here is a protocol change and must be reflected in `docs/UI_API.md` and in
//! `ui/dist/app.js`.

use serde::{Deserialize, Serialize};

/// Overall session status, as shown in the UI status pill.
///
/// Failure is its own status: a session that could not be recorded or that
/// broke mid-way is `Failed` (with [`SessionState::error`] set), never
/// `Exited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The session is still being set up (e.g. the recording is in progress).
    Initializing,
    /// Target is stopped at an execution point that can be inspected.
    Stopped,
    /// Target is executing (transient; the UI rarely observes this).
    Running,
    /// The recorded program has exited; `exit_code` carries the status.
    Exited,
    /// The session cannot be used: recording was refused, setup failed, or
    /// the session broke. `error` carries the engine's message.
    Failed,
}

/// Why the target most recently stopped. Serialized as an object tagged with
/// `kind`, e.g. `{"kind":"breakpoint","breakpoint_id":1}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    /// The initial stop of a fresh session.
    Entry,
    /// A step / next / stepi / finish (in either direction) completed.
    Step,
    /// A timeline seek landed here.
    Seek,
    /// Execution (forward or reverse) stopped on a user breakpoint.
    Breakpoint {
        /// Which breakpoint was hit.
        breakpoint_id: u32,
    },
    /// Forward execution ran out of recording without hitting a breakpoint.
    EndOfRecording,
    /// Reverse execution reached the first recorded point without hitting a
    /// breakpoint.
    StartOfHistory,
}

/// Which kind of backend is serving the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// Simulated data from [`crate::mock::MockBackend`]; not a real process.
    Mock,
    /// A real recorded target.
    Live,
}

/// A command verb. The wire spelling is the `snake_case` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    /// Run forward to the next breakpoint or the end of the recording.
    Continue,
    /// Step one source line forward, entering calls.
    Step,
    /// Step one source line forward, stepping over calls.
    Next,
    /// Step one instruction forward.
    Stepi,
    /// Run forward until the current function returns.
    Finish,
    /// Run backward to the previous breakpoint or the start of history.
    ReverseContinue,
    /// Step one source line backward, entering calls.
    ReverseStep,
    /// Step one source line backward, stepping over calls.
    ReverseNext,
    /// Step one instruction backward.
    ReverseStepi,
    /// Set a breakpoint (`file:line` or a function name).
    Break,
    /// Delete a breakpoint by id.
    Delete,
    /// Jump to an absolute step of the recording (timeline scrub).
    Seek,
}

impl Verb {
    /// Every verb the protocol knows, in documentation order.
    pub const ALL: [Verb; 12] = [
        Verb::Continue,
        Verb::Step,
        Verb::Next,
        Verb::Stepi,
        Verb::Finish,
        Verb::ReverseContinue,
        Verb::ReverseStep,
        Verb::ReverseNext,
        Verb::ReverseStepi,
        Verb::Break,
        Verb::Delete,
        Verb::Seek,
    ];

    /// The wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Verb::Continue => "continue",
            Verb::Step => "step",
            Verb::Next => "next",
            Verb::Stepi => "stepi",
            Verb::Finish => "finish",
            Verb::ReverseContinue => "reverse_continue",
            Verb::ReverseStep => "reverse_step",
            Verb::ReverseNext => "reverse_next",
            Verb::ReverseStepi => "reverse_stepi",
            Verb::Break => "break",
            Verb::Delete => "delete",
            Verb::Seek => "seek",
        }
    }

    /// Parse the wire spelling; `None` for anything else.
    pub fn parse(s: &str) -> Option<Verb> {
        Verb::ALL.into_iter().find(|v| v.as_str() == s)
    }
}

/// What the backend can do, returned by `GET /api/capabilities`. Fixed for
/// the lifetime of the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Mock or live. The UI shows a "MOCK DATA" badge for `mock`.
    pub backend: BackendKind,
    /// The verbs this backend implements. Any other verb is answered with
    /// the `unsupported` error and the UI shows no control for it.
    pub verbs: Vec<Verb>,
}

/// A source position: file, 1-based line, 1-based column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// Id to pass to `GET /api/source?id=`; `null` when the file is not one
    /// of the session's readable sources.
    pub source_id: Option<String>,
    /// Display name of the file (never used to read from disk).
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
    /// Source id of the file, `null` when it is not a readable source or
    /// the breakpoint is on a symbol.
    pub source_id: Option<String>,
    /// Display name of the file the breakpoint resolves to; empty for a
    /// breakpoint on a symbol.
    pub file: String,
    /// 1-based resolved line (the next line with code when the requested
    /// one has none); 0 for a breakpoint on a symbol.
    pub line: u32,
    /// The symbol name, for a breakpoint set on a function name; else
    /// `null`.
    pub symbol: Option<String>,
    /// Every address the breakpoint covers, hex strings (`0x...`). One line
    /// can map to several addresses.
    pub addrs: Vec<String>,
    /// Whether the breakpoint is armed.
    pub enabled: bool,
    /// How many points of the whole recording are at this breakpoint. It
    /// does not depend on where the session currently is.
    pub hits: u64,
}

/// Session snapshot pushed on the WebSocket after every stop and returned by
/// `GET /api/state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    /// Overall status.
    pub status: Status,
    /// Exit status when `status == Exited`, else `null`.
    pub exit_code: Option<i32>,
    /// The engine's message when `status == Failed`, else `null`.
    pub error: Option<String>,
    /// Current program counter, hex string (`0x...`); empty when there is no
    /// inspectable execution point.
    pub pc: String,
    /// Current source location, `null` when unknown.
    pub location: Option<Location>,
    /// Why the target stopped; `null` while initializing or failed.
    pub stop_reason: Option<StopReason>,
    /// All user breakpoints.
    pub breakpoints: Vec<Breakpoint>,
}

/// One entry of `GET /api/sources`: a source file that belongs to the
/// session and may be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceEntry {
    /// Opaque id, valid for this session only.
    pub id: String,
    /// Display name (path relative to its permitted root).
    pub file: String,
}

/// Source text for one file, returned by `GET /api/source?id=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFile {
    /// The id that was requested.
    pub id: String,
    /// Display name of the file.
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
    /// Source id of the file, `null` when it is not a readable source.
    pub source_id: Option<String>,
    /// Display name of the source file, empty string when unknown.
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
///
/// When there is no process to read (the session is at the point where the
/// program had already exited, or it failed), `available` is `false`, `gprs`
/// is empty and the other fields are empty strings. Zeros are never sent in
/// place of values that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registers {
    /// Whether the values below were read from the program.
    pub available: bool,
    /// `x0`..`x30`, in order; empty when not available.
    pub gprs: Vec<Gpr>,
    /// Stack pointer, hex string; empty when not available.
    pub sp: String,
    /// Program counter, hex string; empty when not available.
    pub pc: String,
    /// PSTATE with decoded flags; `raw` is empty when not available.
    pub pstate: Pstate,
}

impl Registers {
    /// The answer for a point that has no registers to read.
    pub fn unavailable() -> Self {
        Self {
            available: false,
            gprs: Vec::new(),
            sp: String::new(),
            pc: String::new(),
            pstate: Pstate {
                raw: String::new(),
                flags: PstateFlags {
                    n: false,
                    z: false,
                    c: false,
                    v: false,
                },
            },
        }
    }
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
    /// Every recorded point at which a breakpoint is hit, in step order.
    /// `null` when the backend does not list them (see `docs/UI_API.md`);
    /// an empty list means there really are none.
    pub hits: Option<Vec<TimelineHit>>,
}

impl Timeline {
    /// The timeline of a session that has no recording (still starting, or
    /// failed).
    pub fn none() -> Self {
        Self {
            recording: false,
            current_step: 0,
            total_steps: 0,
            checkpoints: Vec::new(),
            hits: None,
        }
    }
}

/// The body of `POST /api/command`, as sent by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRequest {
    /// Verb, one of [`Verb`]'s wire spellings.
    pub cmd: String,
    /// Verb argument (`file:line`/`func` for `break`, breakpoint id for
    /// `delete`, step ordinal for `seek`); `null` or absent otherwise.
    #[serde(default)]
    pub arg: Option<String>,
    /// Optional client-chosen id, echoed back in the response and in the
    /// WebSocket push the command produces.
    #[serde(default)]
    pub request_id: Option<String>,
}

/// Where a `break` command points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakTarget {
    /// `file:line`. `file` is a display name from `GET /api/sources` (or any
    /// name the debug info knows); it is never opened by this crate.
    Line {
        /// File name as the client typed it.
        file: String,
        /// 1-based line.
        line: u32,
    },
    /// A function name.
    Function(String),
}

/// A validated command, handed to [`crate::DebugBackend::command`]. The
/// server parses and checks the argument before the backend sees it, so
/// every backend reports malformed input the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// See [`Verb::Continue`].
    Continue,
    /// See [`Verb::Step`].
    Step,
    /// See [`Verb::Next`].
    Next,
    /// See [`Verb::Stepi`].
    Stepi,
    /// See [`Verb::Finish`].
    Finish,
    /// See [`Verb::ReverseContinue`].
    ReverseContinue,
    /// See [`Verb::ReverseStep`].
    ReverseStep,
    /// See [`Verb::ReverseNext`].
    ReverseNext,
    /// See [`Verb::ReverseStepi`].
    ReverseStepi,
    /// Set a breakpoint.
    Break(BreakTarget),
    /// Delete the breakpoint with this id.
    Delete(u32),
    /// Jump to this step of the recording.
    Seek(u64),
}

impl Command {
    /// The verb this command came from.
    pub fn verb(&self) -> Verb {
        match self {
            Command::Continue => Verb::Continue,
            Command::Step => Verb::Step,
            Command::Next => Verb::Next,
            Command::Stepi => Verb::Stepi,
            Command::Finish => Verb::Finish,
            Command::ReverseContinue => Verb::ReverseContinue,
            Command::ReverseStep => Verb::ReverseStep,
            Command::ReverseNext => Verb::ReverseNext,
            Command::ReverseStepi => Verb::ReverseStepi,
            Command::Break(_) => Verb::Break,
            Command::Delete(_) => Verb::Delete,
            Command::Seek(_) => Verb::Seek,
        }
    }

    /// Validate `arg` for `verb`. Errors use the `invalid_argument` code.
    pub fn parse(verb: Verb, arg: Option<&str>) -> Result<Command, CommandError> {
        let arg = arg.map(str::trim).filter(|a| !a.is_empty());
        let no_arg = |cmd: Command| match arg {
            None => Ok(cmd),
            Some(_) => Err(CommandError::new(
                ErrorCode::InvalidArgument,
                format!("{} takes no argument", verb.as_str()),
            )),
        };
        let need_arg = |what: &str| {
            arg.ok_or_else(|| {
                CommandError::new(
                    ErrorCode::InvalidArgument,
                    format!("{} needs {what}", verb.as_str()),
                )
            })
        };
        match verb {
            Verb::Continue => no_arg(Command::Continue),
            Verb::Step => no_arg(Command::Step),
            Verb::Next => no_arg(Command::Next),
            Verb::Stepi => no_arg(Command::Stepi),
            Verb::Finish => no_arg(Command::Finish),
            Verb::ReverseContinue => no_arg(Command::ReverseContinue),
            Verb::ReverseStep => no_arg(Command::ReverseStep),
            Verb::ReverseNext => no_arg(Command::ReverseNext),
            Verb::ReverseStepi => no_arg(Command::ReverseStepi),
            Verb::Break => {
                let arg = need_arg("a target: file:line or a function name")?;
                Ok(Command::Break(parse_break_target(arg)?))
            }
            Verb::Delete => {
                let arg = need_arg("a breakpoint id")?;
                let id = parse_digits::<u32>(arg).ok_or_else(|| {
                    CommandError::new(
                        ErrorCode::InvalidArgument,
                        "delete needs a numeric breakpoint id",
                    )
                })?;
                Ok(Command::Delete(id))
            }
            Verb::Seek => {
                let arg = need_arg("a step number")?;
                let step = parse_digits::<u64>(arg).ok_or_else(|| {
                    CommandError::new(ErrorCode::InvalidArgument, "seek needs a step number")
                })?;
                Ok(Command::Seek(step))
            }
        }
    }
}

/// Parse a plain decimal number (digits only: no sign, no whitespace).
fn parse_digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `file:line` when the text after the last `:` is a number, otherwise a
/// function name (which may itself contain `::`).
fn parse_break_target(arg: &str) -> Result<BreakTarget, CommandError> {
    if let Some((file, line)) = arg.rsplit_once(':') {
        if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) {
            let line = line.parse::<u32>().ok().filter(|l| *l > 0).ok_or_else(|| {
                CommandError::new(
                    ErrorCode::InvalidArgument,
                    "break needs a line number of 1 or more",
                )
            })?;
            if file.is_empty() {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "break needs a file name before the line number",
                ));
            }
            return Ok(BreakTarget::Line {
                file: file.to_owned(),
                line,
            });
        }
    }
    Ok(BreakTarget::Function(arg.to_owned()))
}

/// Stable machine-readable error codes. Each maps to one HTTP status (see
/// [`ErrorCode::http_status`]); clients should branch on the code, never on
/// the message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The request itself is malformed (bad JSON, bad query string).
    BadRequest,
    /// The session token is missing or wrong.
    Unauthorized,
    /// The request came from a foreign origin or used the wrong `Host`.
    Forbidden,
    /// No such resource (unknown source id, unknown API path).
    NotFound,
    /// The source file is larger than the server is willing to send.
    TooLarge,
    /// `cmd` is not a verb of this protocol.
    UnknownCommand,
    /// The verb's argument is missing or malformed.
    InvalidArgument,
    /// The request is well-formed but points outside the recording (seek
    /// past the end).
    OutOfRange,
    /// `delete` named a breakpoint that does not exist.
    UnknownBreakpoint,
    /// The verb exists but this backend does not implement it.
    Unsupported,
    /// The session has failed; nothing can be executed.
    SessionFailed,
    /// The request needs a running program, and at this point of the
    /// recording the program had already exited.
    NoLiveState,
    /// The engine could not carry out the operation (for example replay did
    /// not reproduce the recording). The session is still where it was.
    EngineError,
    /// Too many requests are waiting, or the session is still starting; try
    /// again shortly.
    Busy,
    /// A newer `seek` replaced this one before it finished.
    Superseded,
    /// The server itself broke (the backend thread is gone).
    Internal,
}

impl ErrorCode {
    /// The HTTP status every error with this code is sent with.
    pub fn http_status(self) -> u16 {
        match self {
            ErrorCode::BadRequest | ErrorCode::UnknownCommand | ErrorCode::InvalidArgument => 400,
            ErrorCode::Unauthorized => 401,
            ErrorCode::Forbidden => 403,
            ErrorCode::NotFound | ErrorCode::UnknownBreakpoint => 404,
            ErrorCode::OutOfRange
            | ErrorCode::SessionFailed
            | ErrorCode::NoLiveState
            | ErrorCode::Superseded => 409,
            ErrorCode::TooLarge => 413,
            ErrorCode::Internal | ErrorCode::EngineError => 500,
            ErrorCode::Unsupported => 501,
            ErrorCode::Busy => 503,
        }
    }
}

/// A structured error: the `error` member of every error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandError {
    /// Stable code.
    pub code: ErrorCode,
    /// Human-readable explanation for display.
    pub message: String,
}

impl CommandError {
    /// Build an error.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

/// The JSON body of every error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// What went wrong.
    pub error: CommandError,
    /// The client's request id, when the failed request carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Why a source file could not be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceError {
    /// The id is not one of the session's sources, or the file can no longer
    /// be read from inside its permitted root.
    NotFound,
    /// The file is larger than the size cap.
    TooLarge,
}

/// A read response stamped with the state sequence number it was computed
/// at. `seq` is flattened next to the body's own fields on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamped<T> {
    /// Sequence number of the session state this answer belongs to.
    pub seq: u64,
    /// The answer itself.
    #[serde(flatten)]
    pub body: T,
}

/// Response body of `GET /api/locals?frame=n`, and the return type of
/// [`crate::DebugBackend::locals`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalsResponse {
    /// Whether the frame exists and could be read. `false` (with empty lists)
    /// when there is no process at this point or no such frame.
    pub available: bool,
    /// Formal parameters of the selected frame's function.
    pub args: Vec<Variable>,
    /// Local variables in scope at the frame's PC.
    pub locals: Vec<Variable>,
}

impl LocalsResponse {
    /// The answer for a point or frame that has no variables to read.
    pub fn unavailable() -> Self {
        Self::default()
    }
}

/// Response body of `GET /api/stack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackResponse {
    /// Frames, innermost first.
    pub frames: Vec<Frame>,
}

/// Response body of `GET /api/sources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcesResponse {
    /// The session's readable source files.
    pub sources: Vec<SourceEntry>,
}

/// One acknowledged session state: the response to `POST /api/command` and
/// the payload of every WebSocket push.
///
/// `seq` grows by one every time the session state changes. A client must
/// ignore any update whose `seq` is not greater than the last one it
/// applied; that is what makes a late answer to an old scrub harmless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateUpdate {
    /// Sequence number of this state.
    pub seq: u64,
    /// Request id of the command that produced this state, if it had one.
    pub request_id: Option<String>,
    /// Session snapshot.
    pub state: SessionState,
    /// Timeline belonging to the same snapshot.
    pub timeline: Timeline,
}

/// A message pushed to WebSocket clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsPush {
    /// A new acknowledged state.
    State(StateUpdate),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_str, json, to_value, Value};

    fn sample_state() -> SessionState {
        SessionState {
            status: Status::Stopped,
            exit_code: None,
            error: None,
            pc: "0xaaaaaaaa0760".into(),
            location: Some(Location {
                source_id: Some("src-0".into()),
                file: "loop_counter.c".into(),
                line: 7,
                column: 9,
            }),
            stop_reason: Some(StopReason::Breakpoint { breakpoint_id: 1 }),
            breakpoints: vec![Breakpoint {
                id: 1,
                source_id: Some("src-0".into()),
                file: "loop_counter.c".into(),
                line: 7,
                symbol: None,
                addrs: vec!["0xaaaaaaaa0758".into(), "0xaaaaaaaa0770".into()],
                enabled: true,
                hits: 3,
            }],
        }
    }

    fn sample_timeline() -> Timeline {
        Timeline {
            recording: true,
            current_step: 1,
            total_steps: 2,
            checkpoints: vec![],
            hits: Some(vec![]),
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
                "error": null,
                "pc": "0xaaaaaaaa0760",
                "location": {
                    "source_id": "src-0", "file": "loop_counter.c", "line": 7, "column": 9
                },
                "stop_reason": { "kind": "breakpoint", "breakpoint_id": 1 },
                "breakpoints": [{
                    "id": 1, "source_id": "src-0", "file": "loop_counter.c", "line": 7,
                    "symbol": null,
                    "addrs": ["0xaaaaaaaa0758", "0xaaaaaaaa0770"],
                    "enabled": true, "hits": 3
                }]
            })
        );
        let back: SessionState = serde_json::from_value(v).unwrap();
        assert_eq!(back, sample_state());
    }

    #[test]
    fn failed_state_carries_the_message_and_no_stop_reason() {
        let s = SessionState {
            status: Status::Failed,
            exit_code: None,
            error: Some("recording refused: target is not AArch64".into()),
            pc: String::new(),
            location: None,
            stop_reason: None,
            breakpoints: vec![],
        };
        assert_eq!(
            to_value(&s).unwrap(),
            json!({
                "status": "failed",
                "exit_code": null,
                "error": "recording refused: target is not AArch64",
                "pc": "",
                "location": null,
                "stop_reason": null,
                "breakpoints": []
            })
        );
    }

    #[test]
    fn status_spellings() {
        for (s, txt) in [
            (Status::Initializing, "\"initializing\""),
            (Status::Stopped, "\"stopped\""),
            (Status::Running, "\"running\""),
            (Status::Exited, "\"exited\""),
            (Status::Failed, "\"failed\""),
        ] {
            assert_eq!(serde_json::to_string(&s).unwrap(), txt);
        }
    }

    #[test]
    fn stop_reasons_are_tagged_objects() {
        for (r, v) in [
            (StopReason::Entry, json!({ "kind": "entry" })),
            (StopReason::Step, json!({ "kind": "step" })),
            (StopReason::Seek, json!({ "kind": "seek" })),
            (
                StopReason::Breakpoint { breakpoint_id: 4 },
                json!({ "kind": "breakpoint", "breakpoint_id": 4 }),
            ),
            (
                StopReason::EndOfRecording,
                json!({ "kind": "end_of_recording" }),
            ),
            (
                StopReason::StartOfHistory,
                json!({ "kind": "start_of_history" }),
            ),
        ] {
            assert_eq!(to_value(r).unwrap(), v);
        }
    }

    #[test]
    fn verbs_round_trip_and_reject_unknown_spellings() {
        for v in Verb::ALL {
            assert_eq!(Verb::parse(v.as_str()), Some(v));
            assert_eq!(to_value(v).unwrap(), json!(v.as_str()));
        }
        assert_eq!(Verb::parse("warp"), None);
        assert_eq!(Verb::parse("Step"), None);
        assert_eq!(Verb::parse(""), None);
    }

    #[test]
    fn capabilities_wire_format() {
        let c = Capabilities {
            backend: BackendKind::Mock,
            verbs: vec![Verb::Step, Verb::ReverseStep, Verb::Seek],
        };
        assert_eq!(
            to_value(&c).unwrap(),
            json!({ "backend": "mock", "verbs": ["step", "reverse_step", "seek"] })
        );
        assert_eq!(to_value(BackendKind::Live).unwrap(), json!("live"));
    }

    #[test]
    fn command_request_optional_fields_default_to_none() {
        let c: CommandRequest = from_str(r#"{"cmd":"step"}"#).unwrap();
        assert_eq!(c.cmd, "step");
        assert_eq!(c.arg, None);
        assert_eq!(c.request_id, None);
        let c: CommandRequest =
            from_str(r#"{"cmd":"seek","arg":"120","request_id":"r7"}"#).unwrap();
        assert_eq!(c.arg.as_deref(), Some("120"));
        assert_eq!(c.request_id.as_deref(), Some("r7"));
    }

    #[test]
    fn command_arguments_are_validated() {
        assert_eq!(Command::parse(Verb::Step, None), Ok(Command::Step));
        assert_eq!(
            Command::parse(Verb::Seek, Some("120")),
            Ok(Command::Seek(120))
        );
        assert_eq!(
            Command::parse(Verb::Delete, Some("3")),
            Ok(Command::Delete(3))
        );
        assert_eq!(
            Command::parse(Verb::Break, Some("loop_counter.c:7")),
            Ok(Command::Break(BreakTarget::Line {
                file: "loop_counter.c".into(),
                line: 7
            }))
        );
        assert_eq!(
            Command::parse(Verb::Break, Some("ns::main")),
            Ok(Command::Break(BreakTarget::Function("ns::main".into())))
        );
        for (verb, arg) in [
            (Verb::Step, Some("1")),
            (Verb::Seek, None),
            (Verb::Seek, Some("")),
            (Verb::Seek, Some("-1")),
            (Verb::Seek, Some("+1")),
            (Verb::Seek, Some("1e3")),
            (Verb::Seek, Some("99999999999999999999999")),
            (Verb::Delete, None),
            (Verb::Delete, Some("abc")),
            (Verb::Delete, Some("1.5")),
            (Verb::Break, None),
            (Verb::Break, Some("   ")),
            (Verb::Break, Some("loop_counter.c:0")),
            (Verb::Break, Some(":7")),
        ] {
            let err = Command::parse(verb, arg).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{verb:?} {arg:?}");
        }
    }

    #[test]
    fn every_error_code_has_a_fixed_status() {
        let table = [
            (ErrorCode::BadRequest, "bad_request", 400),
            (ErrorCode::Unauthorized, "unauthorized", 401),
            (ErrorCode::Forbidden, "forbidden", 403),
            (ErrorCode::NotFound, "not_found", 404),
            (ErrorCode::TooLarge, "too_large", 413),
            (ErrorCode::UnknownCommand, "unknown_command", 400),
            (ErrorCode::InvalidArgument, "invalid_argument", 400),
            (ErrorCode::OutOfRange, "out_of_range", 409),
            (ErrorCode::UnknownBreakpoint, "unknown_breakpoint", 404),
            (ErrorCode::Unsupported, "unsupported", 501),
            (ErrorCode::SessionFailed, "session_failed", 409),
            (ErrorCode::NoLiveState, "no_live_state", 409),
            (ErrorCode::EngineError, "engine_error", 500),
            (ErrorCode::Busy, "busy", 503),
            (ErrorCode::Superseded, "superseded", 409),
            (ErrorCode::Internal, "internal", 500),
        ];
        for (code, name, status) in table {
            assert_eq!(to_value(code).unwrap(), json!(name));
            assert_eq!(code.http_status(), status, "{name}");
        }
    }

    #[test]
    fn error_body_wire_format() {
        let body = ErrorBody {
            error: CommandError::new(ErrorCode::UnknownBreakpoint, "no breakpoint 9"),
            request_id: None,
        };
        assert_eq!(
            to_value(&body).unwrap(),
            json!({ "error": { "code": "unknown_breakpoint", "message": "no breakpoint 9" } })
        );
        let body = ErrorBody {
            request_id: Some("r1".into()),
            ..body
        };
        assert_eq!(to_value(&body).unwrap()["request_id"], "r1");
    }

    #[test]
    fn source_wire_formats() {
        let s = SourceFile {
            id: "src-0".into(),
            file: "loop_counter.c".into(),
            lines: vec!["#include <stdio.h>".into(), String::new()],
        };
        assert_eq!(
            to_value(&s).unwrap(),
            json!({ "id": "src-0", "file": "loop_counter.c",
                    "lines": ["#include <stdio.h>", ""] })
        );
        let l = SourcesResponse {
            sources: vec![SourceEntry {
                id: "src-0".into(),
                file: "loop_counter.c".into(),
            }],
        };
        assert_eq!(
            to_value(&l).unwrap(),
            json!({ "sources": [{ "id": "src-0", "file": "loop_counter.c" }] })
        );
    }

    #[test]
    fn stamped_reads_carry_seq_next_to_their_own_fields() {
        let f = Frame {
            index: 0,
            pc: "0xaaaaaaaa0760".into(),
            function: "main".into(),
            source_id: Some("src-0".into()),
            file: "loop_counter.c".into(),
            line: 7,
        };
        let v = to_value(Stamped {
            seq: 12,
            body: StackResponse { frames: vec![f] },
        })
        .unwrap();
        assert_eq!(
            v,
            json!({ "seq": 12, "frames": [{
                "index": 0, "pc": "0xaaaaaaaa0760", "function": "main",
                "source_id": "src-0", "file": "loop_counter.c", "line": 7
            }]})
        );
        let v = to_value(Stamped {
            seq: 3,
            body: sample_state(),
        })
        .unwrap();
        assert_eq!(v["seq"], 3);
        assert_eq!(v["status"], "stopped");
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
        let back: Variable = from_str(r#"{"name":"n","type":"int","value":"5"}"#).unwrap();
        assert_eq!(back, scalar);
    }

    #[test]
    fn registers_wire_format() {
        let r = Registers {
            available: true,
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
                "available": true,
                "gprs": [{ "name": "x0", "value": "0x0000000000000005" }],
                "sp": "0xfffffffff2a0",
                "pc": "0xaaaaaaaa0760",
                "pstate": { "raw": "0x60000000",
                            "flags": { "n": false, "z": true, "c": true, "v": false } }
            })
        );
    }

    #[test]
    fn unavailable_reads_are_explicit_and_carry_no_zeros() {
        assert_eq!(
            to_value(Registers::unavailable()).unwrap(),
            json!({
                "available": false,
                "gprs": [],
                "sp": "",
                "pc": "",
                "pstate": { "raw": "",
                            "flags": { "n": false, "z": false, "c": false, "v": false } }
            })
        );
        assert_eq!(
            to_value(LocalsResponse::unavailable()).unwrap(),
            json!({ "available": false, "args": [], "locals": [] })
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
            hits: Some(vec![TimelineHit {
                step: 4242,
                breakpoint_id: 1,
            }]),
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
        // A backend that does not list hits says so; it does not send [].
        let v = to_value(Timeline::none()).unwrap();
        assert_eq!(v["hits"], Value::Null);
        assert_eq!(v["recording"], false);
    }

    #[test]
    fn locals_response_wire_format() {
        let l = LocalsResponse {
            available: true,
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
                "available": true,
                "args": [],
                "locals": [{ "name": "counter", "type": "long", "value": "4950" }]
            })
        );
    }

    #[test]
    fn state_update_and_ws_push_wire_format() {
        let update = StateUpdate {
            seq: 9,
            request_id: Some("r3".into()),
            state: sample_state(),
            timeline: sample_timeline(),
        };
        let v = to_value(&update).unwrap();
        assert_eq!(v["seq"], 9);
        assert_eq!(v["request_id"], "r3");
        assert_eq!(v["state"]["status"], "stopped");
        assert_eq!(v["timeline"]["current_step"], 1);
        assert!(v.get("type").is_none());

        let push = to_value(WsPush::State(update)).unwrap();
        assert_eq!(push["type"], "state");
        assert_eq!(push["seq"], 9);
        assert_eq!(push["request_id"], "r3");
        assert!(push["state"].is_object());
        assert!(push["timeline"].is_object());
    }
}

# Chronos web UI ↔ server JSON contract

JSON contract between `chronos-server` and the embedded UI. The server talks to
a `DebugBackend` trait; `MockBackend` implements it for UI work without a live
target, and `chronos-cli` wires the real recorder for `chronos ui`.

The Rust image of every shape below lives in `crates/chronos-server/src/types.rs`
and is pinned by unit tests there; the HTTP behaviour is pinned by
`crates/chronos-server/tests/http_api.rs`.

## Who may connect

The server is for the person who started it, on the machine it runs on.

- **Loopback only.** It binds `127.0.0.1`, on `--port` or a free port. There is
  no option to bind anything else.
- **Session token.** Every launch creates a random token and prints one line:

  ```
  chronos ui listening on http://127.0.0.1:<port>/?token=<64 hex digits>
  ```

  That URL is the way in. Every `/api/*` request must send the token in the
  `X-Chronos-Token` header. The WebSocket handshake cannot carry custom headers
  from a browser, so `/api/ws` (and only it) also accepts `?token=<token>`.
  The page reads the token from its own URL; it is never put in a cookie.
  Missing or wrong token → `401 unauthorized`.
- **Host check.** `Host` must be `127.0.0.1:<port>` or `localhost:<port>`
  (this applies to the page and its assets too). Anything else →
  `403 forbidden`. This stops DNS-rebinding pages.
- **Origin check.** If a request has an `Origin` header it must be the server's
  own origin (`http://` + the `Host` it was sent to). Anything else →
  `403 forbidden`, even with a valid token. The server sends no CORS headers,
  so other sites cannot read responses or send the token header.
- Static files (`/`, `/app.js`, `/style.css`) need no token: they contain
  nothing about the session.

## Source files

The UI never names a file by path, and the server never opens a path a client
sent. A session has a fixed list of source files, each with an opaque id:

- The list is made of the files named in the target's debug info that exist,
  are regular files, and whose real location (symlinks and `..` resolved) is
  inside a permitted root directory.
- Permitted roots for `chronos ui <target>`: the directory tree containing the
  target binary, the directory `chronos` was started in, and every directory
  given with `--source-root <dir>` (repeatable). `/` is never a default root.
- A file larger than 2 MiB is refused (`413 too_large`).
- An id that is not in the list is `404 not_found`. So is a listed file that
  has since been moved, deleted or replaced by a link pointing elsewhere.

`Location`, `Frame` and `Breakpoint` carry a `source_id` (or `null` when the
file is not readable, e.g. a libc frame) next to a display name.

## Backend trait (Rust, in chronos-server)

```rust
pub trait DebugBackend: Send + 'static {
    /// Called once, before the backend moves to its thread; must not touch the
    /// debug session.
    fn capabilities(&self) -> Capabilities;
    /// Whether start() has slow work to do (default false).
    fn startup(&self) -> bool;
    /// One-time set-up on the backend thread (a live session records here).
    fn start(&mut self);
    /// A way to stop the backend's current long operation (default none).
    fn interrupt(&self) -> Option<Interrupt>;
    fn state(&mut self) -> SessionState;
    fn sources(&mut self) -> Vec<SourceEntry>;
    /// `id` is untrusted. Anything that is not a listed id is `NotFound`.
    fn source(&mut self, id: &str) -> Result<SourceFile, SourceError>;
    fn stack(&mut self) -> Vec<Frame>;
    fn locals(&mut self, frame: usize) -> LocalsResponse;
    fn registers(&mut self) -> Registers;
    fn timeline(&mut self) -> Timeline;
    /// The verb is already known to be supported and the argument is already
    /// parsed. Returns the new state, or an error with one of the codes below.
    fn command(&mut self, cmd: Command) -> Result<SessionState, CommandError>;
}

pub enum Command {
    Continue, Step, Next, Stepi, Finish,
    ReverseContinue, ReverseStep, ReverseNext, ReverseStepi,
    Break(BreakTarget),   // Line { file, line } | Function(name)
    Delete(u32),          // breakpoint id
    Seek(u64),            // step
}
```

`capabilities`, `startup` and `interrupt` are called once before the backend
moves to its thread. Everything else runs on that one thread, one call at a
time, and the backend is dropped there.
`chronos_server::SourceSet` implements the source-file rules above and is what
a backend should use for `sources` / `source`.

## Wire types (serde JSON, snake_case fields)

```jsonc
// SessionState — GET /api/state (plus "seq"), and inside every StateUpdate
{
  "status": "initializing" | "stopped" | "running" | "exited" | "failed",
  "exit_code": null | 0,            // set only when status is "exited"
  "error": null | "recording refused: ...",  // set only when status is "failed"
  "pc": "0xaaaaaaaa0760",           // hex string; "" when there is nothing to inspect
  "location": { "source_id": "src-0" | null, "file": "loop_counter.c", "line": 7, "column": 5 } | null,
  "stop_reason": StopReason | null, // null while initializing or failed
  "breakpoints": [ Breakpoint ]
}
// "exited": the session is at the point where the program had already exited.
// "exit_code" is set, "pc" is "" and "location" is null: there is no process.

// StopReason — an object tagged with "kind"
{ "kind": "entry" }                              // first stop of a new mock session (step 0)
{ "kind": "step" }                               // a step/next/stepi/finish finished (either direction)
{ "kind": "seek" }                               // a timeline seek landed here
{ "kind": "breakpoint", "breakpoint_id": 1 }     // stopped on that breakpoint (either direction)
{ "kind": "end_of_recording" }                   // nothing later to stop at: the session is at the final step
{ "kind": "start_of_history" }                   // nothing earlier to stop at: the session is at step 0

// Breakpoint
{ "id": 1, "source_id": "src-0" | null, "file": "loop_counter.c", "line": 7,
  "symbol": null | "main",          // set for a breakpoint on a function name (file "", line 0)
  "addrs": ["0x...", "0x..."],      // every address the breakpoint covers
  "enabled": true,
  "hits": 100 }                     // points of the whole recording at this breakpoint

// Capabilities — GET /api/capabilities (fixed for the session)
{ "backend": "mock" | "live",
  "verbs": ["continue", "step", "next", "stepi", "reverse_continue", "..."] }

// Sources — GET /api/sources
{ "sources": [ { "id": "src-0", "file": "src/loop_counter.c" } ] }

// SourceFile — GET /api/source?id=<id>
{ "id": "src-0", "file": "src/loop_counter.c", "lines": ["#include <stdio.h>", "..."] }

// Stack — GET /api/stack
{ "seq": 4, "frames": [
  { "index": 0, "pc": "0x...", "function": "recurse",
    "source_id": "src-1" | null, "file": "recursion.c", "line": 9 } ] }

// Locals — GET /api/locals?frame=0
{ "seq": 4, "available": true, "args": [Variable], "locals": [Variable] }
// "available": false (with empty lists) when there is no process at this point
// or no such frame.
// Variable
{ "name": "n", "type": "int", "value": "5",
  "children": [ /* same shape, for struct fields / array elements; absent for scalars */ ] }

// Registers — GET /api/registers
{ "seq": 4, "available": true,
  "gprs": [ { "name": "x0", "value": "0x0000000000000005" }, ... x0..x30 ],
  "sp": "0x...", "pc": "0x...", "pstate": { "raw": "0x60000000",
  "flags": { "n": false, "z": true, "c": true, "v": false } } }
// "available": false when there is no process to read (exited point, failed
// session): "gprs" is [], "sp", "pc" and "pstate.raw" are "". Zeros are never
// sent in place of values that could not be read.

// Timeline — GET /api/timeline (plus "seq"), and inside every StateUpdate
{ "recording": true,
  "current_step": 12345,            // execution point: steps since run start
  "total_steps": 98765,             // extent of the recording
  "checkpoints": [ { "id": 0, "step": 0 }, { "id": 1, "step": 10000 } ],
  "hits": [ { "step": 4242, "breakpoint_id": 1 } ] | null }
// "hits": every recorded point at a breakpoint, in step order. [] means there
// are none. null means they are not listed: the session has no recording, the
// recording is longer than the engine keeps full per-step state for (about
// 240,000 steps by default), or there are more than 5000 hits.

// StateUpdate — the response to POST /api/command, and (with "type": "state")
// every WebSocket message
{ "seq": 5, "request_id": "ui-12" | null, "state": SessionState, "timeline": Timeline }

// Error — the body of every non-2xx API response
{ "error": { "code": "out_of_range", "message": "step 900 is past the end ..." },
  "request_id": "ui-12" }           // only when the request carried one
```

## Sequence numbers

`seq` starts at 0 and grows by one each time the session state changes (every
command that succeeds, and any failed command that still changed something).
A session that has to start up first (the live backend) is `initializing` with
`seq` 0; its first real state has `seq` 1.

- A command response and the WebSocket push it causes carry the same `seq`.
- Every read (`state`, `stack`, `locals`, `registers`, `timeline`) is stamped
  with the `seq` of the state it was read from.
- A client applies a `StateUpdate` only if its `seq` is greater than the last
  one it applied, and uses stack/locals/registers only if their `seq` equals
  the state it is showing. That is what keeps a slow answer to an old request
  from replacing newer state.
- `request_id` is any string up to 128 bytes chosen by the client. It is echoed
  in the response (success or error) and in the push.

## Endpoints

| Method | Path | Returns |
|---|---|---|
| GET | `/` , `/app.js`, `/style.css` | embedded UI (no token needed) |
| GET | `/api/capabilities` | Capabilities |
| GET | `/api/state` | SessionState + `seq` |
| GET | `/api/sources` | `{ sources }` |
| GET | `/api/source?id=<id>` | SourceFile; `404 not_found`, `413 too_large`; `400 bad_request` without `id` (there is no path parameter) |
| GET | `/api/stack` | `{ seq, frames }` |
| GET | `/api/locals?frame=n` | `{ seq, args, locals }` (`frame` defaults to 0) |
| GET | `/api/registers` | Registers + `seq` |
| GET | `/api/timeline` | Timeline + `seq` |
| POST | `/api/command` | body `{ "cmd": string, "arg": string\|null, "request_id": string\|null }` → StateUpdate |
| WS | `/api/ws?token=<token>` | server sends `{ "type": "state", ...StateUpdate }` on connect and after every state change; the client sends nothing |

## Commands

`arg` is always a string or `null`.

| `cmd` | `arg` | What it does |
|---|---|---|
| `continue` | – | run forward to the next breakpoint hit, else to the end of the recording (`end_of_recording`) |
| `step` | – | one source line forward, into calls |
| `next` | – | one source line forward, over calls |
| `stepi` | – | one instruction forward |
| `finish` | – | run forward until the current function returns |
| `reverse_continue` | – | run backward to the previous breakpoint hit, else to the first recorded point (`start_of_history`) |
| `reverse_step` | – | one source line backward, into calls |
| `reverse_next` | – | one source line backward, over calls |
| `reverse_stepi` | – | one instruction backward |
| `break` | `file:line` or a function name | add a breakpoint; `file` is a display name from `/api/sources` (or any name the debug info knows) |
| `delete` | breakpoint id | remove exactly that breakpoint |
| `seek` | step number | jump to that step of the recording |

A backend lists the verbs it implements in `Capabilities.verbs`. Any other verb
is answered with `501 unsupported` and never reaches the backend, and the UI
shows no control for it.

| Backend | Verbs |
|---|---|
| mock | all of the above |
| live (`chronos ui`) | all except `finish` |

Moving at an end of the recording is not an error. A forward move at the final
step, or a backward move at step 0, succeeds, leaves the session where it is,
and reports `end_of_recording` or `start_of_history`. A continue that hits no
breakpoint goes to that end and reports the same; it is never reported as a
breakpoint.

### Breakpoints

The backend's breakpoint list is the engine's list; nothing is kept beside it.

- A hit means the PC at that point is one of the breakpoint's addresses: the
  line is about to run.
- `break file:line` on a line without code uses the next line in that file
  that has code, and `Breakpoint.line` says which. No such line →
  `invalid_argument`.
- Adding a location that already has a breakpoint succeeds and returns the
  state with the existing breakpoint: same id, no second entry.
- A file name that fits more than one source file → `invalid_argument`, with
  the candidates in the message. The display names from `/api/sources` are
  never ambiguous.
- `break <function>` (live): a breakpoint on the function's symbol, i.e. its
  first instruction, before the prologue has run, so its parameters are not
  yet readable at the stop. A live recording starts inside `main` after its
  prologue, so a breakpoint on `main` has 0 hits. Unknown name →
  `invalid_argument`. (The mock only knows `main` and treats it as line 3.)
- `delete` removes the breakpoint from the engine. An id that is not set,
  including one already deleted, is `unknown_breakpoint`. Ids are not reused.

## The live session (`chronos ui <target>`)

1. The address line is printed as soon as the server is bound. The target is
   then recorded on the backend thread. Until that finishes, `GET /api/state`
   and the WebSocket say `initializing` (`seq` 0), `GET /api/timeline` says
   `recording: false`, and everything else that needs the session is refused
   with `503 busy`.
2. When recording ends the server pushes the first real state (`seq` 1):
   - `stopped`, at the **final recorded point**, with stop reason
     `end_of_recording`. By default recording stops at the last line of
     `main` (`--stop file:line` picks another line).
   - `exited` with `exit_code`, also at the final point, if the program
     exited before reaching the stop line or `--to-exit` was given. There is
     no process at that point: `pc` is `""`, registers and locals are
     `available: false`, the stack is empty. One step back is a normal point.
   - `failed`, with the engine's message in `error`, if the target could not
     be recorded (refused because of what it imports, an unsupported event
     such as a signal or a new thread, the step budget). Every command is then
     `409 session_failed`. A session does not leave `failed`.
3. `chronos ui` runs until SIGINT (Ctrl-C), SIGTERM or SIGHUP. It then
   interrupts whatever the engine is doing, kills and reaps every process of
   the session, and exits with status 0.

The `chronos replay` REPL is built on the same session code: for the same
`seek N`, its `where` line and `print` output give the same step, PC,
file:line and values as this API (checked by
`crates/chronos-cli/tests/c4_live_smoke.rs`).

## Errors

Every error has a stable `code`; each code always uses the same HTTP status.
Branch on the code, not on the message.

| `code` | HTTP | When |
|---|---|---|
| `bad_request` | 400 | body is not a JSON command, bad query string, `request_id` too long (405 for a wrong HTTP method) |
| `unknown_command` | 400 | `cmd` is not one of the verbs above |
| `invalid_argument` | 400 | argument missing, malformed, given to a verb that takes none, or naming a file/function that does not exist |
| `unauthorized` | 401 | session token missing or wrong |
| `forbidden` | 403 | wrong `Host`, or an `Origin` that is not the server's own |
| `not_found` | 404 | unknown source id, unknown `/api/` path |
| `unknown_breakpoint` | 404 | `delete` of an id that is not set |
| `out_of_range` | 409 | a `seek` to a step past the end of the recording |
| `session_failed` | 409 | the session has failed; nothing can run |
| `no_live_state` | 409 | the operation needs a process and the program had already exited at this point |
| `superseded` | 409 | a `seek` was replaced by a newer `seek` before it ran, or while it was running |
| `too_large` | 413 | source file over 2 MiB |
| `internal` | 500 | the backend thread is gone |
| `engine_error` | 500 | the engine could not carry out the command (replay did not reproduce the recording, a ptrace call failed); the session is still at its previous position |
| `unsupported` | 501 | the verb exists but this backend does not implement it; also a replay that met an event the engine does not support |
| `busy` | 503 | too many requests are waiting, or the session is still starting (sent with `Retry-After: 1`) |

How the live backend maps engine errors (`chronos_record::RecordError`):
`OutOfRange` → `out_of_range`; `NoSuchBreakpoint` → `unknown_breakpoint`;
`NoCodeAt`, `AmbiguousFile`, `NoSuchSymbol` → `invalid_argument`;
`Unsupported`, `Refused` → `unsupported`; `NoLiveState` → `no_live_state`;
`Cancelled` → `superseded`; `Divergence`, `Replay` and lower-layer failures →
`engine_error`. The message is always the engine's own. All of these leave the
session at its previous position.

A failed command does not change the session unless the state says otherwise;
`delete` of an unknown id is an error, not a silent success.

## Backlog and scrubbing

- One thread owns the debug session and runs requests in order. At most 64
  requests may wait for it; beyond that a request is refused at once with
  `503 busy`. Nothing waits without bound and nothing is dropped silently.
- Scrubbing is "latest wins". When a `seek` reaches the front of the queue and
  a newer `seek` is already waiting behind it with no other command in
  between, the older one is answered `409 superseded` and not run. Every seek
  therefore gets a definite answer, and only the newest position is replayed.
- A `seek` that is already running when a newer one arrives (with no other
  command queued between them) is interrupted: the live backend cancels the
  engine's replay, the session stays at its previous acknowledged position,
  and the older seek is answered `409 superseded`. (A replay normally covers
  at most one checkpoint interval, 64 instructions, so this matters mostly
  for recordings that have reached the checkpoint cap.)
- The UI additionally keeps one seek in flight and remembers only the newest
  drag position. While dragging, the thumb follows the pointer; when the drag
  settles it shows `timeline.current_step` as acknowledged by the engine.

## What the UI shows

- `backend: "mock"` → a "MOCK DATA" badge next to the logo, always.
- `status: "failed"` → a red banner with `error`, a FAILED pill, empty panels,
  every control disabled. `initializing` → a "Starting the session..." banner.
- `exited` → "exit code N" in place of the location; registers, variables and
  stack say "unavailable: the program has exited at this point".
- `stop_reason` in words next to the pill: "breakpoint 2 hit",
  "end of recording", "start of history", "step", "seek", "program entry".
- Controls exist only for verbs in `Capabilities.verbs`; forward controls are
  disabled at the end of the recording and reverse controls at step 0.
- A page opened without a valid token shows how to get the right URL and
  loads no session data.

## Frontend

Dependency-free vanilla HTML/CSS/JS in `ui/dist/` (no npm, no build step),
embedded via rust-embed. `ui/dist` is the source. An optional browser check
lives in `ui/tests/` (see its README).

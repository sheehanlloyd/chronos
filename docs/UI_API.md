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

All methods but `capabilities` run on one dedicated thread, one at a time.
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

// StopReason — an object tagged with "kind"
{ "kind": "entry" }                              // first stop of a new session
{ "kind": "step" }                               // a step/next/stepi/finish finished (either direction)
{ "kind": "seek" }                               // a timeline seek landed here
{ "kind": "breakpoint", "breakpoint_id": 1 }     // stopped on that breakpoint (either direction)
{ "kind": "end_of_recording" }                   // ran forward and the recording ran out
{ "kind": "start_of_history" }                   // ran backward and reached the first recorded point

// Breakpoint
{ "id": 1, "source_id": "src-0" | null, "file": "loop_counter.c", "line": 7,
  "addrs": ["0x...", "0x..."],      // every address the line maps to
  "enabled": true, "hits": 3 }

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
{ "seq": 4, "args": [Variable], "locals": [Variable] }
// Variable
{ "name": "n", "type": "int", "value": "5",
  "children": [ /* same shape, for struct fields / array elements; absent for scalars */ ] }

// Registers — GET /api/registers
{ "seq": 4,
  "gprs": [ { "name": "x0", "value": "0x0000000000000005" }, ... x0..x30 ],
  "sp": "0x...", "pc": "0x...", "pstate": { "raw": "0x60000000",
  "flags": { "n": false, "z": true, "c": true, "v": false } } }

// Timeline — GET /api/timeline (plus "seq"), and inside every StateUpdate
{ "recording": true,
  "current_step": 12345,            // execution point: steps since run start
  "total_steps": 98765,             // extent of the recording
  "checkpoints": [ { "id": 0, "step": 0 }, { "id": 1, "step": 10000 } ],
  "hits": [ { "step": 4242, "breakpoint_id": 1 } ] }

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
| `continue` | – | run forward to the next breakpoint, else to the end of the recording (`end_of_recording`) |
| `step` | – | one source line forward, into calls |
| `next` | – | one source line forward, over calls |
| `stepi` | – | one instruction forward |
| `finish` | – | run forward until the current function returns |
| `reverse_continue` | – | run backward to the previous breakpoint, else to the first recorded point (`start_of_history`) |
| `reverse_step` | – | one source line backward, into calls |
| `reverse_next` | – | one source line backward, over calls |
| `reverse_stepi` | – | one instruction backward |
| `break` | `file:line` or a function name | add a breakpoint; `file` is a display name from `/api/sources` |
| `delete` | breakpoint id | remove exactly that breakpoint |
| `seek` | step number | jump to that step of the recording |

A backend lists the verbs it implements in `Capabilities.verbs`. Any other verb
is answered with `501 unsupported` and never reaches the backend, and the UI
shows no control for it.

| Backend | Verbs |
|---|---|
| mock | all of the above |
| live (`chronos ui`) | all except `finish`. `next`/`reverse_next` currently behave like `step`/`reverse_step`, and `break` takes `file:line` only. |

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
| `out_of_range` | 409 | well-formed but outside the recording: seek past the end, stepping beyond either end, a line outside the file |
| `session_failed` | 409 | the session has failed; nothing can run |
| `superseded` | 409 | a `seek` was replaced by a newer `seek` before it ran |
| `too_large` | 413 | source file over 2 MiB |
| `internal` | 500 | the backend thread is gone |
| `unsupported` | 501 | the verb exists but this backend does not implement it |
| `busy` | 503 | too many requests are waiting (sent with `Retry-After: 1`) |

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
- The UI additionally keeps one seek in flight and remembers only the newest
  drag position. While dragging, the thumb follows the pointer; when the drag
  settles it shows `timeline.current_step` as acknowledged by the engine.

## What the UI shows

- `backend: "mock"` → a "MOCK DATA" badge next to the logo, always.
- `status: "failed"` → a red banner with `error`, a FAILED pill, empty panels,
  every control disabled. `initializing` → a "Starting the session..." banner.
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

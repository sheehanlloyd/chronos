# Chronos web UI ↔ server JSON contract

This is the interface between chronos-server (Track B) and chronos-core/record.
The server is built against the `DebugBackend` trait below; the UI is developed
against a `MockBackend` implementing the same trait, and the real backend is wired
in when M5/M6 land. Loopback only (127.0.0.1).

## Backend trait (Rust, in chronos-server)

```rust
/// Implemented by the real debugger (chronos-cli wires it) and by MockBackend.
/// All methods are synchronous from the server's point of view; the server owns
/// a single background thread that serializes access to the session.
pub trait DebugBackend: Send + 'static {
    fn state(&mut self) -> SessionState;
    fn source(&mut self, file: &str) -> Option<SourceFile>;
    fn stack(&mut self) -> Vec<Frame>;
    fn locals(&mut self, frame: usize) -> Vec<Variable>;
    fn registers(&mut self) -> Registers;
    fn timeline(&mut self) -> Timeline;
    /// Execute a command; returns the new state. Commands are the REPL verbs.
    fn command(&mut self, cmd: Command) -> Result<SessionState, String>;
}
```

## Wire types (serde JSON, snake_case fields)

```jsonc
// SessionState — pushed on the WebSocket after every stop, and returned by GET /api/state
{
  "status": "stopped" | "running" | "exited" | "recording" | "replaying",
  "exit_code": null | 0,
  "pc": "0xaaaaaaaa0760",           // hex string, current PC (virtual)
  "location": { "file": "loop_counter.c", "line": 14, "column": 5 } | null,
  "stop_reason": "breakpoint" | "step" | "signal" | "entry" | "exit" | "reverse",
  "breakpoints": [ { "id": 1, "file": "loop_counter.c", "line": 14, "addr": "0x...", "enabled": true, "hits": 3 } ]
}

// SourceFile — GET /api/source?file=<path>
{ "file": "loop_counter.c", "lines": ["#include <stdio.h>", "..."] }

// Frame — GET /api/stack → { "frames": [Frame] }
{ "index": 0, "pc": "0x...", "function": "recurse", "file": "recursion.c", "line": 9 }

// Variable — GET /api/locals?frame=0 → { "args": [Variable], "locals": [Variable] }
{ "name": "n", "type": "int", "value": "5",
  "children": [ /* same shape, for struct fields / array elements; absent for scalars */ ] }

// Registers — GET /api/registers
{ "gprs": [ { "name": "x0", "value": "0x0000000000000005" }, ... x0..x30 ],
  "sp": "0x...", "pc": "0x...", "pstate": { "raw": "0x60000000",
  "flags": { "n": false, "z": true, "c": true, "v": false } } }

// Timeline — GET /api/timeline, also embedded in WS pushes as "timeline"
{ "recording": true,
  "current_step": 12345,            // execution point: steps since run start (global ordinal)
  "total_steps": 98765,             // known extent of the recording (grows while recording)
  "checkpoints": [ { "id": 0, "step": 0 }, { "id": 1, "step": 10000 } ],
  "hits": [ { "step": 4242, "breakpoint_id": 1 } ] }
```

## Endpoints

- `GET  /`                    → embedded index.html (rust-embed)
- `GET  /api/state`           → SessionState
- `GET  /api/source?file=`    → SourceFile or 404
- `GET  /api/stack`           → { frames }
- `GET  /api/locals?frame=n`  → { args, locals }
- `GET  /api/registers`       → Registers
- `GET  /api/timeline`        → Timeline
- `POST /api/command`         → body `{ "cmd": string, "arg": string|null }`, returns SessionState.
   cmds: "continue", "step", "next", "stepi", "finish",
         "reverse_continue", "reverse_step", "reverse_next", "reverse_stepi",
         "break" (arg "file:line" or "func"), "delete" (arg breakpoint id),
         "seek" (arg step number — timeline scrub target)
- `WS   /api/ws`              → server pushes `{ "type": "state", "state": SessionState, "timeline": Timeline }`
   after every stop / seek; no client→server messages required (commands go over REST).

## Server behaviour

- Bind 127.0.0.1, `--port` or ephemeral; print `chronos ui listening on http://127.0.0.1:<port>` to stdout.
- Frontend: dependency-light vanilla HTML/CSS/JS in `ui/` (no npm build step), embedded
  via rust-embed from `ui/dist/`. `ui/dist` IS the source (hand-written, no bundler) so a
  fresh clone needs nothing. Views per SPEC §5 M7: source+gutter, stack, variables,
  registers, timeline scrubber (drag left = reverse seek).

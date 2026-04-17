//! HTTP + WebSocket API and embedded web UI for chronos (SPEC §5 M7).
//!
//! # Responsibility
//!
//! This crate turns any [`DebugBackend`] into a loopback-only web debugger
//! UI: REST endpoints for state/source/stack/locals/registers/timeline, a
//! `POST /api/command` endpoint for the REPL verbs, and a WebSocket that
//! pushes `{ "type": "state", ... }` after every stop or seek. The frontend
//! (hand-written vanilla HTML/CSS/JS in `ui/dist`, no build step) is embedded
//! with rust-embed so the release binary is self-contained. The JSON contract
//! lives in `docs/UI_API.md`; the serde image of it lives in [`types`].
//!
//! # Invariants
//!
//! - The server binds `127.0.0.1` only. There is no authentication; loopback
//!   binding is the security boundary and must never be widened here.
//! - The backend is owned by one dedicated thread; all access is serialized
//!   through it, so `DebugBackend` implementations never see concurrent calls.
//! - Every wire type matches `docs/UI_API.md` field-for-field; unit tests in
//!   [`types`] pin the exact JSON.
//!
//! The real debugger implements [`DebugBackend`] in chronos-cli (M5/M6);
//! until then [`mock::MockBackend`] provides a simulated recorded run of
//! `examples/loop_counter.c` so the UI is demoable end-to-end:
//!
//! ```bash
//! cargo run -p chronos-server --example mock_ui
//! ```

#![warn(missing_docs)]
#![forbid(unsafe_code)]

pub mod mock;
mod server;
pub mod types;

pub use server::Server;
pub use types::{
    Breakpoint, Checkpoint, Command, Frame, Gpr, LocalsResponse, Location, Pstate, PstateFlags,
    Registers, SessionState, SourceFile, StackResponse, Status, StopReason, Timeline, TimelineHit,
    Variable, WsPush,
};

/// Implemented by the real debugger (chronos-cli wires it) and by
/// [`mock::MockBackend`].
///
/// All methods are synchronous from the server's point of view; the server
/// owns a single background thread that serializes access to the session, so
/// implementations may freely hold non-`Sync` session state.
///
/// This matches the trait in `docs/UI_API.md` with one documented adjustment:
/// `locals` returns [`LocalsResponse`] (args and locals separated) instead of
/// a flat `Vec<Variable>`, because the wire format splits the two and
/// `Variable` carries no discriminator the server could split on.
pub trait DebugBackend: Send + 'static {
    /// Current session snapshot.
    fn state(&mut self) -> SessionState;
    /// Source text for `file`, or `None` if the session has no such file.
    fn source(&mut self, file: &str) -> Option<SourceFile>;
    /// Call stack at the current stop, innermost frame first.
    fn stack(&mut self) -> Vec<Frame>;
    /// Arguments and locals visible in stack frame `frame`.
    fn locals(&mut self, frame: usize) -> LocalsResponse;
    /// Full register file at the current stop.
    fn registers(&mut self) -> Registers;
    /// Recording timeline (current/total steps, checkpoints, hits).
    fn timeline(&mut self) -> Timeline;
    /// Execute a command; returns the new state. Commands are the REPL verbs
    /// (see [`Command`]). `Err` carries a user-presentable message and maps
    /// to HTTP 400.
    fn command(&mut self, cmd: Command) -> Result<SessionState, String>;
}

/// Errors from binding or running the UI server.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// Could not bind the requested loopback port.
    #[error("failed to bind 127.0.0.1:{port}: {source}")]
    Bind {
        /// The port that was requested (0 = ephemeral).
        port: u16,
        /// The underlying bind error.
        source: std::io::Error,
    },
    /// Could not spawn the backend thread.
    #[error("failed to spawn backend thread: {0}")]
    BackendThread(#[source] std::io::Error),
    /// Failed to build the tokio runtime.
    #[error("failed to build tokio runtime: {0}")]
    Runtime(#[source] std::io::Error),
    /// I/O error while serving.
    #[error("server i/o error: {0}")]
    Io(#[source] std::io::Error),
}

/// Run the UI server on `127.0.0.1:<port>` (ephemeral when `port` is `None`),
/// blocking the calling thread until the process exits.
///
/// Owns its tokio runtime so callers (chronos-cli) need no async plumbing.
/// Prints `chronos ui listening on http://127.0.0.1:<port>` to stdout once
/// bound, per SPEC §5 M7.
pub fn serve(backend: impl DebugBackend, port: Option<u16>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(ServerError::Runtime)?;
    runtime.block_on(async move {
        let server = Server::bind(backend, port).await?;
        println!("chronos ui listening on http://{}", server.local_addr());
        server.serve().await?;
        Ok(())
    })
}

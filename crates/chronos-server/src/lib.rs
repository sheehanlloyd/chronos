//! HTTP + WebSocket API and embedded web UI for chronos (SPEC §5 M7).
//!
//! # Responsibility
//!
//! This crate turns any [`DebugBackend`] into a loopback-only web debugger
//! UI: REST endpoints for state/sources/stack/locals/registers/timeline, a
//! `POST /api/command` endpoint for the debugger verbs, and a WebSocket that
//! pushes `{ "type": "state", ... }` whenever the session state changes. The
//! frontend (hand-written vanilla HTML/CSS/JS in `ui/dist`, no build step) is
//! embedded with rust-embed so the release binary is self-contained. The JSON
//! contract lives in `docs/UI_API.md`; the serde image of it lives in
//! [`types`].
//!
//! # Invariants
//!
//! - The server binds `127.0.0.1` only, and there is no option to widen it.
//! - Every `/api/*` request must carry this launch's session token, name the
//!   server by its loopback address in `Host`, and, if it has an `Origin`,
//!   come from the server's own page. See the `auth` module.
//! - Source files are addressed by opaque id, never by path. A backend can
//!   only hand out files admitted by a [`sources::SourceSet`].
//! - The backend is owned by one dedicated thread; all access is serialized
//!   through a bounded queue, so `DebugBackend` implementations never see
//!   concurrent calls and a slow backend cannot build an unbounded backlog.
//! - Every wire type matches `docs/UI_API.md` field-for-field; unit tests in
//!   [`types`] pin the exact JSON.
//!
//! The real debugger implements [`DebugBackend`] in chronos-cli;
//! [`mock::MockBackend`] provides a simulated recorded run of
//! `examples/loop_counter.c` so the UI can be worked on without a target:
//!
//! ```bash
//! cargo run -p chronos-server --example mock_ui
//! ```

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod auth;
pub mod mock;
mod server;
pub mod sources;
pub mod types;

pub use auth::TOKEN_HEADER;
pub use server::{Backlog, Server, ServerConfig, DEFAULT_QUEUE_CAPACITY};
pub use sources::{SourceSet, MAX_SOURCE_BYTES};
pub use types::{
    BackendKind, BreakTarget, Breakpoint, Capabilities, Checkpoint, Command, CommandError,
    CommandRequest, ErrorBody, ErrorCode, Frame, Gpr, LocalsResponse, Location, Pstate,
    PstateFlags, Registers, SessionState, SourceEntry, SourceError, SourceFile, SourcesResponse,
    StackResponse, Stamped, StateUpdate, Status, StopReason, Timeline, TimelineHit, Variable, Verb,
    WsPush,
};

/// Implemented by the real debugger (chronos-cli wires it) and by
/// [`mock::MockBackend`].
///
/// Every method except [`DebugBackend::capabilities`] is called on the
/// server's single backend thread, one call at a time, so implementations
/// may hold non-`Sync` session state (such as a ptrace session, which must
/// stay on one thread).
pub trait DebugBackend: Send + 'static {
    /// What this backend is and which verbs it implements. Called once,
    /// before the backend is moved to its thread, so it must not touch the
    /// debug session. The server answers any verb missing from the list with
    /// `unsupported` without calling [`DebugBackend::command`].
    fn capabilities(&self) -> Capabilities;

    /// Current session snapshot. Must tell the truth about failure: a
    /// session that could not start or has broken reports
    /// [`Status::Failed`] with the reason in `error`.
    fn state(&mut self) -> SessionState;

    /// The source files that belong to this session and may be read.
    fn sources(&mut self) -> Vec<SourceEntry>;

    /// Source text for one of the ids returned by [`DebugBackend::sources`].
    /// The id is client-supplied and untrusted: anything that is not exactly
    /// one of those ids must return [`SourceError::NotFound`] and must never
    /// be treated as a path. Use [`sources::SourceSet`].
    fn source(&mut self, id: &str) -> Result<SourceFile, SourceError>;

    /// Call stack at the current stop, innermost frame first.
    fn stack(&mut self) -> Vec<Frame>;

    /// Arguments and locals visible in stack frame `frame`.
    fn locals(&mut self, frame: usize) -> LocalsResponse;

    /// Full register file at the current stop.
    fn registers(&mut self) -> Registers;

    /// Recording timeline (current/total steps, checkpoints, hits).
    fn timeline(&mut self) -> Timeline;

    /// Execute a command and return the new state. The server has already
    /// checked the verb against [`DebugBackend::capabilities`] and validated
    /// the argument's syntax. On failure return a [`CommandError`] with the
    /// code that fits: `out_of_range`, `unknown_breakpoint`,
    /// `invalid_argument`, `unsupported` or `session_failed`.
    fn command(&mut self, cmd: Command) -> Result<SessionState, CommandError>;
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
    /// The listener ended up on a non-loopback address. This cannot happen
    /// unless the bind address is changed; it is checked so that it cannot
    /// happen quietly.
    #[error("refusing to serve on non-loopback address {0}")]
    NotLoopback(std::net::SocketAddr),
    /// Could not create the session token.
    #[error("failed to create a session token: {0}")]
    Token(String),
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
/// Once bound, prints `chronos ui listening on <url>` to stdout, where the
/// URL includes this launch's session token; that URL is the only way in.
pub fn serve(backend: impl DebugBackend, port: Option<u16>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(ServerError::Runtime)?;
    runtime.block_on(async move {
        let server = Server::bind(backend, port).await?;
        println!("chronos ui listening on {}", server.url());
        server.serve().await?;
        Ok(())
    })
}

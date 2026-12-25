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

/// Asks a backend to give up the long operation it is running (see
/// [`DebugBackend::interrupt`]). May be called from any thread, at any time,
/// any number of times.
pub type Interrupt = std::sync::Arc<dyn Fn() + Send + Sync>;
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
/// [`DebugBackend::capabilities`], [`DebugBackend::startup`] and
/// [`DebugBackend::interrupt`] are called once, before the backend is moved
/// to its thread. Every other method is called on the server's single
/// backend thread, one call at a time, so implementations may hold
/// non-`Sync` session state (such as a ptrace session, which must stay on
/// one thread). The backend is also dropped on that thread.
pub trait DebugBackend: Send + 'static {
    /// What this backend is and which verbs it implements. Called once,
    /// before the backend is moved to its thread, so it must not touch the
    /// debug session. The server answers any verb missing from the list with
    /// `unsupported` without calling [`DebugBackend::command`].
    fn capabilities(&self) -> Capabilities;

    /// Whether [`DebugBackend::start`] has slow work to do. When true the
    /// server reports the session as [`Status::Initializing`] until `start`
    /// returns, and then announces the first real state with `seq` 1.
    fn startup(&self) -> bool {
        false
    }

    /// One-time set-up that has to happen on the backend thread (a live
    /// session records its target here, because the processes it traces are
    /// tied to the thread that started them). Called once, before any other
    /// method below, and only if [`DebugBackend::startup`] is true. It
    /// cannot fail: a backend that could not start reports
    /// [`Status::Failed`] from [`DebugBackend::state`] afterwards.
    fn start(&mut self) {}

    /// A way to interrupt the long operation the backend is running, if it
    /// has one. The server uses it for two things: to stop a `seek` that a
    /// newer `seek` has replaced (the backend must then answer that seek
    /// with the `superseded` error and stay where it was), and to stop
    /// whatever is running when the server shuts down.
    fn interrupt(&self) -> Option<Interrupt> {
        None
    }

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

    /// Call stack at the current stop, innermost frame first. Empty when
    /// there is no process to read.
    fn stack(&mut self) -> Vec<Frame>;

    /// Arguments and locals visible in stack frame `frame`, or
    /// [`LocalsResponse::unavailable`] when there is no such frame or no
    /// process to read.
    fn locals(&mut self, frame: usize) -> LocalsResponse;

    /// Full register file at the current stop, or
    /// [`Registers::unavailable`] when there is no process to read. Never
    /// made-up values.
    fn registers(&mut self) -> Registers;

    /// Recording timeline (current/total steps, checkpoints, hits).
    fn timeline(&mut self) -> Timeline;

    /// Execute a command and return the new state. The server has already
    /// checked the verb against [`DebugBackend::capabilities`] and validated
    /// the argument's syntax. On failure return a [`CommandError`] with the
    /// code that fits: `out_of_range`, `unknown_breakpoint`,
    /// `invalid_argument`, `unsupported`, `no_live_state`, `superseded`,
    /// `engine_error` or `session_failed`.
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
/// blocking the calling thread until the process is told to stop with
/// SIGINT (Ctrl-C), SIGTERM or SIGHUP.
///
/// Owns its tokio runtime so callers (chronos-cli) need no async plumbing.
/// Once bound, prints `chronos ui listening on <url>` to stdout, where the
/// URL includes this launch's session token; that URL is the only way in.
///
/// On a stop signal the backend's running operation is interrupted, the
/// backend is dropped on its own thread (a live session kills and reaps
/// every process it holds there), and this returns `Ok`. Nothing is left
/// running behind it.
pub fn serve(backend: impl DebugBackend, port: Option<u16>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(ServerError::Runtime)?;
    let result = runtime.block_on(async move {
        let server = Server::bind(backend, port).await?;
        println!("chronos ui listening on {}", server.url());
        server.serve_until(stop_signal()).await?;
        Ok(())
    });
    // Connections that are still open (a browser's WebSocket) must not keep
    // the process alive once the session is gone.
    runtime.shutdown_background();
    result
}

/// Completes when the process receives SIGINT, SIGTERM or SIGHUP. If the
/// handlers cannot be installed it never completes, and the default action
/// of those signals applies as before.
async fn stop_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        tracing::warn!("could not install signal handlers");
        return std::future::pending().await;
    };
    let name = tokio::select! {
        _ = int.recv() => "SIGINT",
        _ = term.recv() => "SIGTERM",
        _ = hup.recv() => "SIGHUP",
    };
    eprintln!("chronos ui: {name} received, shutting down");
}

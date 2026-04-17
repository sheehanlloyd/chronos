//! HTTP + WebSocket server plumbing.
//!
//! The backend is `&mut`-only and possibly slow (it may drive a live ptrace
//! session), so the server never touches it from async context. Instead a
//! single dedicated OS thread owns the backend and serializes access
//! (`docs/UI_API.md`: "the server owns a single background thread that
//! serializes access to the session"). Handlers talk to that thread over an
//! mpsc channel and get replies over oneshot channels. After every
//! successfully executed command the thread broadcasts a pre-serialized
//! [`WsPush`] to all connected WebSocket clients.

use std::net::{Ipv4Addr, SocketAddr};
use std::thread;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::types::{
    Command, LocalsResponse, Registers, SessionState, SourceFile, StackResponse, Timeline, WsPush,
};
use crate::{DebugBackend, ServerError};

/// Embedded UI assets. `ui/dist` is the hand-written source of the frontend
/// (no build step); rust-embed inlines it in release builds and reads it from
/// disk in debug builds.
#[derive(rust_embed::RustEmbed)]
#[folder = "../../ui/dist"]
struct Assets;

/// One request from an HTTP handler to the backend thread.
enum Request {
    State(oneshot::Sender<SessionState>),
    Source(String, oneshot::Sender<Option<SourceFile>>),
    Stack(oneshot::Sender<StackResponse>),
    Locals(usize, oneshot::Sender<LocalsResponse>),
    Registers(oneshot::Sender<Registers>),
    Timeline(oneshot::Sender<Timeline>),
    Command(Command, oneshot::Sender<Result<SessionState, String>>),
}

/// Shared handle the handlers clone: request channel plus the WS broadcast.
#[derive(Clone)]
struct AppState {
    requests: mpsc::UnboundedSender<Request>,
    pushes: broadcast::Sender<String>,
}

impl AppState {
    /// Send one request to the backend thread and await the reply.
    async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> Request,
    ) -> Result<T, ApiError> {
        let (tx, rx) = oneshot::channel();
        self.requests
            .send(make(tx))
            .map_err(|_| ApiError::BackendGone)?;
        rx.await.map_err(|_| ApiError::BackendGone)
    }
}

/// Errors a handler can produce, mapped onto HTTP responses.
enum ApiError {
    /// The backend thread has terminated; nothing can be served.
    BackendGone,
    /// The backend rejected a command (user-level error, HTTP 400).
    Command(String),
    /// The requested resource does not exist (HTTP 404).
    NotFound,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, msg) = match self {
            ApiError::BackendGone => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "debug backend is no longer running".to_owned(),
            ),
            ApiError::Command(msg) => (StatusCode::BAD_REQUEST, msg),
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not found".to_owned()),
        };
        (code, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

/// The backend thread: owns the backend, applies requests in order, and
/// broadcasts a state push after every successful command.
fn backend_thread<B: DebugBackend>(
    mut backend: B,
    mut rx: mpsc::UnboundedReceiver<Request>,
    pushes: broadcast::Sender<String>,
) {
    while let Some(req) = rx.blocking_recv() {
        match req {
            Request::State(tx) => drop(tx.send(backend.state())),
            Request::Source(file, tx) => drop(tx.send(backend.source(&file))),
            Request::Stack(tx) => drop(tx.send(StackResponse {
                frames: backend.stack(),
            })),
            Request::Locals(frame, tx) => drop(tx.send(backend.locals(frame))),
            Request::Registers(tx) => drop(tx.send(backend.registers())),
            Request::Timeline(tx) => drop(tx.send(backend.timeline())),
            Request::Command(cmd, tx) => {
                let verb = cmd.cmd.clone();
                let result = backend.command(cmd);
                if let Ok(state) = &result {
                    broadcast_push(&pushes, state.clone(), backend.timeline(), &verb);
                }
                drop(tx.send(result));
            }
        }
    }
    tracing::debug!("backend thread exiting: all request senders dropped");
}

/// Serialize and fan out one WS push; failures only mean "no clients".
fn broadcast_push(
    pushes: &broadcast::Sender<String>,
    state: SessionState,
    timeline: Timeline,
    verb: &str,
) {
    let push = WsPush::State { state, timeline };
    match serde_json::to_string(&push) {
        Ok(json) => {
            let receivers = pushes.send(json).unwrap_or(0);
            tracing::debug!(verb, receivers, "broadcast state push");
        }
        Err(err) => tracing::error!(%err, "failed to serialize WsPush"),
    }
}

// ---------------------------------------------------------------- handlers

async fn get_state(State(app): State<AppState>) -> Result<Json<SessionState>, ApiError> {
    app.ask(Request::State).await.map(Json)
}

#[derive(Deserialize)]
struct SourceQuery {
    file: String,
}

async fn get_source(
    State(app): State<AppState>,
    Query(q): Query<SourceQuery>,
) -> Result<Json<SourceFile>, ApiError> {
    app.ask(|tx| Request::Source(q.file, tx))
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound)
}

async fn get_stack(State(app): State<AppState>) -> Result<Json<StackResponse>, ApiError> {
    app.ask(Request::Stack).await.map(Json)
}

#[derive(Deserialize)]
struct LocalsQuery {
    #[serde(default)]
    frame: usize,
}

async fn get_locals(
    State(app): State<AppState>,
    Query(q): Query<LocalsQuery>,
) -> Result<Json<LocalsResponse>, ApiError> {
    app.ask(|tx| Request::Locals(q.frame, tx)).await.map(Json)
}

async fn get_registers(State(app): State<AppState>) -> Result<Json<Registers>, ApiError> {
    app.ask(Request::Registers).await.map(Json)
}

async fn get_timeline(State(app): State<AppState>) -> Result<Json<Timeline>, ApiError> {
    app.ask(Request::Timeline).await.map(Json)
}

async fn post_command(
    State(app): State<AppState>,
    Json(cmd): Json<Command>,
) -> Result<Json<SessionState>, ApiError> {
    app.ask(|tx| Request::Command(cmd, tx))
        .await?
        .map(Json)
        .map_err(ApiError::Command)
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(app): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| ws_client(socket, app))
}

/// Per-client WebSocket task: send an initial push, then forward broadcasts
/// until the client goes away. Incoming messages are drained only to detect
/// close (the contract requires no client->server messages).
async fn ws_client(mut socket: WebSocket, app: AppState) {
    let mut pushes = app.pushes.subscribe();
    if let Some(initial) = initial_push(&app).await {
        if socket.send(Message::Text(initial.into())).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            push = pushes.recv() => match push {
                Ok(json) => {
                    if socket.send(Message::Text(json.into())).await.is_err() {
                        return;
                    }
                }
                // Slow client missed pushes; skip ahead. The next push carries
                // full state, so nothing is permanently lost.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!(missed = n, "ws client lagged behind state pushes");
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {} // ignored per contract
            },
        }
    }
}

/// Build the initial `{"type":"state",...}` message for a new WS client.
async fn initial_push(app: &AppState) -> Option<String> {
    let state = app.ask(Request::State).await.ok()?;
    let timeline = app.ask(Request::Timeline).await.ok()?;
    serde_json::to_string(&WsPush::State { state, timeline }).ok()
}

// ------------------------------------------------------------ static files

/// Serve `/` and any other non-`/api` path from the embedded `ui/dist`.
async fn static_asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    match Assets::get(path) {
        Some(file) => (
            [(header::CONTENT_TYPE, content_type(path))],
            file.data.into_owned(),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Minimal extension -> MIME mapping for the handful of embedded asset types
/// (avoids a mime-guess dependency).
fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

// ----------------------------------------------------------------- server

/// A bound, ready-to-run UI server. Splitting bind from serve lets callers
/// (and tests) learn the ephemeral port before the server starts accepting.
pub struct Server {
    listener: tokio::net::TcpListener,
    router: Router,
    addr: SocketAddr,
}

impl Server {
    /// Spawn the backend thread, build the router, and bind
    /// `127.0.0.1:<port>` (ephemeral when `port` is `None`).
    pub async fn bind<B: DebugBackend>(backend: B, port: Option<u16>) -> Result<Self, ServerError> {
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let (push_tx, _) = broadcast::channel(64);
        let pushes = push_tx.clone();
        thread::Builder::new()
            .name("chronos-backend".to_owned())
            .spawn(move || backend_thread(backend, req_rx, pushes))
            .map_err(ServerError::BackendThread)?;

        let app = AppState {
            requests: req_tx,
            pushes: push_tx,
        };
        let router = Router::new()
            .route("/api/state", get(get_state))
            .route("/api/source", get(get_source))
            .route("/api/stack", get(get_stack))
            .route("/api/locals", get(get_locals))
            .route("/api/registers", get(get_registers))
            .route("/api/timeline", get(get_timeline))
            .route("/api/command", post(post_command))
            .route("/api/ws", get(ws_upgrade))
            .fallback(static_asset)
            .with_state(app);

        let want = port.unwrap_or(0);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, want))
            .await
            .map_err(|source| ServerError::Bind { port: want, source })?;
        let addr = listener.local_addr().map_err(ServerError::Io)?;
        Ok(Self {
            listener,
            router,
            addr,
        })
    }

    /// The bound address (`127.0.0.1:<port>`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Run the server until the process exits or the runtime is dropped.
    pub async fn serve(self) -> Result<(), ServerError> {
        axum::serve(self.listener, self.router)
            .await
            .map_err(ServerError::Io)
    }
}

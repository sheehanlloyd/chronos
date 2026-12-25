//! HTTP + WebSocket server plumbing.
//!
//! The backend is `&mut`-only and possibly slow (it may drive a live ptrace
//! session), so the server never touches it from async context. Instead a
//! single dedicated OS thread owns the backend and serializes access.
//! Handlers hand requests to that thread through a bounded queue and get
//! replies over oneshot channels.
//!
//! # Request queue
//!
//! - The queue holds at most `queue_capacity` waiting requests. When it is
//!   full a request is refused straight away with the `busy` error (HTTP
//!   503); a refused request always gets an answer
//!   (see the backlog test in `tests/http_api.rs`).
//! - Scrubbing is coalesced: when a `seek` reaches the front of the queue
//!   and a newer `seek` is already waiting behind it (with no other command
//!   in between), the older one is answered with the `superseded` error
//!   instead of being run. Only the latest scrub position costs a replay.
//! - A `seek` that is already running when a newer one arrives (again with
//!   no other command in between) is interrupted through the backend's
//!   [`Interrupt`], if it has one. The backend answers it `superseded` and
//!   stays at its previous position.
//!
//! # Start-up
//!
//! A backend whose [`DebugBackend::startup`] is true does its slow set-up in
//! [`DebugBackend::start`], on the backend thread. Until that returns the
//! handlers answer by themselves: state and timeline say `initializing`,
//! everything else that needs the session is refused with `busy`. When it
//! returns, `seq` becomes 1 and the real state is pushed.
//!
//! # Sequence numbers
//!
//! The backend thread keeps a counter, `seq`, that grows by one whenever the
//! session state changes. Every command response, WebSocket push and read
//! response carries the `seq` it belongs to, so a client can discard anything
//! older than what it already shows.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Query, Request as HttpRequest, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::sync::{broadcast, oneshot};

use crate::auth::Access;
use crate::types::{
    Capabilities, Command, CommandError, CommandRequest, ErrorBody, ErrorCode, LocalsResponse,
    Registers, SessionState, SourceError, SourceFile, SourcesResponse, StackResponse, Stamped,
    StateUpdate, Status, Timeline, Verb, WsPush,
};
use crate::{DebugBackend, Interrupt, ServerError};

/// The only address the server ever binds. There is deliberately no option
/// to change it.
pub(crate) const BIND_ADDR: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// Default number of requests that may wait for the backend thread.
pub const DEFAULT_QUEUE_CAPACITY: usize = 64;

/// Longest `request_id` a client may send.
const MAX_REQUEST_ID_LEN: usize = 128;

/// Largest request body accepted (commands are tiny).
const MAX_BODY_BYTES: usize = 16 * 1024;

/// Embedded UI assets. `ui/dist` is the hand-written source of the frontend
/// (no build step); rust-embed inlines it in release builds and reads it from
/// disk in debug builds.
#[derive(rust_embed::RustEmbed)]
#[folder = "../../ui/dist"]
struct Assets;

/// Settings for [`Server::bind_with`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Loopback port to bind; `None` picks a free one.
    pub port: Option<u16>,
    /// How many requests may wait for the backend before new ones are
    /// refused with `busy`. Values below 1 are treated as 1.
    pub queue_capacity: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: None,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
        }
    }
}

// ------------------------------------------------------------------ queue

type Reply<T> = oneshot::Sender<T>;

/// One request from an HTTP handler to the backend thread.
enum Request {
    Snapshot(Reply<StateUpdate>),
    State(Reply<Stamped<SessionState>>),
    Sources(Reply<SourcesResponse>),
    Source(String, Reply<Result<SourceFile, SourceError>>),
    Stack(Reply<Stamped<StackResponse>>),
    Locals(usize, Reply<Stamped<LocalsResponse>>),
    Registers(Reply<Stamped<Registers>>),
    Timeline(Reply<Stamped<Timeline>>),
    Command {
        cmd: Command,
        request_id: Option<String>,
        reply: Reply<Result<StateUpdate, CommandError>>,
    },
}

/// Why a request could not be queued.
#[derive(Debug, PartialEq, Eq)]
enum PushError {
    /// The queue is at capacity.
    Full,
    /// The backend thread is gone.
    Closed,
}

struct QueueInner {
    items: VecDeque<Request>,
    closed: bool,
    /// A `seek` has been handed to the backend thread and is not finished.
    seek_running: bool,
}

/// Bounded FIFO between the async handlers and the backend thread.
struct Queue {
    inner: Mutex<QueueInner>,
    ready: Condvar,
    capacity: usize,
    /// Stops the backend's current long operation, if the backend can.
    interrupt: Option<Interrupt>,
}

impl Queue {
    #[cfg(test)]
    fn new(capacity: usize) -> Self {
        Self::with_interrupt(capacity, None)
    }

    fn with_interrupt(capacity: usize, interrupt: Option<Interrupt>) -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                items: VecDeque::new(),
                closed: false,
                seek_running: false,
            }),
            ready: Condvar::new(),
            capacity: capacity.max(1),
            interrupt,
        }
    }

    /// The lock is only ever held for queue bookkeeping, never while the
    /// backend runs, so a poisoned lock still guards consistent data.
    fn lock(&self) -> MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a request, or say why not. Never blocks.
    fn push(&self, req: Request) -> Result<(), PushError> {
        let mut inner = self.lock();
        if inner.closed {
            return Err(PushError::Closed);
        }
        if inner.items.len() >= self.capacity {
            return Err(PushError::Full);
        }
        // A newer seek makes the one that is running pointless, unless some
        // other command is queued between them and depends on where it ends.
        let supersedes_running = inner.seek_running
            && is_seek(&req)
            && !inner.items.iter().any(is_command)
            && self.interrupt.is_some();
        inner.items.push_back(req);
        if supersedes_running {
            // Still under the lock, so the running seek cannot be marked
            // finished (and another command started) before this lands.
            if let Some(interrupt) = &self.interrupt {
                interrupt();
            }
        }
        drop(inner);
        self.ready.notify_one();
        Ok(())
    }

    /// The backend thread finished the command it was given.
    fn command_done(&self) {
        self.lock().seek_running = false;
    }

    /// Take the next request to run, blocking while the queue is empty.
    /// Returns `None` once the queue is closed and drained. A `seek` that a
    /// newer queued `seek` makes pointless is answered here and skipped.
    fn pop(&self) -> Option<Request> {
        let mut inner = self.lock();
        loop {
            while inner.items.is_empty() {
                if inner.closed {
                    return None;
                }
                inner = self.ready.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            let req = inner.items.pop_front()?;
            match req {
                Request::Command {
                    cmd: Command::Seek(step),
                    reply,
                    ..
                } if newer_seek_waiting(&inner.items) => {
                    let _ = reply.send(Err(CommandError::new(
                        ErrorCode::Superseded,
                        format!("seek to step {step} was replaced by a newer seek"),
                    )));
                }
                other => {
                    inner.seek_running = is_seek(&other);
                    return Some(other);
                }
            }
        }
    }

    /// Stop accepting requests and drop the waiting ones (their handlers see
    /// the reply channel close).
    fn close(&self) {
        let mut inner = self.lock();
        inner.closed = true;
        inner.items.clear();
        drop(inner);
        self.ready.notify_all();
    }
}

fn is_command(req: &Request) -> bool {
    matches!(req, Request::Command { .. })
}

fn is_seek(req: &Request) -> bool {
    matches!(
        req,
        Request::Command {
            cmd: Command::Seek(_),
            ..
        }
    )
}

/// Whether a `seek` is waiting with no other command ahead of it. Reads may
/// sit in between: they are answered with the `seq` of whatever state they
/// actually observe, so skipping a seek never makes them lie.
fn newer_seek_waiting(items: &VecDeque<Request>) -> bool {
    for item in items {
        match item {
            Request::Command {
                cmd: Command::Seek(_),
                ..
            } => return true,
            Request::Command { .. } => return false,
            _ => {}
        }
    }
    false
}

/// Closes the queue when dropped. One lives in the handlers' shared state
/// (so the backend thread stops when the server goes away) and one on the
/// backend thread (so handlers fail fast if the backend panics).
struct CloseOnDrop(Arc<Queue>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

// ----------------------------------------------------------------- errors

/// An error response: a structured error plus the request id to echo.
#[derive(Debug)]
struct ApiError {
    error: CommandError,
    request_id: Option<String>,
}

impl ApiError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: CommandError::new(code, message),
            request_id: None,
        }
    }

    fn with_request_id(mut self, request_id: Option<String>) -> Self {
        self.request_id = request_id;
        self
    }

    fn busy() -> Self {
        Self::new(
            ErrorCode::Busy,
            "too many requests are waiting for the debugger; try again shortly",
        )
    }

    fn starting() -> Self {
        Self::new(
            ErrorCode::Busy,
            "the session is still starting; try again shortly",
        )
    }

    fn backend_gone() -> Self {
        Self::new(ErrorCode::Internal, "debug backend is no longer running")
    }
}

impl From<CommandError> for ApiError {
    fn from(error: CommandError) -> Self {
        Self {
            error,
            request_id: None,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = self.error.code;
        let status =
            StatusCode::from_u16(code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = Json(ErrorBody {
            error: self.error,
            request_id: self.request_id,
        });
        let mut response = (status, body).into_response();
        if code == ErrorCode::Busy {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}

// ------------------------------------------------------------ shared state

/// Shared handle the handlers clone.
#[derive(Clone)]
struct AppState {
    queue: Arc<Queue>,
    /// Keeps the queue open for as long as any handler state exists.
    _closer: Arc<CloseOnDrop>,
    pushes: broadcast::Sender<String>,
    access: Arc<Access>,
    capabilities: Arc<Capabilities>,
    /// True while the backend thread is inside [`DebugBackend::start`].
    starting: Arc<AtomicBool>,
}

/// What a session that is still starting looks like. It has `seq` 0.
fn initializing_update() -> StateUpdate {
    StateUpdate {
        seq: 0,
        request_id: None,
        state: SessionState {
            status: Status::Initializing,
            exit_code: None,
            error: None,
            pc: String::new(),
            location: None,
            stop_reason: None,
            breakpoints: Vec::new(),
        },
        timeline: Timeline::none(),
    }
}

impl AppState {
    fn is_starting(&self) -> bool {
        self.starting.load(Ordering::SeqCst)
    }

    /// Queue one request for the backend thread and await the reply. While
    /// the session is starting the backend thread is busy recording, so the
    /// request is refused instead of being left to wait.
    async fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Request) -> Result<T, ApiError> {
        if self.is_starting() {
            return Err(ApiError::starting());
        }
        let (tx, rx) = oneshot::channel();
        match self.queue.push(make(tx)) {
            Ok(()) => {}
            Err(PushError::Full) => return Err(ApiError::busy()),
            Err(PushError::Closed) => return Err(ApiError::backend_gone()),
        }
        rx.await.map_err(|_| ApiError::backend_gone())
    }
}

// --------------------------------------------------------- backend thread

/// The backend thread: owns the backend, applies requests in order, stamps
/// answers with `seq`, and broadcasts a push whenever the state changes.
fn backend_thread<B: DebugBackend>(
    mut backend: B,
    queue: Arc<Queue>,
    pushes: broadcast::Sender<String>,
    starting: Arc<AtomicBool>,
) {
    let _close_on_exit = CloseOnDrop(Arc::clone(&queue));
    let mut seq: u64 = 0;
    // The last state that was pushed, to tell whether a failed command
    // nevertheless changed something (e.g. the session broke).
    let mut last_pushed: Option<(SessionState, Timeline)> = None;

    if starting.load(Ordering::SeqCst) {
        backend.start();
        seq = 1;
        let update = StateUpdate {
            seq,
            request_id: None,
            state: backend.state(),
            timeline: backend.timeline(),
        };
        last_pushed = Some((update.state.clone(), update.timeline.clone()));
        // Clear the flag before pushing: a client that connects in between
        // then reads the real state from the queue instead of missing it.
        starting.store(false, Ordering::SeqCst);
        broadcast_push(&pushes, &update, None);
    }

    while let Some(req) = queue.pop() {
        match req {
            Request::Snapshot(tx) => {
                if !tx.is_closed() {
                    let _ = tx.send(StateUpdate {
                        seq,
                        request_id: None,
                        state: backend.state(),
                        timeline: backend.timeline(),
                    });
                }
            }
            Request::State(tx) => {
                if !tx.is_closed() {
                    let body = backend.state();
                    let _ = tx.send(Stamped { seq, body });
                }
            }
            Request::Sources(tx) => {
                if !tx.is_closed() {
                    let _ = tx.send(SourcesResponse {
                        sources: backend.sources(),
                    });
                }
            }
            Request::Source(id, tx) => {
                if !tx.is_closed() {
                    let _ = tx.send(backend.source(&id));
                }
            }
            Request::Stack(tx) => {
                if !tx.is_closed() {
                    let body = StackResponse {
                        frames: backend.stack(),
                    };
                    let _ = tx.send(Stamped { seq, body });
                }
            }
            Request::Locals(frame, tx) => {
                if !tx.is_closed() {
                    let body = backend.locals(frame);
                    let _ = tx.send(Stamped { seq, body });
                }
            }
            Request::Registers(tx) => {
                if !tx.is_closed() {
                    let body = backend.registers();
                    let _ = tx.send(Stamped { seq, body });
                }
            }
            Request::Timeline(tx) => {
                if !tx.is_closed() {
                    let body = backend.timeline();
                    let _ = tx.send(Stamped { seq, body });
                }
            }
            Request::Command {
                cmd,
                request_id,
                reply,
            } => {
                let verb = cmd.verb();
                let result = backend.command(cmd);
                queue.command_done();
                let state = match &result {
                    Ok(state) => state.clone(),
                    Err(_) => backend.state(),
                };
                let now = (state, backend.timeline());
                // A failed command is only announced if it changed something
                // (or if nothing was announced yet to compare against).
                let changed = result.is_ok() || last_pushed.as_ref() != Some(&now);
                if changed {
                    seq += 1;
                    let update = StateUpdate {
                        seq,
                        request_id,
                        state: now.0.clone(),
                        timeline: now.1.clone(),
                    };
                    broadcast_push(&pushes, &update, Some(verb));
                    last_pushed = Some(now);
                    let _ = reply.send(result.map(|_| update));
                } else if let Err(err) = result {
                    let _ = reply.send(Err(err));
                }
            }
        }
    }
    tracing::debug!("backend thread exiting: request queue closed");
}

/// Serialize and fan out one WS push; failures only mean "no clients".
fn broadcast_push(pushes: &broadcast::Sender<String>, update: &StateUpdate, verb: Option<Verb>) {
    match serde_json::to_string(&WsPush::State(update.clone())) {
        Ok(json) => {
            let receivers = pushes.send(json).unwrap_or(0);
            tracing::debug!(
                verb = verb.map_or("start", Verb::as_str),
                seq = update.seq,
                receivers,
                "broadcast state push"
            );
        }
        Err(err) => tracing::error!(%err, "failed to serialize state push"),
    }
}

// ------------------------------------------------------------- access gate

/// Runs before every route. Checks `Host` on everything; on `/api/*` also
/// checks `Origin` and the session token. Adds the security headers to
/// whatever response comes back.
async fn gate(State(app): State<AppState>, req: HttpRequest, next: Next) -> Response {
    let path = req.uri().path();
    let is_api = path == "/api" || path.starts_with("/api/");
    let mut checked = app.access.check_host(req.headers());
    if checked.is_ok() && is_api {
        // Browsers cannot set headers on a WebSocket handshake, so that one
        // route may carry the token in its query string instead.
        let query = if path == "/api/ws" {
            req.uri().query()
        } else {
            None
        };
        checked = app
            .access
            .check_origin(req.headers())
            .and_then(|()| app.access.check_token(req.headers(), query));
    }
    let mut response = match checked {
        Ok(()) => next.run(req).await,
        Err(denied) => ApiError::from(denied).into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    if let Ok(csp) = HeaderValue::from_str(&app.access.content_security_policy()) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    response
}

// ---------------------------------------------------------------- handlers

type Params = Result<Query<HashMap<String, String>>, QueryRejection>;

fn params(q: Params) -> Result<HashMap<String, String>, ApiError> {
    q.map(|Query(map)| map)
        .map_err(|_| ApiError::new(ErrorCode::BadRequest, "malformed query string"))
}

async fn get_capabilities(State(app): State<AppState>) -> Json<Capabilities> {
    Json((*app.capabilities).clone())
}

async fn get_state(State(app): State<AppState>) -> Result<Json<Stamped<SessionState>>, ApiError> {
    if app.is_starting() {
        let update = initializing_update();
        return Ok(Json(Stamped {
            seq: update.seq,
            body: update.state,
        }));
    }
    app.ask(Request::State).await.map(Json)
}

async fn get_sources(State(app): State<AppState>) -> Result<Json<SourcesResponse>, ApiError> {
    app.ask(Request::Sources).await.map(Json)
}

async fn get_source(State(app): State<AppState>, q: Params) -> Result<Json<SourceFile>, ApiError> {
    let mut q = params(q)?;
    let id = q.remove("id").ok_or_else(|| {
        ApiError::new(
            ErrorCode::BadRequest,
            "source is requested by id (see /api/sources); file paths are not accepted",
        )
    })?;
    match app.ask(|tx| Request::Source(id, tx)).await? {
        Ok(file) => Ok(Json(file)),
        Err(SourceError::NotFound) => Err(ApiError::new(ErrorCode::NotFound, "no such source")),
        Err(SourceError::TooLarge) => Err(ApiError::new(
            ErrorCode::TooLarge,
            "source file is too large to display",
        )),
    }
}

async fn get_stack(State(app): State<AppState>) -> Result<Json<Stamped<StackResponse>>, ApiError> {
    app.ask(Request::Stack).await.map(Json)
}

async fn get_locals(
    State(app): State<AppState>,
    q: Params,
) -> Result<Json<Stamped<LocalsResponse>>, ApiError> {
    let q = params(q)?;
    let frame = match q.get("frame") {
        None => 0,
        Some(text) => text.parse::<usize>().map_err(|_| {
            ApiError::new(ErrorCode::BadRequest, "frame must be a non-negative number")
        })?,
    };
    app.ask(|tx| Request::Locals(frame, tx)).await.map(Json)
}

async fn get_registers(State(app): State<AppState>) -> Result<Json<Stamped<Registers>>, ApiError> {
    app.ask(Request::Registers).await.map(Json)
}

async fn get_timeline(State(app): State<AppState>) -> Result<Json<Stamped<Timeline>>, ApiError> {
    if app.is_starting() {
        let update = initializing_update();
        return Ok(Json(Stamped {
            seq: update.seq,
            body: update.timeline,
        }));
    }
    app.ask(Request::Timeline).await.map(Json)
}

/// `POST /api/command`. The body is parsed by hand so that every way of
/// getting it wrong produces a structured error instead of a framework
/// default.
async fn post_command(
    State(app): State<AppState>,
    body: Bytes,
) -> Result<Json<StateUpdate>, ApiError> {
    let req: CommandRequest = serde_json::from_slice(&body).map_err(|_| {
        ApiError::new(
            ErrorCode::BadRequest,
            "body must be JSON like {\"cmd\": \"step\", \"arg\": null}",
        )
    })?;
    if req
        .request_id
        .as_ref()
        .is_some_and(|id| id.len() > MAX_REQUEST_ID_LEN)
    {
        return Err(ApiError::new(
            ErrorCode::BadRequest,
            format!("request_id is longer than {MAX_REQUEST_ID_LEN} bytes"),
        ));
    }
    let request_id = req.request_id;
    let fail = |error: CommandError| ApiError::from(error).with_request_id(request_id.clone());

    let Some(verb) = Verb::parse(&req.cmd) else {
        // Echo only a short, printable piece of what was sent.
        let shown: String = req
            .cmd
            .chars()
            .filter(|c| !c.is_control())
            .take(32)
            .collect();
        return Err(fail(CommandError::new(
            ErrorCode::UnknownCommand,
            format!("unknown command {shown:?}"),
        )));
    };
    if !app.capabilities.verbs.contains(&verb) {
        return Err(fail(CommandError::new(
            ErrorCode::Unsupported,
            format!("{} is not supported by this session", verb.as_str()),
        )));
    }
    let cmd = Command::parse(verb, req.arg.as_deref()).map_err(fail)?;

    let id_for_backend = request_id.clone();
    app.ask(|reply| Request::Command {
        cmd,
        request_id: id_for_backend,
        reply,
    })
    .await
    .map_err(|e| e.with_request_id(request_id.clone()))?
    .map(Json)
    .map_err(fail)
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(app): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| ws_client(socket, app))
}

/// Per-client WebSocket task: send an initial push, then forward broadcasts
/// until the client goes away. Incoming messages are drained only to detect
/// close (the contract requires no client->server messages).
async fn ws_client(mut socket: WebSocket, app: AppState) {
    let mut pushes = app.pushes.subscribe();
    if let Some(initial) = snapshot_push(&app).await {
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
                // Slow client missed pushes: send it the current state so it
                // is not left showing something old.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!(missed = n, "ws client lagged behind state pushes");
                    if let Some(current) = snapshot_push(&app).await {
                        if socket.send(Message::Text(current.into())).await.is_err() {
                            return;
                        }
                    }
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

/// The current state as a `{"type":"state",...}` message.
async fn snapshot_push(app: &AppState) -> Option<String> {
    let update = if app.is_starting() {
        initializing_update()
    } else {
        app.ask(Request::Snapshot).await.ok()?
    };
    serde_json::to_string(&WsPush::State(update)).ok()
}

// ------------------------------------------------------------ static files

/// Serve `/` and any other non-`/api` path from the embedded `ui/dist`.
async fn static_asset(uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return ApiError::new(ErrorCode::NotFound, "no such API endpoint").into_response();
    }
    let path = path.trim_start_matches('/');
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

/// A known API path used with the wrong HTTP method.
async fn wrong_method() -> Response {
    let mut response =
        ApiError::new(ErrorCode::BadRequest, "wrong HTTP method for this endpoint").into_response();
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    response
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
/// (and tests) learn the ephemeral port and the session token before the
/// server starts accepting.
pub struct Server {
    listener: tokio::net::TcpListener,
    router: Router,
    addr: SocketAddr,
    access: Arc<Access>,
    queue: Arc<Queue>,
    backend: thread::JoinHandle<()>,
}

/// Reports the number of requests waiting for the backend thread. See
/// [`Server::backlog`].
#[derive(Clone)]
pub struct Backlog(Arc<Queue>);

impl Backlog {
    /// Requests queued and not yet started.
    pub fn len(&self) -> usize {
        self.0.lock().items.len()
    }

    /// Whether nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The most requests that may wait before new ones are refused.
    pub fn capacity(&self) -> usize {
        self.0.capacity
    }
}

impl Server {
    /// Bind `127.0.0.1:<port>` (ephemeral when `port` is `None`) with the
    /// default settings. See [`Server::bind_with`].
    pub async fn bind<B: DebugBackend>(backend: B, port: Option<u16>) -> Result<Self, ServerError> {
        Self::bind_with(
            backend,
            ServerConfig {
                port,
                ..ServerConfig::default()
            },
        )
        .await
    }

    /// Bind the loopback listener, create this launch's session token, spawn
    /// the backend thread and build the router.
    pub async fn bind_with<B: DebugBackend>(
        backend: B,
        config: ServerConfig,
    ) -> Result<Self, ServerError> {
        let want = config.port.unwrap_or(0);
        let listener = tokio::net::TcpListener::bind((BIND_ADDR, want))
            .await
            .map_err(|source| ServerError::Bind { port: want, source })?;
        let addr = listener.local_addr().map_err(ServerError::Io)?;
        if !addr.ip().is_loopback() {
            return Err(ServerError::NotLoopback(addr));
        }
        let access = Arc::new(Access::new(addr.port()).map_err(ServerError::Token)?);

        let capabilities = Arc::new(backend.capabilities());
        let starting = Arc::new(AtomicBool::new(backend.startup()));
        let queue = Arc::new(Queue::with_interrupt(
            config.queue_capacity,
            backend.interrupt(),
        ));
        let (push_tx, _) = broadcast::channel(64);
        let thread_queue = Arc::clone(&queue);
        let thread_pushes = push_tx.clone();
        let thread_starting = Arc::clone(&starting);
        let backend_handle = thread::Builder::new()
            .name("chronos-backend".to_owned())
            .spawn(move || backend_thread(backend, thread_queue, thread_pushes, thread_starting))
            .map_err(ServerError::BackendThread)?;

        let app = AppState {
            _closer: Arc::new(CloseOnDrop(Arc::clone(&queue))),
            queue: Arc::clone(&queue),
            pushes: push_tx,
            access: Arc::clone(&access),
            capabilities,
            starting,
        };
        let router = Router::new()
            .route("/api/capabilities", get(get_capabilities))
            .route("/api/state", get(get_state))
            .route("/api/sources", get(get_sources))
            .route("/api/source", get(get_source))
            .route("/api/stack", get(get_stack))
            .route("/api/locals", get(get_locals))
            .route("/api/registers", get(get_registers))
            .route("/api/timeline", get(get_timeline))
            .route("/api/command", post(post_command))
            .route("/api/ws", get(ws_upgrade))
            .fallback(static_asset)
            .method_not_allowed_fallback(wrong_method)
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .layer(middleware::from_fn_with_state(app.clone(), gate))
            .with_state(app);

        Ok(Self {
            listener,
            router,
            addr,
            access,
            queue,
            backend: backend_handle,
        })
    }

    /// The bound address (`127.0.0.1:<port>`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// This launch's session token. Every `/api/*` request must present it.
    pub fn token(&self) -> &str {
        self.access.token()
    }

    /// The URL to open in a browser: the page address with the session
    /// token in its query string.
    pub fn url(&self) -> String {
        format!("http://{}/?token={}", self.addr, self.access.token())
    }

    /// A handle that reports how many requests are waiting for the backend
    /// thread right now (never more than the configured capacity).
    pub fn backlog(&self) -> Backlog {
        Backlog(Arc::clone(&self.queue))
    }

    /// Run the server until the process exits or the runtime is dropped.
    pub async fn serve(self) -> Result<(), ServerError> {
        self.serve_until(std::future::pending()).await
    }

    /// Run the server until `shutdown` completes (or serving fails), then
    /// stop the backend and wait for it.
    ///
    /// Stopping means: no further requests are accepted, the backend's
    /// current long operation is interrupted if it can be, and the backend
    /// is dropped on its own thread, which is where a live session must
    /// release the processes it holds. This returns only after that drop
    /// has finished.
    pub async fn serve_until(self, shutdown: impl Future<Output = ()>) -> Result<(), ServerError> {
        let Self {
            listener,
            router,
            queue,
            backend,
            ..
        } = self;
        let served = tokio::select! {
            result = axum::serve(listener, router) => result.map_err(ServerError::Io),
            () = shutdown => Ok(()),
        };
        queue.close();
        if let Some(interrupt) = &queue.interrupt {
            interrupt();
        }
        // The join blocks, so keep it off the async workers.
        let joined = tokio::task::spawn_blocking(move || backend.join()).await;
        if !matches!(joined, Ok(Ok(()))) {
            tracing::error!("the backend thread did not shut down cleanly");
        }
        served
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type CommandReply = oneshot::Receiver<Result<StateUpdate, CommandError>>;

    fn seek(step: u64) -> (Request, CommandReply) {
        command(Command::Seek(step))
    }

    fn command(cmd: Command) -> (Request, CommandReply) {
        let (reply, rx) = oneshot::channel();
        (
            Request::Command {
                cmd,
                request_id: None,
                reply,
            },
            rx,
        )
    }

    fn read() -> Request {
        Request::Timeline(oneshot::channel().0)
    }

    fn popped_cmd(queue: &Queue) -> Command {
        match queue.pop() {
            Some(Request::Command { cmd, .. }) => cmd,
            Some(_) => panic!("expected a command"),
            None => panic!("queue closed"),
        }
    }

    #[test]
    fn the_bind_address_is_loopback() {
        assert!(BIND_ADDR.is_loopback());
        assert_eq!(BIND_ADDR, Ipv4Addr::new(127, 0, 0, 1));
    }

    #[test]
    fn queue_refuses_requests_beyond_capacity() {
        let queue = Queue::new(3);
        for _ in 0..3 {
            assert!(queue.push(read()).is_ok());
        }
        assert_eq!(queue.push(read()).err(), Some(PushError::Full));
        // Taking one out makes room for exactly one more.
        assert!(queue.pop().is_some());
        assert!(queue.push(read()).is_ok());
        assert_eq!(queue.push(read()).err(), Some(PushError::Full));
    }

    #[test]
    fn only_the_latest_of_several_queued_seeks_runs() {
        let queue = Queue::new(16);
        let mut replies = Vec::new();
        for step in [10, 20, 30, 40] {
            let (req, rx) = seek(step);
            assert!(queue.push(req).is_ok());
            replies.push(rx);
        }
        assert_eq!(popped_cmd(&queue), Command::Seek(40));
        let mut last = replies.pop().unwrap();
        for mut rx in replies {
            let err = rx.try_recv().expect("answered").unwrap_err();
            assert_eq!(err.code, ErrorCode::Superseded);
        }
        // The winner has not been answered by the queue; the backend will.
        assert!(last.try_recv().is_err());
    }

    #[test]
    fn reads_between_seeks_do_not_stop_coalescing_but_commands_do() {
        let queue = Queue::new(16);
        let (s1, mut r1) = seek(1);
        let (s2, mut r2) = seek(2);
        let (step, _rs) = command(Command::Step);
        let (s3, mut r3) = seek(3);
        for req in [s1, read(), s2, step, s3] {
            assert!(queue.push(req).is_ok());
        }

        // seek 1 is replaced by seek 2 (only a read lies between them)...
        assert!(matches!(queue.pop(), Some(Request::Timeline(_))));
        assert_eq!(
            r1.try_recv().unwrap().unwrap_err().code,
            ErrorCode::Superseded
        );
        // ...but seek 2 runs, because a step is queued before seek 3.
        assert_eq!(popped_cmd(&queue), Command::Seek(2));
        assert_eq!(popped_cmd(&queue), Command::Step);
        assert_eq!(popped_cmd(&queue), Command::Seek(3));
        assert!(r2.try_recv().is_err());
        assert!(r3.try_recv().is_err());
    }

    #[test]
    fn closing_the_queue_fails_waiting_and_new_requests() {
        let queue = Queue::new(4);
        let (req, mut rx) = seek(5);
        assert!(queue.push(req).is_ok());
        queue.close();
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(queue.push(read()).err(), Some(PushError::Closed));
        assert!(queue.pop().is_none());
    }
}

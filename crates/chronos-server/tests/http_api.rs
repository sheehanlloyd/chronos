//! Contract tests: boot the real server on an ephemeral loopback port and
//! exercise the HTTP and WebSocket surface with a hand-rolled HTTP/1.0
//! client (no extra dependencies; HTTP/1.0 keeps responses un-chunked and
//! connection-per-request, and lets the tests send exactly the headers they
//! mean to).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use chronos_server::mock::MockBackend;
use chronos_server::{
    Backlog, Capabilities, Command, CommandError, DebugBackend, ErrorCode, Frame, Interrupt,
    LocalsResponse, Registers, Server, ServerConfig, SessionState, SourceEntry, SourceError,
    SourceFile, Timeline, Verb,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// ------------------------------------------------------------------ client

/// One parsed HTTP response.
struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("body is not JSON ({e}): {:?}", self.text()))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn error_code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("no error.code in {}", self.text()))
            .to_owned()
    }

    fn header(&self, name: &str) -> Option<String> {
        let prefix = format!("{}:", name.to_lowercase());
        self.head
            .lines()
            .find(|l| l.to_lowercase().starts_with(&prefix))
            .map(|l| l[prefix.len()..].trim().to_owned())
    }
}

/// Send raw bytes, read until the server closes, split head from body.
async fn exchange(addr: SocketAddr, request: String) -> Reply {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header/body separator");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    Reply {
        status,
        head,
        body: raw[split + 4..].to_vec(),
    }
}

/// A well-behaved client of one server: right `Host`, right token.
#[derive(Clone)]
struct Client {
    addr: SocketAddr,
    token: String,
}

impl Client {
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.addr.port())
    }

    /// GET with full control over the headers (nothing is added).
    async fn get_raw(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut req = format!("GET {path} HTTP/1.0\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str("\r\n");
        exchange(self.addr, req).await
    }

    /// POST with full control over the headers (only Content-Length added).
    async fn post_raw(&self, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut req = format!("POST {path} HTTP/1.0\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        exchange(self.addr, req).await
    }

    async fn get(&self, path: &str) -> Reply {
        self.get_raw(
            path,
            &[("Host", &self.host()), ("X-Chronos-Token", &self.token)],
        )
        .await
    }

    async fn post(&self, body: &str) -> Reply {
        self.post_raw(
            "/api/command",
            &[
                ("Host", &self.host()),
                ("X-Chronos-Token", &self.token),
                ("Content-Type", "application/json"),
            ],
            body,
        )
        .await
    }

    async fn command(&self, cmd: &str, arg: Option<&str>) -> Reply {
        let body = serde_json::json!({ "cmd": cmd, "arg": arg }).to_string();
        self.post(&body).await
    }

    /// Run a command that must succeed; returns the StateUpdate.
    async fn ok(&self, cmd: &str, arg: Option<&str>) -> Value {
        let reply = self.command(cmd, arg).await;
        assert_eq!(reply.status, 200, "{cmd} {arg:?}: {}", reply.text());
        reply.json()
    }
}

/// Bind a server over `backend`, start serving, return a client for it.
async fn start_with(backend: impl DebugBackend, config: ServerConfig) -> (Client, Backlog) {
    let server = Server::bind_with(backend, config)
        .await
        .expect("bind ephemeral port");
    let client = Client {
        addr: server.local_addr(),
        token: server.token().to_owned(),
    };
    let backlog = server.backlog();
    tokio::spawn(server.serve());
    (client, backlog)
}

async fn start() -> Client {
    start_with(MockBackend::new(), ServerConfig::default())
        .await
        .0
}

// --------------------------------------------------------------- websocket

/// An open WebSocket (server -> client text frames only).
struct Ws {
    stream: TcpStream,
    buf: Vec<u8>,
}

/// Perform the upgrade handshake. Returns the status line's code, and the
/// socket when the server switched protocols.
async fn ws_connect(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> (u16, Option<Ws>) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let mut handshake = format!("GET {path} HTTP/1.1\r\n");
    for (name, value) in headers {
        handshake.push_str(&format!("{name}: {value}\r\n"));
    }
    handshake.push_str(
        "Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
    );
    stream.write_all(handshake.as_bytes()).await.expect("write");

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("timely response")
            .expect("read");
        assert!(n > 0, "connection closed before the response headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    if status != 101 {
        return (status, None);
    }
    buf.drain(..header_end);
    (status, Some(Ws { stream, buf }))
}

impl Ws {
    async fn fill(&mut self, need: usize) {
        let mut chunk = [0u8; 4096];
        while self.buf.len() < need {
            let n = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut chunk))
                .await
                .expect("timely frame")
                .expect("read");
            assert!(n > 0, "connection closed mid-frame");
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Read one unmasked FIN text frame and parse it as JSON.
    async fn next_json(&mut self) -> Value {
        self.fill(2).await;
        assert_eq!(self.buf[0], 0x81, "FIN text frame");
        let (len, off) = match self.buf[1] & 0x7f {
            126 => {
                self.fill(4).await;
                (
                    usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]])),
                    4,
                )
            }
            127 => {
                self.fill(10).await;
                let len = u64::from_be_bytes(self.buf[2..10].try_into().expect("8 bytes"));
                (usize::try_from(len).expect("payload fits"), 10)
            }
            n => (usize::from(n), 2),
        };
        self.fill(off + len).await;
        let payload: Vec<u8> = self.buf.drain(..off + len).skip(off).collect();
        serde_json::from_slice(&payload).expect("push is JSON")
    }
}

// ------------------------------------------------------------ gated backend

/// A mock whose commands can be made to block, so tests can pile requests
/// up behind a busy backend deterministically.
struct Gated {
    inner: MockBackend,
    armed: Arc<AtomicBool>,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

/// The test's side of a [`Gated`] backend.
struct Gate {
    armed: Arc<AtomicBool>,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl Gate {
    /// Block the next command inside the backend until [`Gate::open`].
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Wait until a command is blocked inside the backend.
    async fn wait_entered(&self) {
        for _ in 0..500 {
            if self.entered.try_recv().is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no command reached the backend");
    }

    /// Let the blocked command (and everything after it) run.
    fn open(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.release.send(()).expect("backend is waiting");
    }
}

fn gated() -> (Gated, Gate) {
    let armed = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    (
        Gated {
            inner: MockBackend::new(),
            armed: Arc::clone(&armed),
            entered: entered_tx,
            release: release_rx,
        },
        Gate {
            armed,
            entered: entered_rx,
            release: release_tx,
        },
    )
}

impl DebugBackend for Gated {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn state(&mut self) -> SessionState {
        self.inner.state()
    }
    fn sources(&mut self) -> Vec<SourceEntry> {
        self.inner.sources()
    }
    fn source(&mut self, id: &str) -> Result<SourceFile, SourceError> {
        self.inner.source(id)
    }
    fn stack(&mut self) -> Vec<Frame> {
        self.inner.stack()
    }
    fn locals(&mut self, frame: usize) -> LocalsResponse {
        self.inner.locals(frame)
    }
    fn registers(&mut self) -> Registers {
        self.inner.registers()
    }
    fn timeline(&mut self) -> Timeline {
        self.inner.timeline()
    }
    fn command(&mut self, cmd: Command) -> Result<SessionState, CommandError> {
        if self.armed.load(Ordering::SeqCst) {
            let _ = self.entered.send(());
            let _ = self.release.recv();
        }
        self.inner.command(cmd)
    }
}

/// Wait until exactly `n` requests are queued behind the backend.
async fn wait_backlog(backlog: &Backlog, n: usize) {
    for _ in 0..500 {
        if backlog.len() == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("backlog never reached {n} (is {})", backlog.len());
}

// ------------------------------------------------------------------- tests

#[tokio::test]
async fn rest_api_and_embedded_ui_end_to_end() {
    let c = start().await;

    // GET /api/state: stopped at the entry of main, stamped with seq 0.
    let reply = c.get("/api/state").await;
    assert_eq!(reply.status, 200);
    let state = reply.json();
    assert_eq!(state["seq"], 0);
    assert_eq!(state["status"], "stopped");
    assert_eq!(state["stop_reason"]["kind"], "entry");
    assert_eq!(state["error"], Value::Null);
    assert_eq!(state["location"]["file"], "loop_counter.c");
    let source_id = state["location"]["source_id"]
        .as_str()
        .expect("source id")
        .to_owned();

    // GET /: the embedded UI, referencing only same-origin assets. Static
    // files need no token (the page cannot send one for its own HTML).
    let host = c.host();
    let reply = c.get_raw("/", &[("Host", &host)]).await;
    assert_eq!(reply.status, 200);
    assert!(reply
        .header("content-type")
        .expect("content-type")
        .contains("text/html"));
    let html = reply.text();
    assert!(html.contains("<title>chronos</title>"));
    assert!(!html.contains("http://"), "no external references");
    assert!(!html.contains("https://"), "no external references");
    for (path, mime) in [("/style.css", "text/css"), ("/app.js", "text/javascript")] {
        let reply = c.get_raw(path, &[("Host", &host)]).await;
        assert_eq!(reply.status, 200, "{path}");
        assert!(reply.header("content-type").unwrap().contains(mime));
    }

    // Capabilities: the mock says it is a mock and lists its verbs.
    let caps = c.get("/api/capabilities").await.json();
    assert_eq!(caps["backend"], "mock");
    let verbs: Vec<&str> = caps["verbs"]
        .as_array()
        .expect("verbs")
        .iter()
        .map(|v| v.as_str().expect("verb"))
        .collect();
    assert_eq!(verbs.len(), Verb::ALL.len());
    assert!(verbs.contains(&"reverse_continue"));

    // Sources: listed by id, fetched by id.
    let sources = c.get("/api/sources").await.json();
    assert_eq!(
        sources["sources"],
        serde_json::json!([{ "id": source_id, "file": "loop_counter.c" }])
    );
    let reply = c.get(&format!("/api/source?id={source_id}")).await;
    assert_eq!(reply.status, 200);
    let source = reply.json();
    assert_eq!(source["id"], source_id.as_str());
    assert_eq!(source["lines"].as_array().expect("lines").len(), 12);

    // Remaining reads respond with the documented shapes, stamped with seq.
    let stack = c.get("/api/stack").await.json();
    assert_eq!(stack["seq"], 0);
    assert_eq!(stack["frames"][0]["function"], "main");
    assert_eq!(stack["frames"][0]["source_id"], source_id.as_str());
    assert_eq!(stack["frames"][1]["source_id"], Value::Null);
    let locals = c.get("/api/locals?frame=0").await.json();
    assert!(locals["locals"].is_array());
    assert_eq!(locals["seq"], 0);
    let regs = c.get("/api/registers").await.json();
    assert_eq!(regs["gprs"].as_array().expect("gprs").len(), 31);
    assert!(regs["pstate"]["flags"]["n"].is_boolean());
    let timeline = c.get("/api/timeline").await.json();
    assert_eq!(timeline["current_step"], 0);
    assert_eq!(timeline["seq"], 0);

    // POST /api/command: a step moves the line from 3 to 4 and bumps seq.
    let update = c.ok("step", None).await;
    assert_eq!(update["seq"], 1);
    assert_eq!(update["state"]["location"]["line"], 4);
    assert_eq!(update["state"]["stop_reason"]["kind"], "step");
    assert_eq!(update["timeline"]["current_step"], 1);

    // A seek scrubs the timeline and every read follows, with the new seq.
    let update = c.ok("seek", Some("103")).await;
    assert_eq!(update["seq"], 2);
    assert_eq!(update["state"]["stop_reason"]["kind"], "seek");
    assert_eq!(update["timeline"]["current_step"], 103);
    let timeline = c.get("/api/timeline").await.json();
    assert_eq!(timeline["current_step"], 103);
    assert_eq!(timeline["seq"], 2);
    assert_eq!(c.get("/api/registers").await.json()["seq"], 2);
}

#[tokio::test]
async fn the_server_is_reachable_on_loopback_only() {
    let server = Server::bind(MockBackend::new(), None).await.expect("bind");
    let addr = server.local_addr();
    assert_eq!(addr.ip().to_string(), "127.0.0.1");
    assert!(server
        .url()
        .starts_with(&format!("http://127.0.0.1:{}/?token=", addr.port())));
    tokio::spawn(server.serve());

    // If this machine has a non-loopback address, the port must not answer
    // there. (A UDP "connect" sends nothing; it only picks the local address
    // the OS would route from.)
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").expect("udp socket");
    let external = probe
        .connect("192.0.2.1:9")
        .ok()
        .and_then(|()| probe.local_addr().ok())
        .map(|a| a.ip())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
    if let Some(ip) = external {
        let attempt = tokio::time::timeout(
            Duration::from_secs(2),
            TcpStream::connect((ip, addr.port())),
        )
        .await;
        assert!(
            !matches!(attempt, Ok(Ok(_))),
            "server answered on non-loopback address {ip}"
        );
    }
}

#[tokio::test]
async fn api_requires_the_session_token() {
    let c = start().await;
    let host = c.host();

    // Missing token.
    let reply = c.get_raw("/api/state", &[("Host", &host)]).await;
    assert_eq!(reply.status, 401);
    assert_eq!(reply.error_code(), "unauthorized");

    // Wrong token (same length as the real one, and a short one).
    let wrong = "0".repeat(c.token.len());
    for bad in [wrong.as_str(), "nope", ""] {
        let reply = c
            .get_raw("/api/state", &[("Host", &host), ("X-Chronos-Token", bad)])
            .await;
        assert_eq!(reply.status, 401, "{bad:?}");
        assert_eq!(reply.error_code(), "unauthorized");
    }

    // The token in the query string only counts for the WebSocket route.
    let reply = c
        .get_raw(&format!("/api/state?token={}", c.token), &[("Host", &host)])
        .await;
    assert_eq!(reply.status, 401);

    // Every API route is covered, including ones that do not exist.
    for path in [
        "/api/capabilities",
        "/api/sources",
        "/api/source?id=mock-loop-counter",
        "/api/stack",
        "/api/locals",
        "/api/registers",
        "/api/timeline",
        "/api/ws",
        "/api/nope",
        "/api",
    ] {
        let reply = c.get_raw(path, &[("Host", &host)]).await;
        assert_eq!(reply.status, 401, "{path}");
    }
    let reply = c
        .post_raw("/api/command", &[("Host", &host)], r#"{"cmd":"step"}"#)
        .await;
    assert_eq!(reply.status, 401);
    // ...and the refused step did not run.
    assert_eq!(c.get("/api/timeline").await.json()["current_step"], 0);

    // Happy path: right token, right host.
    let reply = c.get("/api/state").await;
    assert_eq!(reply.status, 200);
    // The token is never handed out in a cookie.
    assert!(reply.header("set-cookie").is_none());
    let page = c.get_raw("/", &[("Host", &host)]).await;
    assert!(page.header("set-cookie").is_none());
    assert!(!page.text().contains(&c.token));
}

#[tokio::test]
async fn requests_with_a_foreign_origin_are_refused() {
    let c = start().await;
    let host = c.host();
    let own_origin = format!("http://{host}");

    for origin in [
        "http://evil.example",
        "https://evil.example",
        "null",
        &format!("http://localhost:{}", c.addr.port()), // not the Host used
        &format!("https://{host}"),
    ] {
        // Even with the right token.
        let reply = c
            .get_raw(
                "/api/state",
                &[
                    ("Host", &host),
                    ("X-Chronos-Token", &c.token),
                    ("Origin", origin),
                ],
            )
            .await;
        assert_eq!(reply.status, 403, "{origin}");
        assert_eq!(reply.error_code(), "forbidden");

        let reply = c
            .post_raw(
                "/api/command",
                &[
                    ("Host", &host),
                    ("X-Chronos-Token", &c.token),
                    ("Origin", origin),
                    ("Content-Type", "text/plain"),
                ],
                r#"{"cmd":"step"}"#,
            )
            .await;
        assert_eq!(reply.status, 403, "{origin}");
    }
    // None of the refused steps ran.
    assert_eq!(c.get("/api/timeline").await.json()["current_step"], 0);

    // A cross-site page gets no CORS permission either.
    let reply = c
        .get_raw(
            "/api/state",
            &[("Host", &host), ("Origin", "http://evil.example")],
        )
        .await;
    assert!(reply.header("access-control-allow-origin").is_none());

    // The page's own origin is fine, for reads and for commands.
    let headers = [
        ("Host", host.as_str()),
        ("X-Chronos-Token", c.token.as_str()),
        ("Origin", own_origin.as_str()),
    ];
    assert_eq!(c.get_raw("/api/state", &headers).await.status, 200);
    let reply = c
        .post_raw("/api/command", &headers, r#"{"cmd":"step"}"#)
        .await;
    assert_eq!(reply.status, 200);
    // A matching Origin does not replace the token.
    let reply = c
        .post_raw(
            "/api/command",
            &[("Host", &host), ("Origin", &own_origin)],
            r#"{"cmd":"step"}"#,
        )
        .await;
    assert_eq!(reply.status, 401);
    assert_eq!(c.get("/api/timeline").await.json()["current_step"], 1);
}

#[tokio::test]
async fn requests_with_the_wrong_host_are_refused() {
    let c = start().await;
    let port = c.addr.port();
    for host in [
        "evil.example".to_owned(),
        format!("evil.example:{port}"),
        "127.0.0.1".to_owned(),
        format!("127.0.0.1:{}", port.wrapping_add(1)),
        format!("127.0.0.1.evil.example:{port}"),
    ] {
        // API: refused even with the right token.
        let reply = c
            .get_raw(
                "/api/state",
                &[("Host", &host), ("X-Chronos-Token", &c.token)],
            )
            .await;
        assert_eq!(reply.status, 403, "{host}");
        assert_eq!(reply.error_code(), "forbidden");
        // The page itself is not served to a rebinding host name either.
        let reply = c.get_raw("/", &[("Host", &host)]).await;
        assert_eq!(reply.status, 403, "{host}");
    }
    // No Host header at all.
    let reply = c
        .get_raw("/api/state", &[("X-Chronos-Token", &c.token)])
        .await;
    assert_eq!(reply.status, 403);

    // `localhost:<port>` is the same server.
    let reply = c
        .get_raw(
            "/api/state",
            &[
                ("Host", &format!("localhost:{port}")),
                ("X-Chronos-Token", &c.token),
            ],
        )
        .await;
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn websocket_requires_the_token_and_pushes_state() {
    let c = start().await;
    let host = c.host();
    let own_origin = format!("http://{host}");

    // No token, wrong token: no upgrade.
    let (status, ws) = ws_connect(c.addr, "/api/ws", &[("Host", &host)]).await;
    assert_eq!(status, 401);
    assert!(ws.is_none());
    let (status, _) = ws_connect(c.addr, "/api/ws?token=wrong", &[("Host", &host)]).await;
    assert_eq!(status, 401);

    // Right token but a foreign page or a rebinding host: no upgrade.
    let path = format!("/api/ws?token={}", c.token);
    let (status, _) = ws_connect(
        c.addr,
        &path,
        &[("Host", &host), ("Origin", "http://evil.example")],
    )
    .await;
    assert_eq!(status, 403);
    let (status, _) = ws_connect(c.addr, &path, &[("Host", "evil.example")]).await;
    assert_eq!(status, 403);

    // Happy path, the way a browser does it: token in the query, own Origin.
    let (status, ws) = ws_connect(c.addr, &path, &[("Host", &host), ("Origin", &own_origin)]).await;
    assert_eq!(status, 101);
    let mut ws = ws.expect("upgraded");
    let push = ws.next_json().await;
    assert_eq!(push["type"], "state");
    assert_eq!(push["seq"], 0);
    assert_eq!(push["request_id"], Value::Null);
    assert_eq!(push["state"]["status"], "stopped");
    assert!(push["timeline"]["total_steps"].as_u64().expect("steps") > 0);

    // A command's push carries the same seq and request id as its response.
    let reply = c
        .post(r#"{"cmd":"step","arg":null,"request_id":"req-7"}"#)
        .await;
    assert_eq!(reply.status, 200);
    let update = reply.json();
    assert_eq!(update["request_id"], "req-7");
    let push = ws.next_json().await;
    assert_eq!(push["type"], "state");
    assert_eq!(push["seq"], update["seq"]);
    assert_eq!(push["request_id"], "req-7");
    assert_eq!(push["state"], update["state"]);
    assert_eq!(push["timeline"], update["timeline"]);

    // A command that fails without changing anything pushes nothing: the
    // next push the client sees belongs to the next real change.
    let reply = c.command("delete", Some("99")).await;
    assert_eq!(reply.status, 404);
    let update = c.ok("step", None).await;
    let push = ws.next_json().await;
    assert_eq!(push["seq"], update["seq"]);
    assert_eq!(update["seq"], 2);
}

#[tokio::test]
async fn source_is_only_served_by_known_id() {
    let c = start().await;

    // A path parameter is not accepted, whatever it names.
    for query in [
        "file=loop_counter.c",
        "file=/etc/passwd",
        "path=/etc/passwd",
        "",
    ] {
        let reply = c.get(&format!("/api/source?{query}")).await;
        assert_eq!(reply.status, 400, "{query}");
        assert_eq!(reply.error_code(), "bad_request");
    }
    // Ids that are not in the list are not found; nothing is read from disk.
    for id in [
        "/etc/passwd",
        "%2Fetc%2Fpasswd",
        "..%2F..%2F..%2Fetc%2Fpasswd",
        "loop_counter.c",
        "Cargo.toml",
        "src-0",
        "mock-loop-counter%00",
        "mock-loop-counter/../x",
    ] {
        let reply = c.get(&format!("/api/source?id={id}")).await;
        assert_eq!(reply.status, 404, "{id}");
        assert_eq!(reply.error_code(), "not_found");
        assert!(!reply.text().contains("root:"), "{id}");
    }
    let reply = c.get("/api/source?id=mock-loop-counter").await;
    assert_eq!(reply.status, 200);
    // A known id plus a stray path parameter still only serves the id.
    let reply = c
        .get("/api/source?id=mock-loop-counter&file=/etc/passwd")
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["file"], "loop_counter.c");
}

#[tokio::test]
async fn invalid_requests_get_predictable_codes() {
    let c = start().await;
    c.ok("break", Some("loop_counter.c:7")).await;

    // (body, HTTP status, error code)
    let cases: &[(&str, u16, &str)] = &[
        // Not a command at all.
        ("", 400, "bad_request"),
        ("not json", 400, "bad_request"),
        ("[]", 400, "bad_request"),
        ("{}", 400, "bad_request"),
        (r#"{"cmd":7}"#, 400, "bad_request"),
        (r#"{"cmd":"seek","arg":5}"#, 400, "bad_request"),
        (r#"{"cmd":"step","request_id":5}"#, 400, "bad_request"),
        // Unknown verbs.
        (r#"{"cmd":"warp"}"#, 400, "unknown_command"),
        (r#"{"cmd":""}"#, 400, "unknown_command"),
        (r#"{"cmd":"STEP"}"#, 400, "unknown_command"),
        (r#"{"cmd":"step; rm -rf /"}"#, 400, "unknown_command"),
        // Known verbs, malformed arguments.
        (r#"{"cmd":"seek"}"#, 400, "invalid_argument"),
        (r#"{"cmd":"seek","arg":"abc"}"#, 400, "invalid_argument"),
        (r#"{"cmd":"seek","arg":"-1"}"#, 400, "invalid_argument"),
        (r#"{"cmd":"seek","arg":"1.5"}"#, 400, "invalid_argument"),
        (
            r#"{"cmd":"seek","arg":"99999999999999999999999999"}"#,
            400,
            "invalid_argument",
        ),
        (r#"{"cmd":"delete"}"#, 400, "invalid_argument"),
        (r#"{"cmd":"delete","arg":"x"}"#, 400, "invalid_argument"),
        (r#"{"cmd":"break"}"#, 400, "invalid_argument"),
        (r#"{"cmd":"break","arg":""}"#, 400, "invalid_argument"),
        (
            r#"{"cmd":"break","arg":"loop_counter.c:0"}"#,
            400,
            "invalid_argument",
        ),
        (
            r#"{"cmd":"break","arg":"nope.c:3"}"#,
            400,
            "invalid_argument",
        ),
        (
            r#"{"cmd":"break","arg":"no_such_function"}"#,
            400,
            "invalid_argument",
        ),
        (r#"{"cmd":"step","arg":"3"}"#, 400, "invalid_argument"),
        (
            r#"{"cmd":"break","arg":"loop_counter.c:500"}"#,
            400,
            "invalid_argument",
        ),
        // Well-formed but outside the recording.
        (r#"{"cmd":"seek","arg":"100000"}"#, 409, "out_of_range"),
        // Breakpoints that do not exist.
        (r#"{"cmd":"delete","arg":"99"}"#, 404, "unknown_breakpoint"),
        (r#"{"cmd":"delete","arg":"0"}"#, 404, "unknown_breakpoint"),
    ];
    for (body, status, code) in cases {
        let reply = c.post(body).await;
        assert_eq!(reply.status, *status, "{body}: {}", reply.text());
        assert_eq!(reply.error_code(), *code, "{body}");
        assert!(
            reply.json()["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "{body}"
        );
    }

    // The request id comes back on errors too.
    let reply = c
        .post(r#"{"cmd":"delete","arg":"99","request_id":"abc"}"#)
        .await;
    assert_eq!(reply.json()["request_id"], "abc");
    // An over-long request id is refused rather than echoed.
    let long = format!(r#"{{"cmd":"step","request_id":"{}"}}"#, "x".repeat(200));
    let reply = c.post(&long).await;
    assert_eq!(reply.status, 400);
    assert_eq!(reply.error_code(), "bad_request");

    // Bad query strings and methods on other routes.
    let reply = c.get("/api/locals?frame=abc").await;
    assert_eq!(reply.status, 400);
    assert_eq!(reply.error_code(), "bad_request");
    let reply = c.get("/api/locals?frame=-1").await;
    assert_eq!(reply.status, 400);
    let reply = c.get("/api/locals?frame=9999").await;
    assert_eq!(reply.status, 200);
    let reply = c.get("/api/nope").await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.error_code(), "not_found");
    let reply = c.get("/api/command").await;
    assert_eq!(reply.status, 405);
    assert_eq!(reply.error_code(), "bad_request");

    // None of that moved the session or touched the breakpoint.
    let state = c.get("/api/state").await.json();
    assert_eq!(state["seq"], 1);
    assert_eq!(state["breakpoints"].as_array().expect("bps").len(), 1);
    assert_eq!(c.get("/api/timeline").await.json()["current_step"], 0);
}

#[tokio::test]
async fn continue_with_no_hit_reports_end_of_recording_not_a_breakpoint() {
    let c = start().await;

    // No breakpoints at all.
    let update = c.ok("continue", None).await;
    assert_eq!(update["state"]["stop_reason"]["kind"], "end_of_recording");
    assert_eq!(update["state"]["status"], "exited");
    assert_eq!(update["state"]["exit_code"], 0);
    assert_eq!(update["timeline"]["hits"], serde_json::json!([]));

    // A breakpoint that lies behind the cursor is not "hit" going forward.
    c.ok("seek", Some("150")).await;
    let update = c.ok("break", Some("loop_counter.c:4")).await;
    let id = update["state"]["breakpoints"][0]["id"].clone();
    let update = c.ok("continue", None).await;
    assert_eq!(update["state"]["stop_reason"]["kind"], "end_of_recording");
    // `hits` counts the hits in the whole recording, wherever the session is.
    assert_eq!(update["state"]["breakpoints"][0]["hits"], 1);
    assert_eq!(
        update["timeline"]["hits"],
        serde_json::json!([{ "step": 1, "breakpoint_id": id }])
    );

    // Going back, the same breakpoint is a real hit and says which one.
    let update = c.ok("reverse_continue", None).await;
    assert_eq!(update["state"]["stop_reason"]["kind"], "breakpoint");
    assert_eq!(update["state"]["stop_reason"]["breakpoint_id"], id);
    assert_eq!(update["state"]["location"]["line"], 4);
    assert_eq!(update["state"]["breakpoints"][0]["hits"], 1);

    // And with nothing further back, reverse continue reports the start.
    let update = c.ok("reverse_continue", None).await;
    assert_eq!(update["state"]["stop_reason"]["kind"], "start_of_history");
    assert_eq!(update["timeline"]["current_step"], 0);

    // A step back from the first point stays there and says so.
    let update = c.ok("reverse_step", None).await;
    assert_eq!(update["state"]["stop_reason"]["kind"], "start_of_history");
    assert_eq!(update["timeline"]["current_step"], 0);

    // At the end, more forward motion stays at the end and says so; it is
    // never reported as a stop somewhere new.
    c.ok("continue", None).await; // stops at the line-4 breakpoint
    let end = c.ok("continue", None).await; // runs out of recording
    for verb in ["continue", "step"] {
        let update = c.ok(verb, None).await;
        assert_eq!(update["state"]["stop_reason"]["kind"], "end_of_recording");
        assert_eq!(
            update["timeline"]["current_step"],
            end["timeline"]["current_step"]
        );
    }
}

#[tokio::test]
async fn delete_removes_exactly_one_breakpoint() {
    let c = start().await;
    let update = c.ok("break", Some("loop_counter.c:6")).await;
    let head = update["state"]["breakpoints"][0].clone();
    // The breakpoint entry has the documented shape; line 6 has two addresses.
    assert_eq!(head["file"], "loop_counter.c");
    assert_eq!(head["source_id"], "mock-loop-counter");
    assert_eq!(head["line"], 6);
    assert_eq!(head["hits"], 101); // the loop head runs 101 times
    assert_eq!(head["addrs"].as_array().expect("addrs").len(), 2);
    let update = c.ok("break", Some("loop_counter.c:7")).await;
    let body = update["state"]["breakpoints"][1].clone();
    let update = c.ok("break", Some("loop_counter.c:10")).await;
    let printf = update["state"]["breakpoints"][2].clone();
    assert_eq!(update["state"]["breakpoints"].as_array().unwrap().len(), 3);

    // With all three set, continue stops in the loop first.
    let update = c.ok("continue", None).await;
    assert_eq!(update["state"]["stop_reason"]["breakpoint_id"], head["id"]);

    // Delete the two loop breakpoints one at a time.
    let update = c.ok("delete", Some(&head["id"].to_string())).await;
    let left: Vec<Value> = update["state"]["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].clone())
        .collect();
    assert_eq!(left, [body["id"].clone(), printf["id"].clone()]);
    let update = c.ok("delete", Some(&body["id"].to_string())).await;
    assert_eq!(update["state"]["breakpoints"].as_array().unwrap().len(), 1);

    // Continue no longer stops in the loop: the next stop is line 10.
    let update = c.ok("continue", None).await;
    assert_eq!(update["state"]["stop_reason"]["kind"], "breakpoint");
    assert_eq!(
        update["state"]["stop_reason"]["breakpoint_id"],
        printf["id"]
    );
    assert_eq!(update["state"]["location"]["line"], 10);

    // Deleting again (or deleting nonsense) is a structured error and
    // changes nothing.
    let seq_before = c.get("/api/state").await.json()["seq"].clone();
    let reply = c.command("delete", Some(&head["id"].to_string())).await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.error_code(), "unknown_breakpoint");
    let state = c.get("/api/state").await.json();
    assert_eq!(state["breakpoints"].as_array().unwrap().len(), 1);
    assert_eq!(state["seq"], seq_before);
}

#[tokio::test]
async fn unsupported_verbs_are_refused_and_not_advertised() {
    let backend = MockBackend::new().without_verbs(&[Verb::Finish, Verb::ReverseNext]);
    let (c, _) = start_with(backend, ServerConfig::default()).await;

    let caps = c.get("/api/capabilities").await.json();
    let verbs = caps["verbs"].as_array().expect("verbs");
    assert!(!verbs.contains(&Value::from("finish")));
    assert!(!verbs.contains(&Value::from("reverse_next")));
    assert!(verbs.contains(&Value::from("next")));

    for verb in ["finish", "reverse_next"] {
        let reply = c.command(verb, None).await;
        assert_eq!(reply.status, 501, "{verb}");
        assert_eq!(reply.error_code(), "unsupported");
    }
    assert_eq!(c.get("/api/timeline").await.json()["current_step"], 0);
    assert_eq!(c.command("next", None).await.status, 200);
}

#[tokio::test]
async fn a_failed_session_is_reported_as_failed_not_exited() {
    let backend = MockBackend::failed("recording refused: target is not an AArch64 ELF");
    let (c, _) = start_with(backend, ServerConfig::default()).await;

    let state = c.get("/api/state").await.json();
    assert_eq!(state["status"], "failed");
    assert_eq!(
        state["error"],
        "recording refused: target is not an AArch64 ELF"
    );
    assert_eq!(state["exit_code"], Value::Null);
    assert_eq!(state["stop_reason"], Value::Null);
    assert_eq!(state["location"], Value::Null);

    for (cmd, arg) in [("step", None), ("continue", None), ("seek", Some("3"))] {
        let reply = c.command(cmd, arg).await;
        assert_eq!(reply.status, 409, "{cmd}");
        assert_eq!(reply.error_code(), "session_failed");
    }
    // Reads still answer (with nothing in them) instead of erroring.
    assert_eq!(
        c.get("/api/stack").await.json()["frames"],
        serde_json::json!([])
    );
    assert_eq!(c.get("/api/timeline").await.json()["total_steps"], 0);
}

#[tokio::test]
async fn latest_scrub_wins_and_older_seeks_are_superseded() {
    let (backend, gate) = gated();
    let (c, backlog) = start_with(backend, ServerConfig::default()).await;

    // Hold the backend inside one command so the scrub burst queues up.
    gate.arm();
    let busy = tokio::spawn({
        let c = c.clone();
        async move { c.ok("step", None).await }
    });
    gate.wait_entered().await;

    let targets = [10u64, 20, 30, 40, 50];
    let mut pending = Vec::new();
    for (i, step) in targets.iter().enumerate() {
        let c = c.clone();
        let arg = step.to_string();
        let body = serde_json::json!({
            "cmd": "seek", "arg": arg, "request_id": format!("scrub-{step}")
        })
        .to_string();
        pending.push(tokio::spawn(async move { c.post(&body).await }));
        wait_backlog(&backlog, i + 1).await;
    }
    gate.open();

    let step_update = busy.await.expect("step task");
    let mut replies = Vec::new();
    for task in pending {
        replies.push(task.await.expect("seek task"));
    }

    // Every older seek gets a definite answer: superseded.
    for (reply, step) in replies.iter().zip(targets).take(targets.len() - 1) {
        assert_eq!(reply.status, 409, "seek {step}");
        assert_eq!(reply.error_code(), "superseded");
        assert_eq!(reply.json()["request_id"], format!("scrub-{step}"));
    }
    // The newest one ran, and is the very next state after the step.
    let last = replies.last().expect("last reply");
    assert_eq!(last.status, 200, "{}", last.text());
    let update = last.json();
    assert_eq!(update["request_id"], "scrub-50");
    assert_eq!(update["timeline"]["current_step"], 50);
    assert_eq!(
        update["seq"].as_u64().unwrap(),
        step_update["seq"].as_u64().unwrap() + 1
    );
    // The session really is where the last acknowledgement says.
    let timeline = c.get("/api/timeline").await.json();
    assert_eq!(timeline["current_step"], 50);
    assert_eq!(timeline["seq"], update["seq"]);
}

#[tokio::test]
async fn a_burst_of_seeks_ends_at_the_newest_acknowledged_position() {
    let c = start().await;
    let mut tasks = Vec::new();
    for step in 1..=40u64 {
        let c = c.clone();
        tasks.push(tokio::spawn(async move {
            (step, c.command("seek", Some(&step.to_string())).await)
        }));
    }
    let mut acked: Vec<(u64, u64)> = Vec::new(); // (seq, step)
    for task in tasks {
        let (step, reply) = task.await.expect("seek task");
        match reply.status {
            200 => {
                let update = reply.json();
                assert_eq!(update["timeline"]["current_step"], step);
                acked.push((update["seq"].as_u64().expect("seq"), step));
            }
            409 => assert_eq!(reply.error_code(), "superseded"),
            other => panic!("seek {step}: unexpected status {other}: {}", reply.text()),
        }
    }
    // Sequence numbers are unique and gap-free: one per state change.
    acked.sort_unstable();
    assert!(!acked.is_empty());
    let seqs: Vec<u64> = acked.iter().map(|(seq, _)| *seq).collect();
    let expected: Vec<u64> = (1..=acked.len() as u64).collect();
    assert_eq!(seqs, expected);
    // The session sits at the position of the highest acknowledged seq.
    let (last_seq, last_step) = *acked.last().expect("at least one");
    let timeline = c.get("/api/timeline").await.json();
    assert_eq!(timeline["seq"], last_seq);
    assert_eq!(timeline["current_step"], last_step);
}

#[tokio::test]
async fn the_backlog_is_bounded_and_overflow_is_refused_with_busy() {
    let (backend, gate) = gated();
    let config = ServerConfig {
        port: None,
        queue_capacity: 3,
    };
    let (c, backlog) = start_with(backend, config).await;
    assert_eq!(backlog.capacity(), 3);

    gate.arm();
    let busy = tokio::spawn({
        let c = c.clone();
        async move { c.command("step", None).await }
    });
    gate.wait_entered().await;

    // Fill the queue: two reads and a command wait behind the busy backend.
    let mut waiting = Vec::new();
    for (i, path) in ["/api/state", "/api/stack"].iter().enumerate() {
        let c = c.clone();
        waiting.push(tokio::spawn(async move { c.get(path).await }));
        wait_backlog(&backlog, i + 1).await;
    }
    waiting.push(tokio::spawn({
        let c = c.clone();
        async move { c.command("step", None).await }
    }));
    wait_backlog(&backlog, 3).await;

    // Anything more is refused at once, reads and commands alike.
    for _ in 0..5 {
        let reply = tokio::time::timeout(Duration::from_secs(5), c.get("/api/registers"))
            .await
            .expect("busy answer does not wait for the backend");
        assert_eq!(reply.status, 503);
        assert_eq!(reply.error_code(), "busy");
        assert_eq!(reply.header("retry-after").as_deref(), Some("1"));
    }
    let reply = c
        .post(r#"{"cmd":"seek","arg":"5","request_id":"late"}"#)
        .await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.error_code(), "busy");
    assert_eq!(reply.json()["request_id"], "late");
    assert_eq!(backlog.len(), 3, "refused requests were not queued");

    // Once the backend frees up, everything that was accepted completes.
    gate.open();
    assert_eq!(busy.await.expect("first step").status, 200);
    for task in waiting {
        assert_eq!(task.await.expect("queued request").status, 200);
    }
    // Exactly the two accepted steps ran; the refused seek never did.
    let timeline = c.get("/api/timeline").await.json();
    assert_eq!(timeline["current_step"], 2);
    assert_eq!(timeline["seq"], 2);
    assert!(backlog.is_empty());
}

// ------------------------------------------- start-up, interrupt, shutdown

/// A mock with the three hooks a live session uses: a start phase the test
/// holds open, an interrupt that a blocked seek obeys, and a record of the
/// thread it was dropped on.
struct Staged {
    inner: MockBackend,
    startup: bool,
    start_release: mpsc::Receiver<()>,
    /// When set, a seek blocks until it is interrupted or released.
    hold_seeks: Arc<AtomicBool>,
    seek_entered: mpsc::Sender<u64>,
    seek_release: mpsc::Receiver<()>,
    interrupted: Arc<AtomicBool>,
    interrupts: Arc<AtomicUsize>,
    dropped_on: Arc<Mutex<Option<String>>>,
}

struct Stage {
    start_release: mpsc::Sender<()>,
    hold_seeks: Arc<AtomicBool>,
    seek_entered: mpsc::Receiver<u64>,
    seek_release: mpsc::Sender<()>,
    interrupts: Arc<AtomicUsize>,
    dropped_on: Arc<Mutex<Option<String>>>,
}

impl Stage {
    /// Wait until a seek is blocked inside the backend; returns its step.
    async fn seek_entered(&self) -> u64 {
        for _ in 0..500 {
            if let Ok(step) = self.seek_entered.try_recv() {
                return step;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no seek reached the backend");
    }
}

fn staged(startup: bool) -> (Staged, Stage) {
    let (start_tx, start_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let hold_seeks = Arc::new(AtomicBool::new(false));
    let interrupts = Arc::new(AtomicUsize::new(0));
    let dropped_on = Arc::new(Mutex::new(None));
    (
        Staged {
            inner: MockBackend::new(),
            startup,
            start_release: start_rx,
            hold_seeks: Arc::clone(&hold_seeks),
            seek_entered: entered_tx,
            seek_release: release_rx,
            interrupted: Arc::new(AtomicBool::new(false)),
            interrupts: Arc::clone(&interrupts),
            dropped_on: Arc::clone(&dropped_on),
        },
        Stage {
            start_release: start_tx,
            hold_seeks,
            seek_entered: entered_rx,
            seek_release: release_tx,
            interrupts,
            dropped_on,
        },
    )
}

impl Drop for Staged {
    fn drop(&mut self) {
        let name = std::thread::current().name().unwrap_or("?").to_owned();
        *self.dropped_on.lock().unwrap() = Some(name);
    }
}

impl DebugBackend for Staged {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn startup(&self) -> bool {
        self.startup
    }
    fn start(&mut self) {
        // "Recording": blocks until the test lets it finish (or goes away).
        let _ = self.start_release.recv();
    }
    fn interrupt(&self) -> Option<Interrupt> {
        let flag = Arc::clone(&self.interrupted);
        let count = Arc::clone(&self.interrupts);
        Some(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            flag.store(true, Ordering::SeqCst);
        }))
    }
    fn state(&mut self) -> SessionState {
        self.inner.state()
    }
    fn sources(&mut self) -> Vec<SourceEntry> {
        self.inner.sources()
    }
    fn source(&mut self, id: &str) -> Result<SourceFile, SourceError> {
        self.inner.source(id)
    }
    fn stack(&mut self) -> Vec<Frame> {
        self.inner.stack()
    }
    fn locals(&mut self, frame: usize) -> LocalsResponse {
        self.inner.locals(frame)
    }
    fn registers(&mut self) -> Registers {
        self.inner.registers()
    }
    fn timeline(&mut self) -> Timeline {
        self.inner.timeline()
    }
    fn command(&mut self, cmd: Command) -> Result<SessionState, CommandError> {
        // Like the live backend: an interrupt that arrived after the last
        // operation finished is not meant for this one.
        self.interrupted.store(false, Ordering::SeqCst);
        if let Command::Seek(step) = cmd {
            if self.hold_seeks.load(Ordering::SeqCst) {
                let _ = self.seek_entered.send(step);
                loop {
                    if self.interrupted.swap(false, Ordering::SeqCst) {
                        return Err(CommandError::new(
                            ErrorCode::Superseded,
                            format!("seek to step {step} was replaced by a newer seek"),
                        ));
                    }
                    if self.seek_release.try_recv().is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        self.inner.command(cmd)
    }
}

#[tokio::test]
async fn a_starting_session_reports_initializing_then_announces_the_real_state() {
    let (backend, stage) = staged(true);
    let (c, _) = start_with(backend, ServerConfig::default()).await;

    // While the backend is busy starting, state and timeline answer at once.
    let state = c.get("/api/state").await.json();
    assert_eq!(state["status"], "initializing");
    assert_eq!(state["seq"], 0);
    assert_eq!(state["stop_reason"], Value::Null);
    assert_eq!(state["pc"], "");
    let timeline = c.get("/api/timeline").await.json();
    assert_eq!(timeline["recording"], false);
    assert_eq!(timeline["hits"], Value::Null);
    // Capabilities do not depend on the session.
    assert_eq!(c.get("/api/capabilities").await.status, 200);
    // Everything that needs the session is refused, not left hanging.
    for path in [
        "/api/stack",
        "/api/locals",
        "/api/registers",
        "/api/sources",
    ] {
        let reply = c.get(path).await;
        assert_eq!(reply.status, 503, "{path}");
        assert_eq!(reply.error_code(), "busy", "{path}");
    }
    let reply = c.command("step", None).await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.error_code(), "busy");

    // A WebSocket client first sees the initializing state...
    let path = format!("/api/ws?token={}", c.token);
    let (status, ws) = ws_connect(c.addr, &path, &[("Host", &c.host())]).await;
    assert_eq!(status, 101);
    let mut ws = ws.expect("socket");
    let first = ws.next_json().await;
    assert_eq!(first["seq"], 0);
    assert_eq!(first["state"]["status"], "initializing");

    // ...and is told when the session is ready, with seq 1.
    stage.start_release.send(()).expect("backend is starting");
    let ready = ws.next_json().await;
    assert_eq!(ready["type"], "state");
    assert_eq!(ready["seq"], 1);
    assert_eq!(ready["state"]["status"], "stopped");
    let state = c.get("/api/state").await.json();
    assert_eq!(state["seq"], 1);
    assert_eq!(state["status"], "stopped");
    assert_eq!(c.get("/api/stack").await.status, 200);
    assert_eq!(c.ok("step", None).await["seq"], 2);
}

#[tokio::test]
async fn a_newer_seek_interrupts_the_one_that_is_running() {
    let (backend, stage) = staged(false);
    let (c, backlog) = start_with(backend, ServerConfig::default()).await;
    stage.hold_seeks.store(true, Ordering::SeqCst);

    let first = tokio::spawn({
        let c = c.clone();
        async move { c.command("seek", Some("10")).await }
    });
    assert_eq!(stage.seek_entered().await, 10);
    let second = tokio::spawn({
        let c = c.clone();
        async move { c.command("seek", Some("20")).await }
    });

    // The running seek is told to stop and answers superseded...
    let first = first.await.expect("first seek");
    assert_eq!(first.status, 409, "{}", first.text());
    assert_eq!(first.error_code(), "superseded");
    assert_eq!(stage.interrupts.load(Ordering::SeqCst), 1);
    // ...and the newer one runs.
    assert_eq!(stage.seek_entered().await, 20);
    stage.seek_release.send(()).expect("backend is waiting");
    let second = second.await.expect("second seek");
    assert_eq!(second.status, 200, "{}", second.text());
    assert_eq!(second.json()["timeline"]["current_step"], 20);

    // A seek is not interrupted when another command is queued behind it:
    // that command was issued against the position the seek ends at.
    let running = tokio::spawn({
        let c = c.clone();
        async move { c.command("seek", Some("30")).await }
    });
    assert_eq!(stage.seek_entered().await, 30);
    let step = tokio::spawn({
        let c = c.clone();
        async move { c.command("step", None).await }
    });
    wait_backlog(&backlog, 1).await;
    stage.hold_seeks.store(false, Ordering::SeqCst);
    let later = tokio::spawn({
        let c = c.clone();
        async move { c.command("seek", Some("40")).await }
    });
    wait_backlog(&backlog, 2).await;
    assert_eq!(stage.interrupts.load(Ordering::SeqCst), 1);
    stage.seek_release.send(()).expect("backend is waiting");
    assert_eq!(running.await.expect("seek 30").status, 200);
    let step = step.await.expect("step");
    assert_eq!(step.json()["timeline"]["current_step"], 31);
    assert_eq!(
        later.await.expect("seek 40").json()["timeline"]["current_step"],
        40
    );
}

#[tokio::test]
async fn shutdown_interrupts_the_backend_and_drops_it_on_its_own_thread() {
    // Stopped while still starting: the hardest case, because the backend
    // thread is in the middle of its slow set-up.
    let (backend, stage) = staged(true);
    let server = Server::bind(backend, None).await.expect("bind");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve_until(async {
        let _ = stop_rx.await;
    }));
    stop_tx.send(()).expect("server is running");
    // The interrupt is what lets a real recording stop; this stand-in is
    // let go by hand once it has been asked.
    for _ in 0..500 {
        if stage.interrupts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(stage.interrupts.load(Ordering::SeqCst), 1);
    stage.start_release.send(()).expect("backend is starting");
    serving.await.expect("serve task").expect("clean shutdown");
    // serve_until returned only after the backend was dropped, and it was
    // dropped by the thread that owned it.
    assert_eq!(
        stage.dropped_on.lock().unwrap().as_deref(),
        Some("chronos-backend")
    );
}

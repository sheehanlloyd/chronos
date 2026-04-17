//! Integration test: boot the real server on an ephemeral loopback port with
//! [`chronos_server::mock::MockBackend`] and exercise the HTTP surface with a
//! hand-rolled HTTP/1.0 client (no extra dependencies; HTTP/1.0 keeps the
//! responses un-chunked and connection-per-request).

use chronos_server::mock::MockBackend;
use chronos_server::Server;
use serde_json::Value;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// One HTTP/1.0 exchange; returns (status_code, headers, body).
async fn http(addr: SocketAddr, request: String) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header/body separator");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, head, body)
}

async fn get(addr: SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
    http(
        addr,
        format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n"),
    )
    .await
}

async fn post_json(addr: SocketAddr, path: &str, body: &str) -> (u16, String, Vec<u8>) {
    http(
        addr,
        format!(
            "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("valid JSON body")
}

#[tokio::test]
async fn rest_api_and_embedded_ui_end_to_end() {
    let server = Server::bind(MockBackend::new(), None)
        .await
        .expect("bind ephemeral port");
    let addr = server.local_addr();
    assert!(addr.ip().is_loopback(), "must bind loopback only");
    tokio::spawn(server.serve());

    // GET /api/state: stopped at the entry of main.
    let (code, _, body) = get(addr, "/api/state").await;
    assert_eq!(code, 200);
    let state = json(&body);
    assert_eq!(state["status"], "stopped");
    assert_eq!(state["stop_reason"], "entry");
    assert_eq!(state["location"]["file"], "loop_counter.c");

    // GET /: the embedded UI, referencing only same-origin assets.
    let (code, head, body) = get(addr, "/").await;
    assert_eq!(code, 200);
    assert!(head.to_lowercase().contains("content-type: text/html"));
    let html = String::from_utf8(body).expect("utf-8 html");
    assert!(html.contains("<title>chronos</title>"));
    assert!(!html.contains("http://"), "no external references");
    assert!(!html.contains("https://"), "no external references");

    // The referenced assets resolve too.
    for (path, mime) in [("/style.css", "text/css"), ("/app.js", "text/javascript")] {
        let (code, head, _) = get(addr, path).await;
        assert_eq!(code, 200, "{path}");
        assert!(head.to_lowercase().contains(mime), "{path}: {head}");
    }

    // GET /api/source for the known file; 404 for an unknown one.
    let (code, _, body) = get(addr, "/api/source?file=loop_counter.c").await;
    assert_eq!(code, 200);
    assert_eq!(json(&body)["lines"].as_array().expect("lines").len(), 12);
    let (code, _, _) = get(addr, "/api/source?file=nope.c").await;
    assert_eq!(code, 404);

    // Remaining GET endpoints respond with the documented shapes.
    let (code, _, body) = get(addr, "/api/stack").await;
    assert_eq!(code, 200);
    assert_eq!(json(&body)["frames"][0]["function"], "main");
    let (code, _, body) = get(addr, "/api/locals?frame=0").await;
    assert_eq!(code, 200);
    assert!(json(&body)["locals"].is_array());
    let (code, _, body) = get(addr, "/api/registers").await;
    assert_eq!(code, 200);
    let regs = json(&body);
    assert_eq!(regs["gprs"].as_array().expect("gprs").len(), 31);
    assert!(regs["pstate"]["flags"]["n"].is_boolean());
    let (code, _, body) = get(addr, "/api/timeline").await;
    assert_eq!(code, 200);
    assert_eq!(json(&body)["current_step"], 0);

    // POST /api/command: a step moves the line from 3 to 4.
    let (code, _, body) = post_json(addr, "/api/command", r#"{"cmd":"step"}"#).await;
    assert_eq!(code, 200);
    let state = json(&body);
    assert_eq!(state["location"]["line"], 4);
    assert_eq!(state["stop_reason"], "step");

    // A seek scrubs the timeline and the state follows.
    let (code, _, body) = post_json(addr, "/api/command", r#"{"cmd":"seek","arg":"103"}"#).await;
    assert_eq!(code, 200);
    assert!(json(&body)["location"]["line"].as_u64().expect("line") >= 6);
    let (_, _, body) = get(addr, "/api/timeline").await;
    assert_eq!(json(&body)["current_step"], 103);

    // Command errors surface as HTTP 400 with an error message.
    let (code, _, body) = post_json(addr, "/api/command", r#"{"cmd":"warp"}"#).await;
    assert_eq!(code, 400);
    assert!(json(&body)["error"]
        .as_str()
        .expect("error")
        .contains("warp"));
}

/// The WebSocket endpoint accepts an upgrade and immediately pushes the
/// current state. Only the handshake and the first text frame are checked;
/// full framing is tungstenite's responsibility, not ours.
#[tokio::test]
async fn websocket_pushes_initial_state() {
    let server = Server::bind(MockBackend::new(), None)
        .await
        .expect("bind ephemeral port");
    let addr = server.local_addr();
    tokio::spawn(server.serve());

    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let handshake = format!(
        "GET /api/ws HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        addr.port()
    );
    stream.write_all(handshake.as_bytes()).await.expect("write");

    // Read until we have the 101 response headers and at least one frame.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    let header_end = loop {
        let n = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("timely response")
            .expect("read");
        assert!(n > 0, "connection closed before upgrade completed");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {head}"
    );

    // First server frame: FIN + text opcode (0x81), unmasked, carrying the
    // initial {"type":"state",...} push.
    while buf.len() < header_end + 4 {
        let n = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("timely frame")
            .expect("read");
        assert!(n > 0, "connection closed before first push");
        buf.extend_from_slice(&chunk[..n]);
    }
    let frame = &buf[header_end..];
    assert_eq!(frame[0], 0x81, "FIN text frame");
    let (len, off) = match frame[1] & 0x7f {
        126 => (u64::from(u16::from_be_bytes([frame[2], frame[3]])), 4),
        127 => (
            u64::from_be_bytes(frame[2..10].try_into().expect("8 bytes")),
            10,
        ),
        n => (u64::from(n), 2),
    };
    let need = header_end + off + usize::try_from(len).expect("payload fits");
    while buf.len() < need {
        let n = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("timely payload")
            .expect("read");
        assert!(n > 0, "connection closed mid-frame");
        buf.extend_from_slice(&chunk[..n]);
    }
    let payload = &buf[header_end + off..need];
    let push: Value = serde_json::from_slice(payload).expect("push is JSON");
    assert_eq!(push["type"], "state");
    assert_eq!(push["state"]["status"], "stopped");
    assert!(push["timeline"]["total_steps"].as_u64().expect("steps") > 0);
}

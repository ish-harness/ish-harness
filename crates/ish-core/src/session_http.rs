//! The HTTP/1.1 listener behind `serve_http`: F's session routes on a TCP port.
//!
//! This is only the transport. Every route, body and error code lives in
//! `ish_engine::http_api::SessionApi`, which this file feeds parsed requests and whose replies it
//! writes: JSON with `Content-Length` (connections are kept alive) or an SSE stream as
//! `Transfer-Encoding: chunked` with `Content-Type: text/event-stream`, `Cache-Control: no-cache`
//! and keepalive comments while the stream is idle. A client that leaves (a failed write, or the
//! socket closing while a stream is open) ends its stream and drops its event cursor; a running
//! turn is not cancelled by that.
//!
//! Not here: webhooks (the existing agent server keeps its own) and CORS.

use ish_data_plane::events::{UiError, UiErrorCode};
use ish_engine::http_api::{ApiReply, ApiRequest, SessionApi};
use ish_engine::sse::{SseNext, SseStream, KEEPALIVE_COMMENT};
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// Largest request head (request line and headers) accepted.
const MAX_HEAD_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct SessionHttpOptions {
    pub host: String,
    /// 0 picks a free port; [`SessionHttpServer::address`] reports the bound one.
    pub port: u16,
    /// When set, every request needs `Authorization: Bearer <token>`.
    pub auth_token: Option<String>,
    /// Largest request body, in bytes.
    pub max_body_bytes: usize,
    /// How long a client may take to send a request head (also the idle time of a kept-alive
    /// connection) and, separately, its body.
    pub head_timeout: Duration,
    /// Idle time on an SSE stream before a keepalive comment is written.
    pub keepalive_interval: Duration,
}

impl Default for SessionHttpOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 0,
            auth_token: None,
            max_body_bytes: 8 * 1024 * 1024,
            head_timeout: Duration::from_secs(30),
            keepalive_interval: Duration::from_secs(15),
        }
    }
}

pub struct SessionHttpServer {
    address: SocketAddr,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct Shared {
    api: SessionApi,
    options: SessionHttpOptions,
    shutdown: CancellationToken,
}

/// Bind and start serving. The returned server accepts until [`SessionHttpServer::close`].
pub async fn start(
    api: SessionApi,
    options: SessionHttpOptions,
) -> Result<SessionHttpServer, String> {
    let listener = TcpListener::bind((options.host.as_str(), options.port))
        .await
        .map_err(|error| {
            format!(
                "cannot listen on {}:{}: {error}",
                options.host, options.port
            )
        })?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("cannot read the bound address: {error}"))?;
    let shutdown = CancellationToken::new();
    let shared = Arc::new(Shared {
        api,
        options,
        shutdown: shutdown.clone(),
    });
    let task = tokio::spawn(accept_loop(listener, shared));
    Ok(SessionHttpServer {
        address,
        shutdown,
        task,
    })
}

impl SessionHttpServer {
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Stop accepting, end the open streams and connections, and free the port.
    pub async fn close(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = shared.shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(serve_connection(stream, shared.clone()));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    // connections watch the same token; give them a moment to finish their last write
    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .is_err()
    {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
}

// ----- parsing -----

struct Head {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    close: bool,
    expect_continue: bool,
}

enum Body {
    Length(usize),
    Chunked,
    None,
}

/// A request the connection cannot continue with.
struct Reject {
    status: u16,
    message: String,
}

impl Reject {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

struct Conn {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    /// Read more bytes into the buffer; `false` at end of stream.
    async fn fill(&mut self) -> std::io::Result<bool> {
        let mut chunk = [0u8; 8192];
        let n = self.stream.read(&mut chunk).await?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n > 0)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_head(raw: &[u8]) -> Result<(Head, Body), Reject> {
    let text =
        std::str::from_utf8(raw).map_err(|_| Reject::new(400, "request head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let (method, target, version) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v), None) if !m.is_empty() => (m, t, v),
        _ => return Err(Reject::new(400, "malformed request line")),
    };
    if !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(Reject::new(400, "malformed method"));
    }
    let http10 = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => return Err(Reject::new(400, "unsupported HTTP version")),
    };
    if !target.starts_with('/') {
        return Err(Reject::new(
            400,
            "the request target must be an absolute path",
        ));
    }
    let target = target.split('#').next().unwrap_or(target);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), Some(query.to_string())),
        None => (target.to_string(), None),
    };
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(Reject::new(400, "folded header lines are not accepted"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(Reject::new(400, "malformed header line"));
        };
        if name.is_empty()
            || name
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(Reject::new(400, "malformed header name"));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let values = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    };
    let connection = values("connection").join(",").to_ascii_lowercase();
    let close = connection.contains("close") || (http10 && !connection.contains("keep-alive"));
    let expect_continue = values("expect")
        .iter()
        .any(|value| value.eq_ignore_ascii_case("100-continue"));
    let transfer = values("transfer-encoding");
    let lengths = values("content-length");
    let body = if !transfer.is_empty() {
        if !lengths.is_empty() {
            return Err(Reject::new(
                400,
                "both Content-Length and Transfer-Encoding",
            ));
        }
        if transfer.len() != 1 || !transfer[0].eq_ignore_ascii_case("chunked") {
            return Err(Reject::new(
                400,
                "only chunked transfer encoding is supported",
            ));
        }
        Body::Chunked
    } else if let Some(first) = lengths.first() {
        if lengths.iter().any(|other| other != first) {
            return Err(Reject::new(400, "conflicting Content-Length headers"));
        }
        let length = first
            .parse::<usize>()
            .map_err(|_| Reject::new(400, "malformed Content-Length"))?;
        Body::Length(length)
    } else {
        Body::None
    };
    Ok((
        Head {
            method: method.to_string(),
            path,
            query,
            headers,
            close,
            expect_continue,
        },
        body,
    ))
}

/// Read the request head. `Ok(None)`: the peer closed between requests.
async fn read_head(conn: &mut Conn, timeout: Duration) -> Result<Option<(Head, Body)>, Reject> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(end) = find(&conn.buf, b"\r\n\r\n") {
            if end + 4 > MAX_HEAD_BYTES {
                return Err(Reject::new(431, "request head too large"));
            }
            let raw: Vec<u8> = conn.buf.drain(..end + 4).collect();
            return parse_head(&raw[..end]).map(Some);
        }
        if conn.buf.len() > MAX_HEAD_BYTES {
            return Err(Reject::new(431, "request head too large"));
        }
        match tokio::time::timeout_at(deadline, conn.fill()).await {
            Err(_) if conn.buf.is_empty() => return Ok(None),
            Err(_) => return Err(Reject::new(408, "timed out reading the request head")),
            Ok(Ok(true)) => {}
            Ok(Ok(false)) if conn.buf.is_empty() => return Ok(None),
            Ok(Ok(false)) => {
                return Err(Reject::new(400, "connection closed inside a request head"))
            }
            Ok(Err(_)) => return Ok(None),
        }
    }
}

async fn read_exact_buffered(conn: &mut Conn, count: usize) -> Result<Vec<u8>, Reject> {
    while conn.buf.len() < count {
        match conn.fill().await {
            Ok(true) => {}
            _ => return Err(Reject::new(400, "connection closed inside a request body")),
        }
    }
    Ok(conn.buf.drain(..count).collect())
}

async fn read_line(conn: &mut Conn) -> Result<String, Reject> {
    loop {
        if let Some(end) = find(&conn.buf, b"\r\n") {
            let line: Vec<u8> = conn.buf.drain(..end + 2).collect();
            return String::from_utf8(line[..end].to_vec())
                .map_err(|_| Reject::new(400, "malformed chunked body"));
        }
        if conn.buf.len() > MAX_HEAD_BYTES {
            return Err(Reject::new(400, "malformed chunked body"));
        }
        match conn.fill().await {
            Ok(true) => {}
            _ => return Err(Reject::new(400, "connection closed inside a request body")),
        }
    }
}

async fn read_body(conn: &mut Conn, body: Body, max: usize) -> Result<Vec<u8>, Reject> {
    match body {
        Body::None => Ok(Vec::new()),
        Body::Length(length) => {
            if length > max {
                return Err(Reject::new(413, format!("request body over {max} bytes")));
            }
            read_exact_buffered(conn, length).await
        }
        Body::Chunked => {
            let mut out = Vec::new();
            loop {
                let line = read_line(conn).await?;
                let size_text = line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(size_text, 16)
                    .map_err(|_| Reject::new(400, "malformed chunk size"))?;
                if size == 0 {
                    // trailers, up to the empty line
                    loop {
                        if read_line(conn).await?.is_empty() {
                            return Ok(out);
                        }
                    }
                }
                if out.len().saturating_add(size) > max {
                    return Err(Reject::new(413, format!("request body over {max} bytes")));
                }
                out.extend(read_exact_buffered(conn, size).await?);
                if !read_exact_buffered(conn, 2).await?.eq(b"\r\n") {
                    return Err(Reject::new(400, "malformed chunk terminator"));
                }
            }
        }
    }
}

// ----- writing -----

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

async fn write_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    close: bool,
    extra: &str,
) -> std::io::Result<()> {
    let payload = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: {}\r\n\r\n",
        reason(status),
        payload.len(),
        if close { "close" } else { "keep-alive" },
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(payload.as_bytes()).await?;
    stream.flush().await
}

async fn write_chunk(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    let chunk = format!("{:x}\r\n{text}\r\n", text.len());
    stream.write_all(chunk.as_bytes()).await?;
    stream.flush().await
}

fn reject_body(code: UiErrorCode, message: &str) -> Value {
    UiError::new(code, message).to_body()
}

/// Constant-time comparison (the length of the longer value is always walked).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u64;
    for index in 0..a.len().max(b.len()) {
        diff |= u64::from(a.get(index).copied().unwrap_or(0) ^ b.get(index).copied().unwrap_or(0));
    }
    diff == 0
}

fn authorized(head: &Head, token: &str) -> bool {
    head.headers
        .iter()
        .filter(|(name, _)| name == "authorization")
        .any(|(_, value)| {
            let mut parts = value.splitn(2, ' ');
            let scheme = parts.next().unwrap_or("");
            let given = parts.next().unwrap_or("").trim();
            scheme.eq_ignore_ascii_case("bearer")
                && constant_time_eq(given.as_bytes(), token.as_bytes())
        })
}

// ----- connections -----

async fn serve_connection(stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nodelay(true);
    let mut conn = Conn {
        stream,
        buf: Vec::new(),
    };
    loop {
        let head = tokio::select! {
            _ = shared.shutdown.cancelled() => return,
            head = read_head(&mut conn, shared.options.head_timeout) => head,
        };
        let (head, body) = match head {
            Ok(Some(parsed)) => parsed,
            Ok(None) => return,
            Err(reject) => {
                let body = reject_body(UiErrorCode::InvalidRequest, &reject.message);
                let _ = write_json(&mut conn.stream, reject.status, &body, true, "").await;
                return;
            }
        };
        if let Some(token) = &shared.options.auth_token {
            if !authorized(&head, token) {
                let body = reject_body(
                    UiErrorCode::AuthRequired,
                    "a valid bearer token is required",
                );
                let _ = write_json(
                    &mut conn.stream,
                    401,
                    &body,
                    true,
                    "WWW-Authenticate: Bearer\r\n",
                )
                .await;
                return;
            }
        }
        if head.expect_continue
            && !matches!(body, Body::None)
            && conn
                .stream
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .is_err()
        {
            return;
        }
        let max = shared.options.max_body_bytes;
        let timeout = shared.options.head_timeout;
        let bytes = match tokio::time::timeout(timeout, read_body(&mut conn, body, max)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(reject)) => {
                let body = reject_body(UiErrorCode::InvalidRequest, &reject.message);
                let _ = write_json(&mut conn.stream, reject.status, &body, true, "").await;
                return;
            }
            Err(_) => {
                let body = reject_body(
                    UiErrorCode::InvalidRequest,
                    "timed out reading the request body",
                );
                let _ = write_json(&mut conn.stream, 408, &body, true, "").await;
                return;
            }
        };
        let close = head.close;
        let request = ApiRequest {
            method: head.method,
            path: head.path,
            query: head.query,
            headers: head.headers,
            body: bytes,
        };
        let reply = tokio::select! {
            _ = shared.shutdown.cancelled() => return,
            reply = shared.api.handle(request) => reply,
        };
        let outcome = match reply {
            ApiReply::Json { status, body } => {
                write_json(&mut conn.stream, status, &body, close, "").await
            }
            ApiReply::NotMine => {
                let body = reject_body(UiErrorCode::InvalidRequest, "no such route");
                write_json(&mut conn.stream, 404, &body, close, "").await
            }
            ApiReply::Sse(stream) => {
                if !stream_sse(&mut conn, stream, &shared).await {
                    return;
                }
                Ok(())
            }
        };
        if outcome.is_err() || close {
            return;
        }
    }
}

/// Write an SSE stream. `true`: the stream completed and the connection may serve another request.
async fn stream_sse(conn: &mut Conn, mut stream: SseStream, shared: &Shared) -> bool {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
                Transfer-Encoding: chunked\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\n\r\n";
    if conn.stream.write_all(head.as_bytes()).await.is_err() || conn.stream.flush().await.is_err() {
        return false;
    }
    let keepalive = shared.options.keepalive_interval;
    let mut scratch = [0u8; 1024];
    loop {
        tokio::select! {
            _ = shared.shutdown.cancelled() => {
                let _ = conn.stream.write_all(b"0\r\n\r\n").await;
                return false;
            }
            // a client that left: end of file or a read error (bytes it sends meanwhile are kept
            // for its next request)
            read = conn.stream.read(&mut scratch) => match read {
                Ok(0) | Err(_) => return false,
                Ok(n) => conn.buf.extend_from_slice(&scratch[..n]),
            },
            next = stream.next_frame_timeout(keepalive) => {
                let written = match next {
                    SseNext::Frame(frame) => write_chunk(&mut conn.stream, &frame.to_wire()).await,
                    SseNext::Keepalive => write_chunk(&mut conn.stream, KEEPALIVE_COMMENT).await,
                    SseNext::End => {
                        return conn.stream.write_all(b"0\r\n\r\n").await.is_ok()
                            && conn.stream.flush().await.is_ok();
                    }
                };
                if written.is_err() {
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ish_data_plane::tool_backend::ToolBackend;
    use ish_data_plane::types::{ChatMessage, ModelResponse};
    use ish_engine::http_api::ApiPolicy;
    use ish_engine::session::{
        ProcessJobs, SessionFactory, SessionHost, SessionHostConfig, SessionStore, TurnAgent,
        TurnBuild,
    };
    use ish_engine::{ModelBackend, RunnerConfig};
    use serde_json::json;

    fn reply(content: Option<&str>, calls: Vec<Value>) -> ModelResponse {
        serde_json::from_value(json!({
            "content": content,
            "tool_calls": calls,
            "prompt_tokens": 10, "cached_prompt_tokens": 0, "cache_write_tokens": 0,
            "completion_tokens": 5, "reasoning_tokens": 0, "total_tokens": 15,
            "latency_ms": 0.0, "provider": "mock", "model": "mock",
            "estimated_cost_usd": null
        }))
        .expect("model response")
    }

    struct Script(parking_lot::Mutex<Vec<ModelResponse>>);

    #[async_trait]
    impl ModelBackend for Script {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            let mut script = self.0.lock();
            Ok(if script.is_empty() {
                reply(Some("done"), vec![])
            } else {
                script.remove(0)
            })
        }
    }

    struct Bash;

    #[async_trait]
    impl ToolBackend for Bash {
        fn name(&self) -> &str {
            "bash"
        }
        fn description(&self) -> &str {
            "runs a command"
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("ran".into())
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type": "object", "properties": {"command": {"type": "string"}}}))
        }
    }

    struct Factory(Arc<Script>);

    impl SessionFactory for Factory {
        fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            Ok(TurnAgent {
                model: self.0.clone(),
                tools: vec![Arc::new(Bash)],
                config: RunnerConfig::default(),
                system_prompt: None,
            })
        }
    }

    fn host(script: Vec<ModelResponse>) -> ish_engine::session::SessionHost {
        SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: Arc::new(Factory(Arc::new(Script(parking_lot::Mutex::new(script))))),
            jobs: ProcessJobs::new(),
        })
    }

    async fn serve(
        script: Vec<ModelResponse>,
        tweak: impl FnOnce(&mut SessionHttpOptions),
    ) -> (SessionHttpServer, SessionHost) {
        let host = host(script);
        let api = SessionApi::new(host.clone(), ApiPolicy::default());
        let mut options = SessionHttpOptions::default();
        tweak(&mut options);
        (start(api, options).await.unwrap(), host)
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Ev {
        id: Option<u64>,
        event: String,
        data: Value,
    }

    struct Response {
        status: u16,
        headers: Vec<(String, String)>,
        body: Value,
    }

    impl Response {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    /// A tiny HTTP/1.1 client over a raw socket.
    struct Client {
        stream: TcpStream,
        buf: Vec<u8>,
        sse_text: String,
        events: std::collections::VecDeque<Ev>,
        keepalives: usize,
    }

    impl Client {
        async fn connect(address: SocketAddr) -> Self {
            Self {
                stream: TcpStream::connect(address).await.unwrap(),
                buf: Vec::new(),
                sse_text: String::new(),
                events: Default::default(),
                keepalives: 0,
            }
        }

        async fn send_raw(&mut self, bytes: &[u8]) {
            self.stream.write_all(bytes).await.unwrap();
        }

        async fn send(
            &mut self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<&str>,
        ) {
            let mut text = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
            for (name, value) in headers {
                text.push_str(&format!("{name}: {value}\r\n"));
            }
            if let Some(body) = body {
                text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
            } else {
                text.push_str("\r\n");
            }
            self.send_raw(text.as_bytes()).await;
        }

        async fn fill(&mut self) -> bool {
            let mut chunk = [0u8; 4096];
            let n = tokio::time::timeout(Duration::from_secs(20), self.stream.read(&mut chunk))
                .await
                .expect("the server answers in time")
                .unwrap_or(0);
            self.buf.extend_from_slice(&chunk[..n]);
            n > 0
        }

        async fn line(&mut self) -> String {
            loop {
                if let Some(end) = find(&self.buf, b"\r\n") {
                    let line: Vec<u8> = self.buf.drain(..end + 2).collect();
                    return String::from_utf8(line[..end].to_vec()).unwrap();
                }
                assert!(self.fill().await, "connection closed mid-line");
            }
        }

        async fn head(&mut self) -> (u16, Vec<(String, String)>) {
            let status_line = self.line().await;
            let status = status_line.split(' ').nth(1).unwrap().parse().unwrap();
            let mut headers = Vec::new();
            loop {
                let line = self.line().await;
                if line.is_empty() {
                    return (status, headers);
                }
                let (name, value) = line.split_once(':').unwrap();
                headers.push((name.to_string(), value.trim().to_string()));
            }
        }

        async fn response(&mut self) -> Response {
            let (status, headers) = self.head().await;
            let length: usize = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.parse().unwrap())
                .expect("a JSON reply has Content-Length");
            while self.buf.len() < length {
                assert!(self.fill().await);
            }
            let body: Vec<u8> = self.buf.drain(..length).collect();
            Response {
                status,
                headers,
                body: serde_json::from_slice(&body).unwrap(),
            }
        }

        async fn call(&mut self, method: &str, path: &str, body: Option<Value>) -> Response {
            self.call_with(method, path, &[], body).await
        }

        async fn call_with(
            &mut self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<Value>,
        ) -> Response {
            let text = body.map(|b| b.to_string());
            self.send(method, path, headers, text.as_deref()).await;
            self.response().await
        }

        /// One chunk of a chunked body; `None` at the terminating chunk.
        async fn chunk(&mut self) -> Option<String> {
            let size = usize::from_str_radix(self.line().await.trim(), 16).unwrap();
            if size == 0 {
                assert_eq!(self.line().await, "");
                return None;
            }
            while self.buf.len() < size + 2 {
                assert!(self.fill().await);
            }
            let data: Vec<u8> = self.buf.drain(..size + 2).collect();
            assert_eq!(&data[size..], b"\r\n");
            Some(String::from_utf8(data[..size].to_vec()).unwrap())
        }

        /// The next SSE event; `None` when the stream ended.
        async fn event(&mut self) -> Option<Ev> {
            loop {
                if let Some(event) = self.events.pop_front() {
                    return Some(event);
                }
                let chunk = self.chunk().await?;
                self.sse_text.push_str(&chunk);
                while let Some(end) = self.sse_text.find("\n\n") {
                    let block: String = self.sse_text.drain(..end + 2).collect();
                    let (mut id, mut event, mut data) = (None, None, Vec::new());
                    let mut comment = false;
                    for line in block.lines() {
                        if line.starts_with(':') {
                            comment = true;
                        } else if let Some(v) = line.strip_prefix("id: ") {
                            id = Some(v.parse().unwrap());
                        } else if let Some(v) = line.strip_prefix("event: ") {
                            event = Some(v.to_string());
                        } else if let Some(v) = line.strip_prefix("data: ") {
                            data.push(v.to_string());
                        }
                    }
                    if comment && event.is_none() {
                        self.keepalives += 1;
                        continue;
                    }
                    self.events.push_back(Ev {
                        id,
                        event: event.expect("event name"),
                        data: serde_json::from_str(&data.join("\n")).unwrap(),
                    });
                }
            }
        }

        async fn events_until(&mut self, kind: &str) -> Vec<Ev> {
            let mut out = Vec::new();
            loop {
                let event = self.event().await.expect("stream open until the event");
                let done = event.event == kind;
                out.push(event);
                if done {
                    return out;
                }
            }
        }

        async fn open_sse(
            &mut self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<Value>,
        ) {
            let text = body.map(|b| b.to_string());
            self.send(method, path, headers, text.as_deref()).await;
            let (status, head) = self.head().await;
            assert_eq!(status, 200);
            let get = |name: &str| {
                head.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.to_ascii_lowercase())
            };
            assert_eq!(get("content-type").as_deref(), Some("text/event-stream"));
            assert_eq!(get("cache-control").as_deref(), Some("no-cache"));
            assert_eq!(get("transfer-encoding").as_deref(), Some("chunked"));
        }
    }

    fn ids(events: &[Ev]) -> Vec<u64> {
        events.iter().map(|e| e.id.unwrap()).collect()
    }

    fn range(first: u64, count: usize) -> Vec<u64> {
        (first..first + count as u64).collect()
    }

    async fn new_session(client: &mut Client, options: Value) -> String {
        let response = client
            .call("POST", "/api/sessions", Some(json!({"options": options})))
            .await;
        assert_eq!(response.status, 200, "{}", response.body);
        response.body["session_id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn port_zero_reports_the_bound_address_and_close_frees_it() {
        let (server, _) = serve(vec![], |_| {}).await;
        let address = server.address();
        assert_ne!(address.port(), 0);
        assert!(address.ip().is_loopback());
        let mut client = Client::connect(address).await;
        assert_eq!(
            client
                .call("GET", "/api/sessions/nope/config", None)
                .await
                .status,
            404
        );
        // an open stream does not keep the server from closing
        let id = new_session(&mut client, json!({})).await;
        let mut watcher = Client::connect(address).await;
        watcher
            .open_sse("GET", &format!("/api/sessions/{id}/events"), &[], None)
            .await;
        tokio::time::timeout(Duration::from_secs(10), server.close())
            .await
            .expect("close returns");
        // the stream was ended with its terminating chunk
        assert_eq!(watcher.event().await, None);
        // the port is free again
        let again = TcpListener::bind(address)
            .await
            .expect("the port is free after close");
        drop(again);
        let (second, _) = serve(vec![], |o| o.port = address.port()).await;
        assert_eq!(second.address(), address);
        second.close().await;
        // two servers on port 0 get different ports
        let (a, _) = serve(vec![], |_| {}).await;
        let (b, _) = serve(vec![], |_| {}).await;
        assert_ne!(a.address().port(), b.address().port());
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn a_bearer_token_is_required_when_configured() {
        let (server, _) = serve(vec![], |o| o.auth_token = Some("s3cret".into())).await;
        let address = server.address();
        let mut client = Client::connect(address).await;
        for headers in [
            vec![],
            vec![("Authorization", "Bearer wrong")],
            vec![("Authorization", "Bearer s3cre")],
            vec![("Authorization", "Bearer s3cret2")],
            vec![("Authorization", "Basic s3cret")],
            vec![("Authorization", "s3cret")],
        ] {
            let mut client = Client::connect(address).await;
            let response = client
                .call_with("POST", "/api/sessions", &headers, Some(json!({})))
                .await;
            assert_eq!(response.status, 401, "{headers:?}");
            assert_eq!(response.body["code"], "auth_required");
            assert_eq!(response.header("www-authenticate"), Some("Bearer"));
        }
        // routes outside the API need it too
        assert_eq!(client.call("GET", "/nope", None).await.status, 401);
        let mut client = Client::connect(address).await;
        let ok = client
            .call_with(
                "POST",
                "/api/sessions",
                &[("Authorization", "Bearer s3cret")],
                Some(json!({})),
            )
            .await;
        assert_eq!(ok.status, 200);
        let ok = client
            .call_with("GET", "/nope", &[("authorization", "bearer s3cret")], None)
            .await;
        assert_eq!(ok.status, 404, "the scheme name is case-insensitive");
        server.close().await;
    }

    #[test]
    fn constant_time_comparison_agrees_with_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
    }

    #[tokio::test]
    async fn a_prompt_streams_over_sse_and_the_connection_serves_the_next_request() {
        let (server, _) = serve(
            vec![
                reply(
                    None,
                    vec![json!({"id": "c1", "name": "bash", "arguments": {"command": "ls"}})],
                ),
                reply(Some("listed"), vec![]),
            ],
            |_| {},
        )
        .await;
        let mut client = Client::connect(server.address()).await;
        let id = new_session(&mut client, json!({})).await;
        client
            .open_sse(
                "POST",
                &format!("/api/sessions/{id}/prompt"),
                &[],
                Some(json!({"text": "ls"})),
            )
            .await;
        let mut events = Vec::new();
        while let Some(event) = client.event().await {
            events.push(event);
        }
        assert_eq!(ids(&events), range(1, events.len()));
        let kinds: Vec<&str> = events.iter().map(|e| e.event.as_str()).collect();
        assert_eq!(kinds.first(), Some(&"turn_start"));
        assert_eq!(kinds.last(), Some(&"turn_end"));
        assert!(
            kinds.contains(&"tool_start")
                && kinds.contains(&"tool_end")
                && kinds.contains(&"token")
        );
        for event in &events {
            assert_eq!(event.data["sequence"].as_u64(), event.id);
            assert_eq!(event.data["kind"], event.event.as_str());
            assert_eq!(event.data["session_id"], id.as_str());
        }
        assert_eq!(
            events.last().unwrap().data["payload"]["stop_reason"],
            "end_turn"
        );
        // the same connection answers the next request (keep-alive after the stream)
        let config = client
            .call("GET", &format!("/api/sessions/{id}/config"), None)
            .await;
        assert_eq!(config.status, 200);
        assert_eq!(config.header("content-type"), Some("application/json"));
        assert_eq!(config.header("connection"), Some("keep-alive"));
        // a second prompt continues the session's numbering
        client
            .open_sse(
                "POST",
                &format!("/api/sessions/{id}/prompt"),
                &[],
                Some(json!({"text": "again"})),
            )
            .await;
        let mut second = Vec::new();
        while let Some(event) = client.event().await {
            second.push(event);
        }
        assert_eq!(ids(&second), range(events.len() as u64 + 1, second.len()));
        server.close().await;
    }

    #[tokio::test]
    async fn a_dropped_stream_resumes_with_last_event_id_over_the_socket() {
        let (server, host) = serve(
            vec![
                reply(
                    None,
                    vec![json!({"id": "c1", "name": "bash", "arguments": {"command": "ls"}})],
                ),
                reply(Some("ok"), vec![]),
            ],
            |_| {},
        )
        .await;
        let address = server.address();
        let mut control = Client::connect(address).await;
        let id = new_session(&mut control, json!({"mode": "ask"})).await;
        let mut first = Client::connect(address).await;
        first
            .open_sse(
                "POST",
                &format!("/api/sessions/{id}/prompt"),
                &[],
                Some(json!({"text": "go"})),
            )
            .await;
        let head = first.events_until("permission_requested").await;
        assert_eq!(ids(&head), range(1, head.len()));
        let n = head.last().unwrap().id.unwrap();
        let request_id = head.last().unwrap().data["payload"]["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        drop(first); // the connection drops mid-turn

        // the server notices the client left and lets go of its reader; the turn goes on
        let session = host.session(&id).unwrap();
        for _ in 0..100 {
            if session.open_cursors() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            session.open_cursors(),
            0,
            "the dropped client's cursor was released"
        );
        assert!(
            session.turn_running(),
            "a dropped stream does not cancel the turn"
        );

        let mut again = Client::connect(address).await;
        again
            .open_sse(
                "GET",
                &format!("/api/sessions/{id}/events"),
                &[("Last-Event-ID", &(n - 1).to_string())],
                None,
            )
            .await;
        let replayed = again.event().await.unwrap();
        assert_eq!(
            (replayed.id, replayed.event.as_str()),
            (Some(n), "permission_requested")
        );
        let answer = control
            .call(
                "POST",
                &format!("/api/sessions/{id}/permissions/{request_id}"),
                Some(json!({"option_id": "allow_once"})),
            )
            .await;
        assert_eq!((answer.status, answer.body), (200, json!({})));
        let mut rest = again.events_until("turn_end").await;
        rest.insert(0, replayed);
        assert_eq!(ids(&rest), range(n, rest.len()), "no gap, no repeat");
        let log = host.stored_events(&id, 0).unwrap();
        assert_eq!(
            log.last().unwrap().sequence,
            rest.last().unwrap().id.unwrap()
        );
        // `after=` is the same resume
        let mut query = Client::connect(address).await;
        query
            .open_sse(
                "GET",
                &format!("/api/sessions/{id}/events?after={}", n + 1),
                &[],
                None,
            )
            .await;
        assert_eq!(query.event().await.unwrap().id, Some(n + 2));
        server.close().await;
    }

    #[tokio::test]
    async fn idle_streams_get_keepalive_comments() {
        let (server, _) = serve(vec![], |o| o.keepalive_interval = Duration::from_millis(40)).await;
        let mut client = Client::connect(server.address()).await;
        let id = new_session(&mut client, json!({})).await;
        let mut watcher = Client::connect(server.address()).await;
        watcher
            .open_sse("GET", &format!("/api/sessions/{id}/events"), &[], None)
            .await;
        // read raw chunks: nothing is happening, so comments arrive
        let first = watcher.chunk().await.unwrap();
        let second = watcher.chunk().await.unwrap();
        assert_eq!(first, KEEPALIVE_COMMENT);
        assert_eq!(second, KEEPALIVE_COMMENT);
        // an event after the comments still arrives intact
        client
            .call(
                "PUT",
                &format!("/api/sessions/{id}/mode"),
                Some(json!({"mode": "ask"})),
            )
            .await;
        let event = watcher.event().await.unwrap();
        assert_eq!((event.id, event.event.as_str()), (Some(1), "mode_changed"));
        server.close().await;
    }

    #[tokio::test]
    async fn unknown_routes_and_malformed_requests_answer_with_codes() {
        let (server, _) = serve(vec![], |o| o.max_body_bytes = 256).await;
        let address = server.address();
        let mut client = Client::connect(address).await;
        let response = client.call("GET", "/nope", None).await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (404, json!("invalid_request"))
        );
        let response = client.call("GET", "/api/sessions/x/nope", None).await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (404, json!("invalid_request"))
        );
        let response = client
            .call("GET", "/api/sessions/missing/config", None)
            .await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (404, json!("session_not_found"))
        );
        let response = client.call("GET", "/api/sessions", None).await;
        assert_eq!(
            response.status, 405,
            "the legacy list route is ish-server only"
        );
        let response = client.call("DELETE", "/api/sessions/x/jobs/j", None).await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (404, json!("session_not_found"))
        );
        // malformed JSON in the body
        client
            .send("POST", "/api/sessions", &[], Some("{nope"))
            .await;
        let response = client.response().await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (400, json!("invalid_request"))
        );
        // percent-encoded ids and a query string reach the API
        let id = new_session(&mut client, json!({})).await;
        let response = client
            .call("GET", &format!("/api/sessions/{id}/config?x=1"), None)
            .await;
        assert_eq!(response.status, 200);

        // garbage: a 400 and the connection closes
        let mut bad = Client::connect(address).await;
        bad.send_raw(b"this is not http\r\n\r\n").await;
        let response = bad.response().await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (400, json!("invalid_request"))
        );
        assert!(!bad.fill().await, "the server closed the connection");
        // an oversized head
        let mut huge = Client::connect(address).await;
        let filler = "a".repeat(20_000);
        huge.send_raw(
            format!("GET /api/sessions/x/config HTTP/1.1\r\nX-Fill: {filler}\r\n\r\n").as_bytes(),
        )
        .await;
        assert_eq!(huge.response().await.status, 431);
        // an oversized body is refused before it is read
        let mut big = Client::connect(address).await;
        big.send_raw(b"POST /api/sessions HTTP/1.1\r\nContent-Length: 100000\r\n\r\n")
            .await;
        let response = big.response().await;
        assert_eq!(
            (response.status, response.body["code"].clone()),
            (413, json!("invalid_request"))
        );
        // conflicting framing
        let mut both = Client::connect(address).await;
        both.send_raw(b"POST /api/sessions HTTP/1.1\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}").await;
        assert_eq!(both.response().await.status, 400);
        // an unsupported version
        let mut old = Client::connect(address).await;
        old.send_raw(b"GET /api/sessions/x/config HTTP/2.0\r\n\r\n")
            .await;
        assert_eq!(old.response().await.status, 400);
        server.close().await;
    }

    #[tokio::test]
    async fn chunked_request_bodies_and_http_one_zero_connections() {
        let (server, _) = serve(vec![], |_| {}).await;
        let mut client = Client::connect(server.address()).await;
        // {"options":{"mode":"ask"}} in three chunks with an extension and a trailer
        let body = r#"{"options":{"mode":"ask"}}"#;
        let (a, b) = body.split_at(10);
        let (b, c) = b.split_at(7);
        let request = format!(
            "POST /api/sessions HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n{:x};ext=1\r\n{a}\r\n{:x}\r\n{b}\r\n{:x}\r\n{c}\r\n0\r\nX-Trailer: 1\r\n\r\n",
            a.len(),
            b.len(),
            c.len()
        );
        client.send_raw(request.as_bytes()).await;
        let response = client.response().await;
        assert_eq!(response.status, 200, "{}", response.body);
        let id = response.body["session_id"].as_str().unwrap().to_string();
        let mode = client
            .call(
                "PUT",
                &format!("/api/sessions/{id}/mode"),
                Some(json!({"mode": "readonly"})),
            )
            .await;
        assert_eq!(mode.body, json!({"mode": "readonly"}));
        // expect: 100-continue
        client
            .send_raw(
                b"POST /api/sessions HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n",
            )
            .await;
        assert_eq!(client.line().await, "HTTP/1.1 100 Continue");
        assert_eq!(client.line().await, "");
        client.send_raw(b"{}").await;
        assert_eq!(client.response().await.status, 200);
        // HTTP/1.0 closes after the reply
        let mut old = Client::connect(server.address()).await;
        old.send_raw(b"GET /api/sessions/x/config HTTP/1.0\r\n\r\n")
            .await;
        let response = old.response().await;
        assert_eq!(response.header("connection"), Some("close"));
        assert!(!old.fill().await);
        server.close().await;
    }
}

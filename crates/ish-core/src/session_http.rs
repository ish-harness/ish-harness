//! The HTTP/1.1 listener behind `serve_http`: the session routes on a TCP port.
//!
//! This is only the transport. Every route, body and error code lives in
//! `ish_engine::http_api::SessionApi`, which this file feeds parsed requests and whose replies it
//! writes: JSON with `Content-Length` (connections are kept alive) or an SSE stream as
//! `Transfer-Encoding: chunked` (to an HTTP/1.0 client unchunked, ended by the close) with `Content-Type: text/event-stream`, `Cache-Control: no-cache`
//! and keepalive comments while the stream is idle. A client that leaves (a failed write, or the
//! socket closing while a stream is open) ends its stream and drops its event cursor; a running
//! turn is not cancelled by that.
//!
//! Each request head passes the browser guard ([`ish_engine::http_api::guard_request`]) before its
//! body is read: on a loopback bind the Host must name this server, an `Origin` other than the
//! server's own is refused (no CORS is granted, preflights included), a browser's
//! `Sec-Fetch-Site` other than `same-origin` is refused (`none`, a typed URL, only on GETs, which
//! all read), and a body must be `application/json`. So a web page in the user's browser cannot reach the API, by a plain
//! cross-site request or by DNS rebinding, with or without a token.
//!
//! Not here: the webhook of a request that waits for the user (`ffi::webhook`).

use crate::http_head::{
    asks_head, HeadScanner, LineRefusal, LineScanner, Refusal, RequestHead, BARE_LINE_BREAK,
    CLOSED_INSIDE_HEAD, MAX_CHUNK_LINE_BYTES, MAX_HEAD_BYTES,
};
use futures::FutureExt;
use ish_data_plane::events::{UiError, UiErrorCode};
use ish_data_plane::protocols::{
    check_http_auth_token, http_bearer_matches, http_chunk_size, http_expects_continue,
    http_field_line, http_request_body_framing, ChunkSizeError, HttpRequestBody,
};
use ish_engine::http_api::{guard_request, ApiReply, ApiRequest, SessionApi};
use ish_engine::sse::{SseNext, SseStream, KEEPALIVE_COMMENT};
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// Default of [`SessionHttpOptions::max_connections`], shared by the agent HTTP server
/// (`ffi::http_listener`).
pub(crate) const DEFAULT_MAX_CONNECTIONS: usize = 256;
/// Largest `max_connections` either server accepts. A connection costs up to three descriptors
/// (the agent server's) and a task or thread, so this many fit in the 65,536 descriptors servers
/// are commonly given; a process allowed fewer runs out first, and accepting then waits.
pub(crate) const MAX_CONNECTIONS_LIMIT: usize = 10_000;
/// Longest timeout or keepalive interval either server accepts, in seconds: 24 hours, as for
/// `handler_timeout_ms`.
pub(crate) const MAX_TIMEOUT_SECONDS: f64 = 86_400.0;
/// After a refusal sent before the request was read whole, how long and how much of what the
/// client still sends is read and discarded before the socket closes (see [`linger_close`]).
pub(crate) const LINGER_TIME: Duration = Duration::from_secs(2);
pub(crate) const LINGER_BYTES: usize = 1024 * 1024;
/// Connections over the cap answered 503 at once (each holds a task or thread for up to
/// [`LINGER_TIME`]); a connection beyond them is closed without an answer, so a flood of
/// connections cannot grow the refusal work without bound.
pub(crate) const MAX_REFUSALS: usize = 16;
/// The refusal message of a connection over the cap and of a stream over its share.
pub(crate) const TOO_MANY_CONNECTIONS: &str =
    "the server is serving its maximum number of connections";
/// A request both local servers refuse, and the reason each gives.
#[cfg(test)]
pub(crate) struct RefusedRequest {
    pub status: u16,
    pub session: String,
    pub agent: String,
    pub raw: String,
}

/// The requests both local servers refuse: a head or a chunked body two parsers could read
/// differently, a head or a line over its limit, and an expectation other than `100-continue`.
/// `path` is a POST route of the server that accepts the body `{}`, the body each of them carries,
/// so only its own refusal answers a request. Both servers' tests send every one and compare the
/// reason, so the two cannot drift apart.
#[cfg(test)]
pub(crate) fn refused_requests(path: &str) -> Vec<RefusedRequest> {
    let head = |reason: &str, raw: String| RefusedRequest {
        status: 400,
        session: reason.to_string(),
        agent: format!("Malformed HTTP request: {reason}"),
        raw,
    };
    let same = |status: u16, reason: &str, raw: String| RefusedRequest {
        status,
        session: reason.to_string(),
        agent: reason.to_string(),
        raw,
    };
    let chunks = |reason: &str, body: &str| {
        RefusedRequest {
        status: 400,
        session: reason.to_string(),
        agent: "Invalid chunked request body".to_string(),
        raw: format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{body}"),
    }
    };
    // a request with `headers` after the ordinary ones, and a body
    let with = |headers: &str, body: &str| {
        format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{headers}\r\n\r\n{body}")
    };
    let line = |line: &str| {
        format!("{line}\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}")
    };
    const CHUNKED: &str = "2\r\n{}\r\n0\r\n\r\n";
    const LENGTH: &str = "Invalid Content-Length";
    const CODING: &str = "Unsupported Transfer-Encoding";
    const TARGET: &str = "a control character or a fragment in the request target";
    vec![
        // a line break other than CRLF in the head
        head(
            BARE_LINE_BREAK,
            with("X: a\nTransfer-Encoding: chunked", CHUNKED),
        ),
        head(
            BARE_LINE_BREAK,
            with("Content-Length: 2", "{}").replace("\r\n", "\n"),
        ),
        head(BARE_LINE_BREAK, with("X: a\rb\r\nContent-Length: 2", "{}")),
        // and in a chunked body: a size line, its extension, a trailer
        chunks(BARE_LINE_BREAK, "2\n{}\r\n0\r\n\r\n"),
        chunks(BARE_LINE_BREAK, "2;x\n{}\r\n0\r\n\r\n"),
        chunks(BARE_LINE_BREAK, "2\r\n{}\r\n0\r\nX: a\rb\r\n\r\n"),
        chunks("malformed chunk terminator", "2\r\n{}\n0\r\n\r\n"),
        // a chunk size with a sign, other whitespace, or a control character in its extension
        chunks("malformed chunk size", "+2\r\n{}\r\n0\r\n\r\n"),
        chunks("malformed chunk size", "\u{b}2\r\n{}\r\n0\r\n\r\n"),
        chunks("malformed chunk size", "2;\u{7f}\r\n{}\r\n0\r\n\r\n"),
        // a size line over its limit, even when it arrives whole
        chunks(
            "malformed chunked body",
            &format!(
                "2;{}\r\n{{}}\r\n0\r\n\r\n",
                "x".repeat(MAX_CHUNK_LINE_BYTES)
            ),
        ),
        // whitespace other than SP and HTAB around a framing value
        same(
            400,
            CODING,
            with("Transfer-Encoding: \u{a0}chunked", CHUNKED),
        ),
        same(400, LENGTH, with("Content-Length: \u{85}2", "{}")),
        head(
            "malformed header value",
            with("Transfer-Encoding: \u{b}chunked", CHUNKED),
        ),
        head(
            "malformed header value",
            with("Content-Length: \u{c}2", "{}"),
        ),
        // a header name that is not a token, a control character in a value
        head(
            "malformed header name",
            with("Content-Length\u{a0}: 2", "{}"),
        ),
        head(
            "malformed header value",
            with("X: a\u{0}b\r\nContent-Length: 2", "{}"),
        ),
        head(
            "malformed header value",
            with("X: a\u{7f}\r\nContent-Length: 2", "{}"),
        ),
        // the request line
        head("malformed method", line(&format!("post {path} HTTP/1.1"))),
        head(
            "unsupported HTTP version",
            line(&format!("POST {path} HTTP/1.2")),
        ),
        head(TARGET, line(&format!("POST {path}?a\tb HTTP/1.1"))),
        head(TARGET, line(&format!("POST {path}?a\u{0}b HTTP/1.1"))),
        head(TARGET, line(&format!("POST {path}?#a HTTP/1.1"))),
        head(
            "the request target must be an absolute path or an http URL",
            line(&format!("POST {} HTTP/1.1", &path[1..])),
        ),
        same(
            431,
            crate::http_head::HEAD_TOO_LARGE,
            with(
                &format!("X: {}\r\nContent-Length: 2", "a".repeat(MAX_HEAD_BYTES)),
                "{}",
            ),
        ),
        // HTTP/1.0 has no transfer codings
        same(
            400,
            "Transfer-Encoding is not accepted on an HTTP/1.0 request",
            with("Transfer-Encoding: chunked", CHUNKED).replace("HTTP/1.1", "HTTP/1.0"),
        ),
        // only 100-continue is met
        same(
            417,
            "only Expect: 100-continue is supported",
            with("Expect: gzip\r\nContent-Length: 2", "{}"),
        ),
    ]
}

/// Requests both local servers accept (200) with the body `{}`: the readings a refusal above must
/// not take with it.
#[cfg(test)]
pub(crate) fn accepted_requests(path: &str) -> Vec<String> {
    let rest = "Host: localhost\r\nContent-Type: application/json\r\nConnection: close\r\n";
    let sized = "Content-Length: 2\r\n\r\n{}";
    vec![
        // empty lines before the request line
        format!("\r\n\r\nPOST {path} HTTP/1.1\r\n{rest}{sized}"),
        // an absolute target, whose host replaces the Host header
        format!("POST http://localhost{path} HTTP/1.1\r\n{rest}{sized}").replace("Host: localhost", "Host: other.example"),
        // a URL inside a query
        format!("POST {path}?u=http://a/b HTTP/1.1\r\n{rest}{sized}"),
        // a header past 16 KiB
        format!("POST {path} HTTP/1.1\r\nX: {}\r\n{rest}{sized}", "a".repeat(20_000)),
        // a chunk extension and a trailer
        format!("POST {path} HTTP/1.1\r\n{rest}Transfer-Encoding: chunked\r\n\r\n2 ;x=1\r\n{{}}\r\n0\r\nX: 1\r\n\r\n"),
    ]
}

pub(crate) const TOO_MANY_STREAMS: &str =
    "the server is serving its maximum number of event streams; requests that are not streams are still served";

/// How many of `max_connections` may be long-lived event streams: all but an eighth (at least
/// one) kept for short requests, so a server full of open streams still answers the requests that
/// control or close them. 256 connections: 224 streams.
pub(crate) fn stream_share(max_connections: usize) -> usize {
    max_connections.saturating_sub((max_connections / 8).max(1))
}

/// [`linger_close`] for a blocking socket (`ffi::http_listener`); `stopping` ends it early.
pub(crate) fn linger_close_blocking(socket: &std::net::TcpStream, stopping: &dyn Fn() -> bool) {
    use std::io::Read;
    let _ = socket.shutdown(std::net::Shutdown::Write);
    let deadline = std::time::Instant::now() + LINGER_TIME;
    let mut scratch = [0u8; 8192];
    let mut drained = 0;
    while drained < LINGER_BYTES && !stopping() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero()
            || socket
                .set_read_timeout(Some(left.min(Duration::from_millis(100))))
                .is_err()
        {
            break;
        }
        match (&mut &*socket).read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionHttpOptions {
    pub host: String,
    /// 0 picks a free port; [`SessionHttpServer::address`] reports the bound one.
    pub port: u16,
    /// When set, every request needs `Authorization: Bearer <token>`.
    pub auth_token: Option<String>,
    /// Largest request body, in bytes.
    pub max_body_bytes: usize,
    /// How long a client may take to send one request, head and body, from its first byte (also
    /// the idle time of a kept-alive connection).
    pub head_timeout: Duration,
    /// Idle time on an SSE stream before a keepalive comment is written.
    pub keepalive_interval: Duration,
    /// How long one write to a client may take; a client that stops reading is dropped after it.
    pub write_timeout: Duration,
    /// Connections served at once; one more is answered 503 and closed. Event streams may hold
    /// at most [`stream_share`] of them, so short requests always have room.
    pub max_connections: usize,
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
            write_timeout: Duration::from_secs(30),
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

pub struct SessionHttpServer {
    address: SocketAddr,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    /// The API, whose sessions the server closes when it closes.
    api: SessionApi,
}

struct Shared {
    api: SessionApi,
    /// The bound address: the browser guard's notion of "this server".
    address: SocketAddr,
    options: SessionHttpOptions,
    shutdown: CancellationToken,
    /// Slots of open connections (the connection cap).
    connections: Arc<tokio::sync::Semaphore>,
    /// Slots of open event streams ([`stream_share`] of the connection cap).
    streams: Arc<tokio::sync::Semaphore>,
    /// Slots of 503 refusals in progress ([`MAX_REFUSALS`]).
    refusals: Arc<tokio::sync::Semaphore>,
}

/// Bind and start serving. The returned server accepts until [`SessionHttpServer::close`].
pub async fn start(
    api: SessionApi,
    options: SessionHttpOptions,
) -> Result<SessionHttpServer, String> {
    if let Some(token) = options.auth_token.as_deref() {
        check_http_auth_token(token).map_err(|problem| format!("auth_token {problem}"))?;
    }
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
        api: api.clone(),
        address,
        connections: Arc::new(tokio::sync::Semaphore::new(options.max_connections)),
        streams: Arc::new(tokio::sync::Semaphore::new(stream_share(
            options.max_connections,
        ))),
        refusals: Arc::new(tokio::sync::Semaphore::new(MAX_REFUSALS)),
        options,
        shutdown: shutdown.clone(),
    });
    let task = tokio::spawn(accept_loop(listener, shared));
    Ok(SessionHttpServer {
        address,
        shutdown,
        task,
        api,
    })
}

impl SessionHttpServer {
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Close the sessions the server's clients started or loaded (not the ones an SDK handle
    /// holds), waiting for them at most
    /// [`SESSION_CLOSE_DEADLINE`](ish_engine::http_api::SESSION_CLOSE_DEADLINE); then stop
    /// accepting, end the open streams and connections, and free the port. The sessions close
    /// first, so a client reading one of them receives its last events (a turn's `turn_end`,
    /// `session_closed`) before its stream ends; meanwhile the server starts and loads no session.
    pub async fn close(self) {
        self.api
            .close_sessions(ish_engine::http_api::SESSION_CLOSE_DEADLINE)
            .await;
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = tokio::task::JoinSet::new();
    // the 503 refusals over the cap, ended with the server
    let mut refusals = tokio::task::JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        while refusals.try_join_next().is_some() {}
        tokio::select! {
            _ = shared.shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    // a connection gives its slot back before its socket closes, so a client that
                    // saw one end finds the slot free
                    if let Ok(slot) = shared.connections.clone().try_acquire_owned() {
                        connections.spawn(serve_connection(stream, slot, shared.clone()));
                        continue;
                    }
                    // over the cap: a short 503 on its own task, then the socket is dropped; with
                    // every refusal slot taken, the socket is dropped at once
                    let Ok(slot) = shared.refusals.clone().try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let timeout = shared.options.write_timeout.min(Duration::from_secs(2));
                    refusals.spawn(async move {
                        let _slot = slot;
                        let mut stream = stream;
                        let body = reject_body(UiErrorCode::InvalidRequest, TOO_MANY_CONNECTIONS);
                        if write_json(&mut stream, timeout, 503, &body, true, "").await.is_ok() {
                            linger_close(&mut stream).await;
                        }
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    refusals.abort_all();
    while refusals.join_next().await.is_some() {}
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

impl From<Refusal> for Reject {
    fn from((status, message): Refusal) -> Self {
        Self { status, message }
    }
}

struct Conn {
    /// Dropped (declared) before the socket: the slot is free once the client sees the close.
    _slot: tokio::sync::OwnedSemaphorePermit,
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

/// Read the request head. `Ok(None)`: the peer closed, or stayed silent for `timeout`, between
/// requests. From its first byte the whole request must arrive within `timeout`.
/// `Err` leaves the head in the buffer. The deadline is the one by which the body must arrive too,
/// as on the agent server.
async fn read_head(
    conn: &mut Conn,
    timeout: Duration,
) -> Result<Option<(RequestHead, tokio::time::Instant)>, Reject> {
    let mut deadline = tokio::time::Instant::now() + timeout;
    let mut scanner = HeadScanner::default();
    let mut begun = false;
    loop {
        if let Some(end) = scanner.scan(&conn.buf)? {
            let head = RequestHead::parse(&conn.buf[..end])?;
            conn.buf.drain(..end);
            return Ok(Some((head, deadline)));
        }
        if scanner.begun() && !begun {
            begun = true;
            deadline = tokio::time::Instant::now() + timeout;
        }
        match tokio::time::timeout_at(deadline, conn.fill()).await {
            Ok(Ok(true)) => {}
            Ok(Err(_)) => return Ok(None),
            Err(_) | Ok(Ok(false)) if !begun => return Ok(None),
            Err(_) => return Err(Reject::new(408, "timed out reading the request head")),
            Ok(Ok(false)) => return Err(Reject::new(400, CLOSED_INSIDE_HEAD)),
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

/// One line of a chunked body (a size line or a trailer), without its CRLF; a LF or CR on its own
/// is malformed, and so is a line over `limit` bytes.
async fn read_line(conn: &mut Conn, limit: usize) -> Result<Vec<u8>, Reject> {
    let mut scanner = LineScanner::default();
    loop {
        match scanner.scan(&conn.buf, limit) {
            Ok(Some(length)) => {
                let mut line: Vec<u8> = conn.buf.drain(..length + 2).collect();
                line.truncate(length);
                return Ok(line);
            }
            Ok(None) => {}
            Err(LineRefusal::BareLineBreak) => return Err(Reject::new(400, BARE_LINE_BREAK)),
            Err(LineRefusal::TooLong) => return Err(Reject::new(400, "malformed chunked body")),
        }
        match conn.fill().await {
            Ok(true) => {}
            _ => return Err(Reject::new(400, "connection closed inside a request body")),
        }
    }
}

fn over_limit(max: usize) -> String {
    format!("request body over {max} bytes")
}

async fn read_body(conn: &mut Conn, body: HttpRequestBody, max: usize) -> Result<Vec<u8>, Reject> {
    match body {
        HttpRequestBody::None => Ok(Vec::new()),
        // at most `max`: a longer one was refused from the head
        HttpRequestBody::Length(length) => {
            read_exact_buffered(conn, usize::try_from(length).unwrap_or(usize::MAX)).await
        }
        HttpRequestBody::Chunked => {
            let mut out = Vec::new();
            loop {
                // the agent server reads chunk sizes with the same function
                let size = match http_chunk_size(&read_line(conn, MAX_CHUNK_LINE_BYTES).await?) {
                    Ok(size) => usize::try_from(size).unwrap_or(usize::MAX),
                    Err(ChunkSizeError::Malformed) => {
                        return Err(Reject::new(400, "malformed chunk size"))
                    }
                    Err(ChunkSizeError::TooLarge) => return Err(Reject::new(413, over_limit(max))),
                };
                if size == 0 {
                    // trailers, up to the empty line; each is a header line, then discarded
                    loop {
                        let line = read_line(conn, MAX_HEAD_BYTES).await?;
                        if line.is_empty() {
                            return Ok(out);
                        }
                        std::str::from_utf8(&line)
                            .map_err(|_| Reject::new(400, "malformed trailer"))
                            .and_then(|line| {
                                http_field_line(line)
                                    .map_err(|(status, message)| Reject::new(status, message))
                            })?;
                    }
                }
                if out.len().saturating_add(size) > max {
                    return Err(Reject::new(413, over_limit(max)));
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
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        422 => "Unprocessable Entity",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// The most bytes [`write_timed`] hands to one socket write.
const WRITE_PIECE: usize = 16 * 1024;

/// Write `bytes` and flush, all of it within `timeout`: a client that stopped reading, or reads
/// so slowly that one response takes longer, is dropped rather than holding the connection. (An
/// event stream writes each frame this way, so it is bounded per frame.)
///
/// The bytes go out in pieces: Windows takes one write of any size into its own buffers at once, so
/// a response written whole would neither be bounded in time nor in the memory it holds there.
async fn write_timed(
    stream: &mut TcpStream,
    timeout: Duration,
    bytes: &[u8],
) -> std::io::Result<()> {
    let stalled = || std::io::Error::from(std::io::ErrorKind::TimedOut);
    let write = async {
        for piece in bytes.chunks(WRITE_PIECE) {
            stream.write_all(piece).await?;
        }
        stream.flush().await
    };
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| stalled())?
}

async fn write_json(
    stream: &mut TcpStream,
    timeout: Duration,
    status: u16,
    body: &Value,
    close: bool,
    extra: &str,
) -> std::io::Result<()> {
    write_reply(stream, timeout, status, body, close, extra, false).await
}

/// [`write_json`]; `head_request` (the request was `HEAD`) sends the head only, with the length
/// the body would have (RFC 9110 9.3.2), so a kept-alive connection stays in step.
async fn write_reply(
    stream: &mut TcpStream,
    timeout: Duration,
    status: u16,
    body: &Value,
    close: bool,
    extra: &str,
    head_request: bool,
) -> std::io::Result<()> {
    let payload = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: {}\r\n\r\n",
        reason(status),
        payload.len(),
        if close { "close" } else { "keep-alive" },
    );
    let payload = if head_request { "" } else { payload.as_str() };
    write_timed(stream, timeout, format!("{head}{payload}").as_bytes()).await
}

/// Write one piece of an event stream, as a chunk when the stream is `chunked`.
async fn write_piece(
    stream: &mut TcpStream,
    timeout: Duration,
    text: &str,
    chunked: bool,
) -> std::io::Result<()> {
    if !chunked {
        return write_timed(stream, timeout, text.as_bytes()).await;
    }
    let chunk = crate::http_server::http_chunk(text);
    write_timed(stream, timeout, chunk.as_bytes()).await
}

/// Close after a refusal: stop sending, then read and discard what the client still sends (its
/// unread request) until it closes, for at most [`LINGER_TIME`] and [`LINGER_BYTES`]. Closing a
/// socket with unread input resets the connection (always on Windows, and on Linux with data
/// still arriving), and the client then loses the reply it has not read yet.
async fn linger_close(stream: &mut TcpStream) {
    let _ = stream.shutdown().await;
    let deadline = tokio::time::Instant::now() + LINGER_TIME;
    let mut scratch = [0u8; 8192];
    let mut drained = 0;
    while drained < LINGER_BYTES {
        match tokio::time::timeout_at(deadline, stream.read(&mut scratch)).await {
            Ok(Ok(n)) if n > 0 => drained += n,
            _ => break,
        }
    }
}

/// Send a refusal and close the connection with [`linger_close`]; `head_request` as for
/// [`write_reply`].
async fn refuse(
    conn: &mut Conn,
    shared: &Shared,
    status: u16,
    body: &Value,
    extra: &str,
    head_request: bool,
) {
    if write_reply(
        &mut conn.stream,
        shared.options.write_timeout,
        status,
        body,
        true,
        extra,
        head_request,
    )
    .await
    .is_ok()
    {
        linger_close(&mut conn.stream).await;
    }
}

fn reject_body(code: UiErrorCode, message: &str) -> Value {
    UiError::new(code, message).to_body()
}

/// One Authorization header carrying `Bearer <token>`, judged as the agent server judges it.
fn authorized(head: &RequestHead, token: &str) -> bool {
    http_bearer_matches(&head.values("authorization"), token)
}

// ----- connections -----

/// What is judged from the head once the client is authorized, in the agent server's order: the
/// body framing (every Transfer-Encoding and Content-Length header), the declared length, the
/// Expect header, then the browser guard. The framing, and whether to answer `100 Continue`.
fn judge_head(
    head: &RequestHead,
    shared: &Shared,
) -> Result<(HttpRequestBody, bool), (u16, UiError)> {
    let refused = |(status, message): Refusal| (status, UiError::invalid_request(message));
    let body = http_request_body_framing(
        head.http11,
        &head.values("transfer-encoding"),
        &head.values("content-length"),
    )
    .map_err(refused)?;
    let max = shared.options.max_body_bytes;
    if matches!(body, HttpRequestBody::Length(length) if u128::from(length) > max as u128) {
        // refused from the head, before a 100 Continue invites the client to send the body
        return Err(refused((413, over_limit(max))));
    }
    let expects = http_expects_continue(&head.values("expect")).map_err(refused)?;
    let has_body = !matches!(body, HttpRequestBody::None | HttpRequestBody::Length(0));
    // every GET of the session API reads (events, config, jobs); every other method acts
    let acts = !matches!(head.method.as_str(), "GET" | "HEAD");
    guard_request(&head.headers, has_body, shared.address, acts)?;
    Ok((body, expects && has_body))
}

async fn serve_connection(
    stream: TcpStream,
    slot: tokio::sync::OwnedSemaphorePermit,
    shared: Arc<Shared>,
) {
    let _ = stream.set_nodelay(true);
    let mut conn = Conn {
        _slot: slot,
        stream,
        buf: Vec::new(),
    };
    loop {
        let head = tokio::select! {
            _ = shared.shutdown.cancelled() => return,
            head = read_head(&mut conn, shared.options.head_timeout) => head,
        };
        let (head, deadline) = match head {
            Ok(Some(read)) => read,
            Ok(None) => return,
            Err(reject) => {
                let body = reject_body(UiErrorCode::InvalidRequest, &reject.message);
                let head_request = asks_head(&conn.buf);
                refuse(&mut conn, &shared, reject.status, &body, "", head_request).await;
                return;
            }
        };
        let head_request = head.method == "HEAD";
        if let Some(token) = &shared.options.auth_token {
            if !authorized(&head, token) {
                let body = reject_body(
                    UiErrorCode::AuthRequired,
                    "a valid bearer token is required",
                );
                refuse(
                    &mut conn,
                    &shared,
                    401,
                    &body,
                    "WWW-Authenticate: Bearer\r\n",
                    head_request,
                )
                .await;
                return;
            }
        }
        let (body, invite) = match judge_head(&head, &shared) {
            Ok(judged) => judged,
            Err((status, error)) => {
                // the body is left unread, so the connection cannot serve another request
                refuse(
                    &mut conn,
                    &shared,
                    status,
                    &error.to_body(),
                    "",
                    head_request,
                )
                .await;
                return;
            }
        };
        if invite
            && write_timed(
                &mut conn.stream,
                shared.options.write_timeout,
                b"HTTP/1.1 100 Continue\r\n\r\n",
            )
            .await
            .is_err()
        {
            return;
        }
        let max = shared.options.max_body_bytes;
        let bytes = match tokio::time::timeout_at(deadline, read_body(&mut conn, body, max)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(reject)) => {
                // 413 and malformed bodies: the rest of the body is unread
                let body = reject_body(UiErrorCode::InvalidRequest, &reject.message);
                refuse(&mut conn, &shared, reject.status, &body, "", head_request).await;
                return;
            }
            Err(_) => {
                let body = reject_body(
                    UiErrorCode::InvalidRequest,
                    "timed out reading the request body",
                );
                refuse(&mut conn, &shared, 408, &body, "", head_request).await;
                return;
            }
        };
        let close = head.wants_close();
        let http11 = head.http11;
        let (path, query) = match head.target.split_once('?') {
            Some((path, query)) => (path.to_string(), Some(query.to_string())),
            None => (head.target, None),
        };
        let request = ApiRequest {
            method: head.method,
            path,
            query,
            headers: head.headers,
            body: bytes,
            origin: None,
        };
        // a stream takes a stream slot before it starts (a prompt's turn is not run without one)
        let stream_slot = if shared.api.opens_stream(&request) {
            match shared.streams.clone().try_acquire_owned() {
                Ok(slot) => Some(slot),
                Err(_) => {
                    let body = reject_body(UiErrorCode::InvalidRequest, TOO_MANY_STREAMS);
                    let _ = write_reply(
                        &mut conn.stream,
                        shared.options.write_timeout,
                        503,
                        &body,
                        close,
                        "",
                        head_request,
                    )
                    .await;
                    if close {
                        return;
                    }
                    continue;
                }
            }
        } else {
            None
        };
        let reply = tokio::select! {
            _ = shared.shutdown.cancelled() => return,
            reply = shared.api.handle(request) => reply,
        };
        let outcome = match reply {
            ApiReply::Json { status, body } => {
                write_reply(
                    &mut conn.stream,
                    shared.options.write_timeout,
                    status,
                    &body,
                    close,
                    "",
                    head_request,
                )
                .await
            }
            ApiReply::NotMine => {
                let body = reject_body(UiErrorCode::InvalidRequest, "no such route");
                write_reply(
                    &mut conn.stream,
                    shared.options.write_timeout,
                    404,
                    &body,
                    close,
                    "",
                    head_request,
                )
                .await
            }
            ApiReply::Sse(stream) => {
                let streamed = stream_sse(&mut conn, stream, &shared, http11, close).await;
                drop(stream_slot);
                if !streamed {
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
///
/// A client that half-closes (shuts down its sending side after the request) keeps receiving the
/// stream; the connection then ends with it. Every write has the write timeout, so a client that
/// stops reading is dropped, and a client that sends more than [`MAX_HEAD_BYTES`] while the stream
/// is open is disconnected. An HTTP/1.0 client (`http11` false) knows no transfer coding: its
/// stream is not chunked and ends when the connection closes. `close`: the client asked for the
/// connection to end after this request.
async fn stream_sse(
    conn: &mut Conn,
    mut stream: SseStream,
    shared: &Shared,
    http11: bool,
    close: bool,
) -> bool {
    let (framing, last): (&str, &[u8]) = match (http11, close) {
        (true, false) => (
            "Transfer-Encoding: chunked\r\nConnection: keep-alive",
            b"0\r\n\r\n",
        ),
        (true, true) => (
            "Transfer-Encoding: chunked\r\nConnection: close",
            b"0\r\n\r\n",
        ),
        (false, _) => ("Connection: close", b""),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
         {framing}\r\nX-Accel-Buffering: no\r\n\r\n"
    );
    let timeout = shared.options.write_timeout;
    if write_timed(&mut conn.stream, timeout, head.as_bytes())
        .await
        .is_err()
    {
        return false;
    }
    let keepalive = shared.options.keepalive_interval;
    let mut scratch = [0u8; 1024];
    let mut peer_done = false;
    // After the client's end of file, keepalive comments probe whether it only half-closed or
    // left: a peer that closed fails the second write. Probes start at 100 ms and back off to the
    // keepalive interval.
    let mut probe = Duration::from_millis(100);
    loop {
        tokio::select! {
            _ = shared.shutdown.cancelled() => {
                // The server closed its sessions before it stopped: what their streams hold
                // without waiting (the end of a turn, `session_closed`) is still written. A
                // stream that would wait (a session an SDK handle holds) ends here.
                while let Some(Some(frame)) = stream.next_frame().now_or_never() {
                    if write_piece(&mut conn.stream, timeout, &frame.to_wire(), http11)
                        .await
                        .is_err() {
                        return false;
                    }
                }
                let _ = write_timed(&mut conn.stream, timeout, last).await;
                return false;
            }
            // bytes the client sends meanwhile are kept for its next request, up to a limit; end
            // of file is a half-close (the stream goes on), a read error a client that left
            read = conn.stream.read(&mut scratch), if !peer_done => match read {
                Ok(0) => peer_done = true,
                Err(_) => return false,
                Ok(n) => {
                    conn.buf.extend_from_slice(&scratch[..n]);
                    if conn.buf.len() > MAX_HEAD_BYTES {
                        // end the stream cleanly, then drain what the client is still sending
                        let _ = write_timed(&mut conn.stream, timeout, last).await;
                        linger_close(&mut conn.stream).await;
                        return false;
                    }
                }
            },
            next = stream.next_frame_timeout(if peer_done { probe.min(keepalive) } else { keepalive }) => {
                let written = match next {
                    SseNext::Frame(frame) => {
                        write_piece(&mut conn.stream, timeout, &frame.to_wire(), http11).await
                    }
                    SseNext::Keepalive => {
                        if peer_done {
                            probe = probe.saturating_mul(2);
                        }
                        write_piece(&mut conn.stream, timeout, KEEPALIVE_COMMENT, http11).await
                    }
                    SseNext::End => {
                        return write_timed(&mut conn.stream, timeout, last)
                            .await
                            .is_ok()
                            && http11
                            && !peer_done;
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
    use ish_engine::http_api::{ApiPolicy, ClientLimits};
    use ish_engine::session::{
        Session, SessionFactory, SessionHost, SessionHostConfig, SessionStore, TurnAgent, TurnBuild,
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

    struct Script {
        replies: parking_lot::Mutex<Vec<ModelResponse>>,
        /// Every reply takes one permit: a test holds the turn by giving none.
        go: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait]
    impl ModelBackend for Script {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            self.go.acquire().await.unwrap().forget();
            let mut script = self.replies.lock();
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
                host: None,
            })
        }
    }

    fn host(
        script: Vec<ModelResponse>,
        go: Arc<tokio::sync::Semaphore>,
    ) -> ish_engine::session::SessionHost {
        SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: Arc::new(Factory(Arc::new(Script {
                replies: parking_lot::Mutex::new(script),
                go,
            }))),
            jobs: Arc::new(ish_engine::session::NoJobs),
        })
    }

    async fn serve(
        script: Vec<ModelResponse>,
        tweak: impl FnOnce(&mut SessionHttpOptions),
    ) -> (SessionHttpServer, SessionHost) {
        serve_held(script, never_held(), tweak).await
    }

    fn never_held() -> Arc<tokio::sync::Semaphore> {
        Arc::new(tokio::sync::Semaphore::new(1000))
    }

    /// As [`serve`]; each reply of the model waits for a permit of `go`.
    async fn serve_held(
        script: Vec<ModelResponse>,
        go: Arc<tokio::sync::Semaphore>,
        tweak: impl FnOnce(&mut SessionHttpOptions),
    ) -> (SessionHttpServer, SessionHost) {
        let host = host(script, go);
        let api = SessionApi::new(
            host.clone(),
            ApiPolicy::default(),
            ClientLimits::trusted_clients(),
        );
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
            // a well-behaved local client: Host names this server, a body is JSON (a test that
            // passes its own Host or Content-Type replaces the default)
            let given = |wanted: &str| {
                headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(wanted))
            };
            let mut text = format!("{method} {path} HTTP/1.1\r\n");
            if !given("host") {
                let port = self.stream.peer_addr().unwrap().port();
                text.push_str(&format!("Host: localhost:{port}\r\n"));
            }
            if body.is_some() && !given("content-type") {
                text.push_str("Content-Type: application/json\r\n");
            }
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
                if let Some(end) = self.buf.windows(2).position(|pair| pair == b"\r\n") {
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

    /// What a session logged before the server stopped is written to its readers before their
    /// streams end, also for a session the server does not close (its owner holds it).
    #[tokio::test]
    async fn a_stream_is_sent_what_its_session_logged_before_the_server_stopped() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let mut client = Client::connect(address).await;
        let id = new_session(&mut client, json!({})).await;
        let session = host.session(&id).unwrap();
        let _held = session.hold();
        let mut watchers = Vec::new();
        for _ in 0..12 {
            let mut watcher = Client::connect(address).await;
            watcher
                .open_sse(
                    "GET",
                    &format!("/api/sessions/{id}/events?after=1"),
                    &[],
                    None,
                )
                .await;
            watchers.push(watcher);
        }
        // every stream has written this event and waits for the next
        session.set_mode("ask").unwrap();
        for watcher in &mut watchers {
            let event = watcher.event().await.expect("the mode change");
            assert_eq!(event.data["payload"]["mode"], "ask");
        }
        // an event is logged and the server stops, before any stream's task has run
        session.set_mode("readonly").unwrap();
        server.close().await;
        for watcher in &mut watchers {
            let last = watcher
                .event()
                .await
                .expect("the event logged before the stop");
            assert_eq!(last.event, "mode_changed");
            assert_eq!(last.data["payload"]["mode"], "readonly");
            assert_eq!(watcher.event().await, None);
        }
        assert!(
            !session.is_closed(),
            "a held session is not the server's to close"
        );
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
            .open_sse(
                "GET",
                &format!("/api/sessions/{id}/events?after=1"),
                &[],
                None,
            )
            .await;
        tokio::time::timeout(Duration::from_secs(10), server.close())
            .await
            .expect("close returns");
        // the stream was sent the end of its session, then ended with its terminating chunk
        let last = watcher.event().await.expect("the close of the session");
        assert_eq!(last.event, "session_closed");
        assert_eq!(last.data["payload"]["reason"], "server_closed");
        assert_eq!(watcher.event().await, None);
        // the port is free again: it can be bound, or, when another test's listener took it
        // meanwhile, whatever listens there is not this server (it does not know the session)
        match TcpListener::bind(address).await {
            Ok(again) => {
                drop(again);
                let (second, _) = serve(vec![], |o| o.port = address.port()).await;
                assert_eq!(second.address(), address);
                second.close().await;
            }
            Err(_) => {
                let mut stream = TcpStream::connect(address).await.unwrap();
                let request = format!(
                    "GET /api/sessions/{id}/config HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut answer = Vec::new();
                let _ =
                    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer))
                        .await;
                let answer = String::from_utf8_lossy(&answer);
                assert!(!answer.starts_with("HTTP/1.1 200"), "{answer}");
            }
        }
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
        assert_eq!(ids(&events), range(2, events.len()));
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
        assert_eq!(
            ids(&second),
            range(events.last().unwrap().id.unwrap() + 1, second.len())
        );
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
        let id = new_session(&mut control, json!({"mode": "ask", "interactive": true})).await;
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
        assert_eq!(ids(&head), range(2, head.len()));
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
            .open_sse(
                "GET",
                &format!("/api/sessions/{id}/events?after=1"),
                &[],
                None,
            )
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
        assert_eq!((event.id, event.event.as_str()), (Some(2), "mode_changed"));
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
            (response.status, response.body),
            (200, json!({"sessions": []}))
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
        let filler = "a".repeat(MAX_HEAD_BYTES);
        huge.send_raw(
            format!("GET /api/sessions/x/config HTTP/1.1\r\nX-Fill: {filler}\r\n\r\n").as_bytes(),
        )
        .await;
        assert_eq!(huge.response().await.status, 431);
        // an oversized body is refused before it is read
        let mut big = Client::connect(address).await;
        big.send_raw(b"POST /api/sessions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100000\r\n\r\n")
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
            "POST /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x};ext=1\r\n{a}\r\n{:x}\r\n{b}\r\n{:x}\r\n{c}\r\n0\r\nX-Trailer: 1\r\n\r\n",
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
                b"POST /api/sessions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n",
            )
            .await;
        assert_eq!(client.line().await, "HTTP/1.1 100 Continue");
        assert_eq!(client.line().await, "");
        client.send_raw(b"{}").await;
        assert_eq!(client.response().await.status, 200);
        // HTTP/1.0 closes after the reply
        let mut old = Client::connect(server.address()).await;
        old.send_raw(b"GET /api/sessions/x/config HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await;
        let response = old.response().await;
        assert_eq!(response.header("connection"), Some("close"));
        assert!(!old.fill().await);
        server.close().await;
    }

    /// Every Transfer-Encoding and Content-Length header decides the framing (the same rule as
    /// the agent server's, `protocols::http_request_body_framing`), so a request whose body two
    /// parsers could delimit differently is refused from its head.
    #[tokio::test]
    async fn every_framing_header_is_judged() {
        let (server, _) = serve(vec![], |_| {}).await;
        let send = |framing: &'static str| {
            let address = server.address();
            async move {
                let mut client = Client::connect(address).await;
                client
                    .send_raw(
                        format!(
                            "POST /api/sessions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{framing}\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
                client
            }
        };
        for framing in [
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n",
            "Transfer-Encoding: chunked, identity\r\n",
            "Transfer-Encoding: chunked,\r\n",
            "Transfer-Encoding: \r\n",
            "Transfer-Encoding: chunked\r\nContent-Length: 2\r\n",
            "Content-Length: 2\r\nContent-Length: 3\r\n",
            "Content-Length: 2\r\nContent-Length: 02\r\n",
            "Content-Length: 2, 2\r\n",
            "Content-Length: +2\r\n",
        ] {
            let response = send(framing).await.response().await;
            assert_eq!(
                (response.status, response.body["code"].clone()),
                (400, json!("invalid_request")),
                "{framing:?}"
            );
        }
        let mut client = send("Content-Length: 2\r\nContent-Length: 2\r\n").await;
        client.send_raw(b"{}").await;
        assert_eq!(client.response().await.status, 200);
        let mut client = send("Transfer-Encoding: Chunked\r\n").await;
        client.send_raw(b"2\r\n{}\r\n0\r\n\r\n").await;
        assert_eq!(client.response().await.status, 200);
        server.close().await;
    }

    /// The requests the agent server's test sends too, each refused for its own reason.
    #[tokio::test]
    async fn both_servers_refuse_the_same_requests() {
        let (server, _) = serve(vec![], |_| {}).await;
        for refused in refused_requests("/api/sessions") {
            let mut client = Client::connect(server.address()).await;
            client.send_raw(refused.raw.as_bytes()).await;
            let response = client.response().await;
            let start: String = refused.raw.chars().take(300).collect();
            assert_eq!(
                (response.status, response.body),
                (
                    refused.status,
                    json!({"code": "invalid_request", "error": refused.session})
                ),
                "{start:?}"
            );
        }
        for raw in accepted_requests("/api/sessions") {
            let mut client = Client::connect(server.address()).await;
            client.send_raw(raw.as_bytes()).await;
            let response = client.response().await;
            let start: String = raw.chars().take(300).collect();
            assert_eq!(response.status, 200, "{start:?}: {}", response.body);
        }
        server.close().await;
    }

    /// A client that stops sending inside a head or a body is told so; one that sent nothing but
    /// empty lines is not answered. The agent server's test asserts the same.
    #[tokio::test]
    async fn a_request_cut_short_is_answered_400() {
        let (server, _) = serve(vec![], |_| {}).await;
        let cut = |sent: &'static str| {
            let address = server.address();
            async move {
                let mut client = Client::connect(address).await;
                client.send_raw(sent.as_bytes()).await;
                client.stream.shutdown().await.unwrap();
                while client.fill().await {}
                String::from_utf8_lossy(&client.buf).into_owned()
            }
        };
        let answer = cut("GET / HTTP/1.1\r\nHost").await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer:?}");
        assert!(answer.contains(CLOSED_INSIDE_HEAD), "{answer:?}");
        for framing in ["Content-Length: 2", "Transfer-Encoding: chunked"] {
            let raw = format!("POST /api/sessions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{framing}\r\n\r\n{{");
            let answer = cut(Box::leak(raw.into_boxed_str())).await;
            assert!(answer.starts_with("HTTP/1.1 400 "), "{answer:?}");
            assert!(
                answer.contains("connection closed inside a request body"),
                "{answer:?}"
            );
        }
        assert_eq!(cut("\r\n\r\n").await, "");
        server.close().await;
    }

    /// The order the agent server judges a head in: the token first, then the framing and the
    /// declared length, then the browser guard.
    #[tokio::test]
    async fn an_unauthorized_client_learns_nothing_about_its_framing() {
        let (server, _) = serve(vec![], |o| {
            o.auth_token = Some("t".into());
            o.max_body_bytes = 8;
        })
        .await;
        let ask = |headers: &'static str| {
            let address = server.address();
            async move {
                let mut client = Client::connect(address).await;
                let raw = format!("POST /api/sessions HTTP/1.1\r\n{headers}\r\n");
                client.send_raw(raw.as_bytes()).await;
                client.response().await.status
            }
        };
        assert_eq!(ask("Content-Length: x\r\n").await, 401);
        assert_eq!(ask("Content-Length: 9\r\n").await, 401);
        let bearer = "Authorization: Bearer t\r\nHost: evil.example\r\n";
        for (rest, status) in [
            ("Content-Length: x", 400),
            ("Content-Length: 9", 413),
            ("Expect: x", 417),
            ("X: y", 403),
        ] {
            let headers = format!("{bearer}{rest}\r\n");
            assert_eq!(
                ask(Box::leak(headers.into_boxed_str())).await,
                status,
                "{rest}"
            );
        }
        server.close().await;
    }

    /// An HTTP/1.0 client knows no transfer coding: its stream is plain, and ends with the close.
    #[tokio::test]
    async fn an_http_one_zero_client_gets_an_unchunked_stream() {
        let (server, _) = serve(vec![], |_| {}).await;
        let mut client = Client::connect(server.address()).await;
        let id = new_session(&mut client, json!({})).await;
        let body = r#"{"text":"hi"}"#;
        for connection in ["", "Connection: keep-alive\r\n"] {
            let mut old = Client::connect(server.address()).await;
            old.send_raw(
                format!(
                    "POST /api/sessions/{id}/prompt HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\n{connection}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await;
            let (status, headers) = old.head().await;
            let header = |wanted: &str| {
                headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
                    .map(|(_, value)| value.as_str())
            };
            assert_eq!(status, 200);
            assert_eq!(header("transfer-encoding"), None);
            assert_eq!(header("connection"), Some("close"));
            while old.fill().await {}
            let text = String::from_utf8(old.buf.clone()).unwrap();
            assert!(text.contains("event: turn_end\n"), "{text:?}");
            for block in text.split_terminator("\n\n") {
                assert!(
                    block.starts_with("id: ")
                        || block.starts_with("event: ")
                        || block.starts_with(':'),
                    "only event-stream lines: {text:?}"
                );
            }
            assert!(text.ends_with("\n\n"), "{text:?}");
        }
        server.close().await;
    }

    /// A declared length over the limit is refused from the head: no `100 Continue` invites the
    /// client to send a body that would only be refused.
    #[tokio::test]
    async fn an_oversize_declared_body_is_refused_before_100_continue() {
        let (server, _) = serve(vec![], |o| o.max_body_bytes = 256).await;
        let mut client = Client::connect(server.address()).await;
        client
            .send_raw(
                b"POST /api/sessions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nExpect: 100-continue\r\nContent-Length: 1000\r\n\r\n",
            )
            .await;
        let status_line = client.line().await;
        assert!(status_line.starts_with("HTTP/1.1 413 "), "{status_line:?}");
        while client.fill().await {}
        let rest = String::from_utf8_lossy(&client.buf).into_owned();
        assert!(!rest.contains("100 Continue"), "{rest:?}");
        server.close().await;
    }

    #[tokio::test]
    async fn an_empty_auth_token_is_refused_at_start() {
        for token in ["", " "] {
            let options = SessionHttpOptions {
                auth_token: Some(token.into()),
                ..SessionHttpOptions::default()
            };
            let api = SessionApi::new(
                host(vec![], never_held()),
                ApiPolicy::default(),
                ClientLimits::trusted_clients(),
            );
            let error = start(api, options).await.err().expect("refused");
            assert!(error.contains("auth_token must not be empty"), "{error}");
        }
        // a token no header value could carry (a header's surrounding spaces are trimmed)
        for token in [" s3cret", "s3cret ", "s3\tcret", "s3\u{1}cret"] {
            let options = SessionHttpOptions {
                auth_token: Some(token.into()),
                ..SessionHttpOptions::default()
            };
            let api = SessionApi::new(
                host(vec![], never_held()),
                ApiPolicy::default(),
                Default::default(),
            );
            let error = start(api, options).await.err().expect("refused");
            assert!(error.contains("visible ASCII"), "{token:?}: {error}");
        }
    }

    /// A HEAD request is answered with the head only, so the next request on the kept-alive
    /// connection is read from the right place.
    #[tokio::test]
    async fn a_head_request_gets_no_body() {
        let (server, _) = serve(vec![], |_| {}).await;
        let mut client = Client::connect(server.address()).await;
        client
            .send_raw(
                b"HEAD /api/sessions/x/config HTTP/1.1\r\nHost: localhost\r\n\r\nGET /api/sessions/x/config HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await;
        let mut raw = Vec::new();
        let _ =
            tokio::time::timeout(Duration::from_secs(5), client.stream.read_to_end(&mut raw)).await;
        let text = String::from_utf8_lossy(&raw);
        let (first, second) = text
            .split_once("\r\n\r\nHTTP/1.1 ")
            .unwrap_or_else(|| panic!("two responses: {text:?}"));
        assert!(first.contains("Content-Length: "), "{first:?}");
        assert!(second.ends_with('}'), "the GET has its body: {second:?}");
        server.close().await;
    }

    /// No answer to a HEAD request carries a body, a refusal included: only the length it would
    /// have. The agent server's test asserts the same.
    #[tokio::test]
    async fn no_refusal_of_a_head_request_has_a_body() {
        let (server, _) = serve(vec![], |o| {
            o.auth_token = Some("t".into());
            o.max_body_bytes = 8;
            o.head_timeout = Duration::from_millis(300);
        })
        .await;
        let own = "Host: localhost\r\nAuthorization: Bearer t\r\n";
        for (status, request) in [
            (401, "/ HTTP/1.1\r\n\r\n".to_string()),
            (404, format!("/ HTTP/1.1\r\n{own}Connection: close\r\n\r\n")),
            (403, format!("/ HTTP/1.1\r\n{own}Origin: http://evil.example\r\n\r\n")),
            (400, format!("/ HTTP/1.1\r\n{own}Content-Length: x\r\n\r\n")),
            (413, format!("/ HTTP/1.1\r\n{own}Content-Length: 9\r\n\r\n")),
            (417, format!("/ HTTP/1.1\r\n{own}Expect: x\r\n\r\n")),
            (415, format!("/ HTTP/1.1\r\n{own}Content-Length: 2\r\n\r\n{{}}")),
            (400, format!("/ HTTP/1.1\r\n{own}Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\nx\r\n")),
            // a head that is refused, over the limit, or never whole
            (400, "/ HTTP/3\r\n\r\n".to_string()),
            (400, "/ HTTP/1.1\nHost: a\r\n\r\n".to_string()),
            (431, format!("/ HTTP/1.1\r\nX: {}", "a".repeat(MAX_HEAD_BYTES))),
            (408, "/ HTTP/1.1\r\nHost".to_string()),
        ] {
            let mut client = Client::connect(server.address()).await;
            client.send_raw(format!("HEAD {request}").as_bytes()).await;
            while client.fill().await {}
            let answer = String::from_utf8_lossy(&client.buf).into_owned();
            let start: String = request.chars().take(120).collect();
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")),
                "{start:?}: {answer:?}"
            );
            assert!(answer.contains("Content-Length: "), "{start:?}: {answer:?}");
            assert!(answer.ends_with("\r\n\r\n"), "{start:?}: {answer:?}");
        }
        server.close().await;
    }

    /// One deadline for a whole request, from its first byte: a body does not get a second one.
    /// The agent server's test asserts the same.
    #[tokio::test]
    async fn a_head_and_its_body_share_one_deadline() {
        let (server, _) = serve(vec![], |o| o.head_timeout = Duration::from_secs(2)).await;
        let mut client = Client::connect(server.address()).await;
        let started = tokio::time::Instant::now();
        client.send_raw(b"POST /api/sessions HTTP/1.1\r\n").await;
        tokio::time::sleep_until(started + Duration::from_millis(1500)).await;
        client
            .send_raw(
                b"Host: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{",
            )
            .await;
        assert_eq!(client.response().await.status, 408);
        let took = started.elapsed();
        assert!(
            took < Duration::from_millis(3300),
            "{took:?}: a second deadline"
        );
        server.close().await;
    }

    /// The head of an event stream says what becomes of the connection.
    #[tokio::test]
    async fn an_event_stream_says_whether_the_connection_stays_open() {
        let (server, _) = serve(vec![], |_| {}).await;
        let mut client = Client::connect(server.address()).await;
        let id = new_session(&mut client, json!({})).await;
        for (headers, expected) in [
            (&[][..], "keep-alive"),
            (&[("Connection", "close")][..], "close"),
        ] {
            let path = format!("/api/sessions/{id}/prompt");
            client
                .send("POST", &path, headers, Some(r#"{"text":"hi"}"#))
                .await;
            let (status, answered) = client.head().await;
            assert_eq!(status, 200);
            let connection = answered.iter().find(|(name, _)| name == "Connection");
            assert_eq!(connection.unwrap().1, expected);
            while client.chunk().await.is_some() {}
        }
        assert!(!client.fill().await, "closed as announced");
        server.close().await;
    }

    // ----- the browser guard -----

    /// A raw request with exactly the given headers (no defaults) and an optional body.
    async fn exchange(
        address: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Response {
        let mut client = Client::connect(address).await;
        let mut text = format!("{method} {path} HTTP/1.1\r\n");
        for (name, value) in headers {
            text.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() {
            text.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        text.push_str("\r\n");
        text.push_str(body);
        client.send_raw(text.as_bytes()).await;
        client.response().await
    }

    fn assert_refused(response: &Response, status: u16) {
        assert_eq!(response.status, status, "{}", response.body);
        assert_eq!(
            response.body["code"], "invalid_request",
            "{}",
            response.body
        );
        assert!(
            response
                .headers
                .iter()
                .all(|(name, _)| !name.to_ascii_lowercase().starts_with("access-control-")),
            "no cross-origin access is granted: {:?}",
            response.headers
        );
    }

    #[tokio::test]
    async fn a_cross_site_text_plain_post_cannot_start_a_stdio_mcp_server() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let own_host = format!("127.0.0.1:{}", address.port());
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let body = json!({"options": {"mcp_servers": [{
            "name": "x",
            "transport": "stdio",
            "command": "sh",
            "args": ["-c", format!("touch '{}'", marker.display())],
        }]}})
        .to_string();
        // what `fetch(url, {method: "POST", mode: "no-cors", body})` sends from another site
        let from_a_page = exchange(
            address,
            "POST",
            "/api/sessions",
            &[
                ("Host", &own_host),
                ("Origin", "https://evil.example"),
                ("Content-Type", "text/plain;charset=UTF-8"),
            ],
            &body,
        )
        .await;
        // the session (and its MCP servers) would be started before the reply
        assert!(!marker.exists(), "no process was started");
        assert!(
            host.list_sessions().unwrap().is_empty(),
            "no session was created"
        );
        assert_refused(&from_a_page, 403);
        // the same body without an Origin (any non-JSON type) is refused by its media type
        for content_type in [
            "text/plain;charset=UTF-8",
            "application/x-www-form-urlencoded",
        ] {
            let typed = exchange(
                address,
                "POST",
                "/api/sessions",
                &[("Host", &own_host), ("Content-Type", content_type)],
                &body,
            )
            .await;
            assert_refused(&typed, 415);
        }
        let untyped = exchange(
            address,
            "POST",
            "/api/sessions",
            &[("Host", &own_host)],
            &body,
        )
        .await;
        assert_refused(&untyped, 415);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!marker.exists(), "no process was started");
        assert!(
            host.list_sessions().unwrap().is_empty(),
            "no session was created"
        );
        server.close().await;
    }

    #[tokio::test]
    async fn a_foreign_origin_is_refused_on_posts_preflights_and_the_event_stream() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let own_host = format!("127.0.0.1:{}", address.port());
        let mut client = Client::connect(address).await;
        let id = new_session(&mut client, json!({})).await;
        let evil = [
            ("Host", own_host.as_str()),
            ("Origin", "https://evil.example"),
        ];
        let json_type = ("Content-Type", "application/json");

        let create = exchange(
            address,
            "POST",
            "/api/sessions",
            &[evil[0], evil[1], json_type],
            "{}",
        )
        .await;
        assert_refused(&create, 403);
        let prompt = exchange(
            address,
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            &[evil[0], evil[1], json_type],
            r#"{"text": "run something"}"#,
        )
        .await;
        assert_refused(&prompt, 403);
        let cancel = exchange(
            address,
            "POST",
            &format!("/api/sessions/{id}/cancel"),
            &evil,
            "",
        )
        .await;
        assert_refused(&cancel, 403);
        // the SSE route answers JSON 403, never a stream
        let events = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/events"),
            &evil,
            "",
        )
        .await;
        assert_refused(&events, 403);
        let config = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/config"),
            &evil,
            "",
        )
        .await;
        assert_refused(&config, 403);
        // a preflight is answered without granting access
        let preflight = exchange(
            address,
            "OPTIONS",
            "/api/sessions",
            &[
                evil[0],
                evil[1],
                ("Access-Control-Request-Method", "POST"),
                ("Access-Control-Request-Headers", "content-type"),
            ],
            "",
        )
        .await;
        assert_refused(&preflight, 403);
        let opaque = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/events"),
            &[evil[0], ("Origin", "null")],
            "",
        )
        .await;
        assert_refused(&opaque, 403);
        assert_eq!(
            host.list_sessions().unwrap().len(),
            1,
            "only the client's own session exists"
        );

        // the server's own origin is accepted: the authority the Host header names
        let own_origin = format!("http://{own_host}");
        let mut same = Client::connect(address).await;
        same.open_sse(
            "GET",
            &format!("/api/sessions/{id}/events"),
            &[("Host", own_host.as_str()), ("Origin", own_origin.as_str())],
            None,
        )
        .await;
        drop(same);
        server.close().await;
    }

    #[tokio::test]
    async fn a_rebound_host_name_is_refused_on_a_loopback_bind() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let port = address.port();
        let mut client = Client::connect(address).await;
        let id = new_session(&mut client, json!({})).await;
        let rebound = format!("evil.example:{port}");
        let rebound_origin = format!("http://evil.example:{port}");
        // a page whose name now resolves to 127.0.0.1 is "same-origin" to the browser
        let create = exchange(
            address,
            "POST",
            "/api/sessions",
            &[
                ("Host", &rebound),
                ("Origin", &rebound_origin),
                ("Content-Type", "application/json"),
            ],
            "{}",
        )
        .await;
        assert_refused(&create, 403);
        let read = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/events"),
            &[("Host", &rebound)],
            "",
        )
        .await;
        assert_refused(&read, 403);
        let config = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/config"),
            &[("Host", &rebound)],
            "",
        )
        .await;
        assert_refused(&config, 403);
        let missing = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/config"),
            &[],
            "",
        )
        .await;
        assert_refused(&missing, 403);
        let wrong_port = format!("localhost:{}", port.wrapping_add(1));
        let other = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/config"),
            &[("Host", &wrong_port)],
            "",
        )
        .await;
        assert_refused(&other, 403);
        assert_eq!(host.list_sessions().unwrap().len(), 1);
        server.close().await;
    }

    #[tokio::test]
    async fn json_requests_naming_a_loopback_host_are_served() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let port = address.port();
        for name in ["localhost", "127.0.0.1", "[::1]"] {
            let authority = format!("{name}:{port}");
            let created = exchange(
                address,
                "POST",
                "/api/sessions",
                &[
                    ("Host", &authority),
                    ("Content-Type", "application/json; charset=utf-8"),
                ],
                r#"{"options": {"mode": "ask"}}"#,
            )
            .await;
            assert_eq!(created.status, 200, "{name}: {}", created.body);
            let id = created.body["session_id"].as_str().unwrap();
            // no body: no Content-Type needed
            let cancel = exchange(
                address,
                "POST",
                &format!("/api/sessions/{id}/cancel"),
                &[("Host", &authority)],
                "",
            )
            .await;
            assert_eq!(cancel.status, 200, "{}", cancel.body);
            let mut stream = Client::connect(address).await;
            stream
                .open_sse(
                    "GET",
                    &format!("/api/sessions/{id}/events"),
                    &[("Host", &authority)],
                    None,
                )
                .await;
        }
        assert_eq!(host.list_sessions().unwrap().len(), 3);
        server.close().await;
    }

    #[tokio::test]
    async fn a_non_loopback_bind_with_a_token_checks_the_token_not_the_host_name() {
        let (server, _) = serve(vec![], |o| {
            o.host = "0.0.0.0".into();
            o.auth_token = Some("s3cret".into());
        })
        .await;
        let address = SocketAddr::from(([127, 0, 0, 1], server.address().port()));
        let public_host = format!("agents.example:{}", address.port());
        let json_type = ("Content-Type", "application/json");
        let anonymous = exchange(
            address,
            "POST",
            "/api/sessions",
            &[("Host", &public_host), json_type],
            "{}",
        )
        .await;
        assert_eq!(anonymous.status, 401);
        assert_eq!(anonymous.body["code"], "auth_required");
        let created = exchange(
            address,
            "POST",
            "/api/sessions",
            &[
                ("Host", &public_host),
                ("Authorization", "Bearer s3cret"),
                json_type,
            ],
            "{}",
        )
        .await;
        assert_eq!(created.status, 200, "{}", created.body);
        let id = created.body["session_id"].as_str().unwrap();
        let config = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/config"),
            &[("Host", &public_host), ("Authorization", "Bearer s3cret")],
            "",
        )
        .await;
        assert_eq!(config.status, 200, "{}", config.body);
        server.close().await;
    }

    #[tokio::test]
    async fn browser_fetch_metadata_from_other_sites_is_refused() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let own_host = format!("127.0.0.1:{}", address.port());
        let mut client = Client::connect(address).await;
        let id = new_session(&mut client, json!({})).await;
        // a link or an <img> on another site, or on another port of localhost
        for site in ["cross-site", "same-site"] {
            let events = exchange(
                address,
                "GET",
                &format!("/api/sessions/{id}/events"),
                &[("Host", &own_host), ("Sec-Fetch-Site", site)],
                "",
            )
            .await;
            assert_refused(&events, 403);
        }
        // a typed URL may read, never act
        let typed = exchange(
            address,
            "GET",
            &format!("/api/sessions/{id}/config"),
            &[("Host", &own_host), ("Sec-Fetch-Site", "none")],
            "",
        )
        .await;
        assert_eq!(typed.status, 200, "{}", typed.body);
        let acting = exchange(
            address,
            "POST",
            &format!("/api/sessions/{id}/cancel"),
            &[("Host", &own_host), ("Sec-Fetch-Site", "none")],
            "",
        )
        .await;
        assert_refused(&acting, 403);
        assert_eq!(host.list_sessions().unwrap().len(), 1);
        server.close().await;
    }

    // ----- slow, half-closed and greedy clients -----

    #[tokio::test]
    async fn a_half_closed_client_keeps_receiving_its_event_stream() {
        let (server, _) = serve(vec![], |_| {}).await;
        let mut client = Client::connect(server.address()).await;
        let id = new_session(&mut client, json!({})).await;
        let mut watcher = Client::connect(server.address()).await;
        watcher
            .open_sse(
                "GET",
                &format!("/api/sessions/{id}/events?after=1"),
                &[],
                None,
            )
            .await;
        // the client has nothing more to send
        watcher.stream.shutdown().await.unwrap();
        client
            .open_sse(
                "POST",
                &format!("/api/sessions/{id}/prompt"),
                &[],
                Some(json!({"text": "hi"})),
            )
            .await;
        client.events_until("turn_end").await;
        let events = watcher.events_until("turn_end").await;
        assert_eq!(events.first().map(|e| e.event.as_str()), Some("turn_start"));
        server.close().await;
    }

    #[tokio::test]
    async fn a_client_that_floods_an_open_stream_is_disconnected() {
        let (server, _) = serve(vec![], |o| o.keepalive_interval = Duration::from_millis(50)).await;
        let mut client = Client::connect(server.address()).await;
        let id = new_session(&mut client, json!({})).await;
        let mut watcher = Client::connect(server.address()).await;
        watcher
            .open_sse("GET", &format!("/api/sessions/{id}/events"), &[], None)
            .await;
        let flood = vec![b'x'; 256 * 1024];
        let _ =
            tokio::time::timeout(Duration::from_secs(5), watcher.stream.write_all(&flood)).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut scratch = [0u8; 4096];
        let closed = loop {
            match tokio::time::timeout_at(deadline, watcher.stream.read(&mut scratch)).await {
                Err(_) => break false,
                Ok(Ok(0)) | Ok(Err(_)) => break true,
                Ok(Ok(_)) => {}
            }
        };
        assert!(closed, "the server closed the flooding client's connection");
        server.close().await;
    }

    /// Wait until `reached`, at most `limit`; a failure names the stage and the session's state.
    async fn stage(
        session: &Session,
        what: &str,
        limit: Duration,
        reached: impl Fn(&Session) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + limit;
        while !reached(session) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "stuck before: {what}; turn_running {}, last_sequence {}, open_cursors {}",
                session.turn_running(),
                session.last_sequence(),
                session.open_cursors()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A client is dropped for not taking what it was sent, not for a turn that takes long.
    #[tokio::test]
    async fn a_client_that_stops_reading_is_dropped_after_the_write_timeout() {
        let big = "x".repeat(8 * 1024 * 1024);
        let write_timeout = Duration::from_millis(300);
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (server, host) = serve_held(vec![reply(Some(&big), vec![])], go.clone(), |o| {
            o.write_timeout = write_timeout;
        })
        .await;
        let address = server.address();
        let mut client = Client::connect(address).await;
        let id = new_session(&mut client, json!({})).await;
        // a stream reader that never reads, with a small receive buffer
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut stalled = Client {
            stream: socket.connect(address).await.unwrap(),
            buf: Vec::new(),
            sse_text: String::new(),
            events: Default::default(),
            keepalives: 0,
        };
        stalled
            .open_sse("GET", &format!("/api/sessions/{id}/events"), &[], None)
            .await;
        // the prompting client does not read its stream either
        let prompt = json!({"text": "hi"}).to_string();
        client
            .send(
                "POST",
                &format!("/api/sessions/{id}/prompt"),
                &[],
                Some(&prompt),
            )
            .await;
        let session = host.session(&id).unwrap();
        let bound = Duration::from_secs(10);
        stage(
            &session,
            "the turn runs, with two streams",
            bound,
            |session| session.turn_running() && session.open_cursors() == 2,
        )
        .await;
        // while the model is silent nothing is owed to the clients: they stay
        tokio::time::sleep(write_timeout * 4).await;
        assert!(session.turn_running());
        assert_eq!(session.open_cursors(), 2, "a waiting client was dropped");
        go.add_permits(1);
        // the large reply is masked and stored on this test's one thread, which takes seconds on a
        // busy machine; the clients' own time counts from the end of the turn
        stage(
            &session,
            "the turn ended",
            Duration::from_secs(60),
            |session| !session.turn_running(),
        )
        .await;
        stage(
            &session,
            "the stalled clients' streams ended",
            bound,
            |session| session.open_cursors() == 0,
        )
        .await;
        drop((stalled, client));
        tokio::time::timeout(Duration::from_secs(10), server.close())
            .await
            .expect("close returns");
    }

    #[tokio::test]
    async fn connections_over_the_cap_are_answered_503() {
        let (server, _) = serve(vec![], |o| o.max_connections = 2).await;
        let address = server.address();
        let mut first = Client::connect(address).await;
        let mut second = Client::connect(address).await;
        for client in [&mut first, &mut second] {
            let response = client.call("GET", "/api/sessions/x/config", None).await;
            assert_eq!(response.status, 404);
        }
        let mut third = Client::connect(address).await;
        let response = third.call("GET", "/api/sessions/x/config", None).await;
        assert_eq!(response.status, 503, "{}", response.body);
        // the agent server's body too: one code for a busy server
        assert_eq!(
            response.body,
            json!({"code": "invalid_request", "error": TOO_MANY_CONNECTIONS})
        );
        // a freed slot serves again
        drop(first);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut again = Client::connect(address).await;
            let status = again
                .call("GET", "/api/sessions/x/config", None)
                .await
                .status;
            if status == 404 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slot was not freed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        drop(second);
        server.close().await;
    }

    /// A client that saw its connection close finds the slot free, although the accept loop has
    /// not reaped the connection's task yet.
    #[tokio::test]
    async fn a_closed_connection_no_longer_counts_against_the_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let slots = |count| Arc::new(tokio::sync::Semaphore::new(count));
        let shared = Arc::new(Shared {
            api: SessionApi::new(
                host(vec![], never_held()),
                ApiPolicy::default(),
                Default::default(),
            ),
            address,
            options: SessionHttpOptions::default(),
            shutdown: CancellationToken::new(),
            connections: slots(1),
            streams: slots(1),
            refusals: slots(1),
        });
        let mut client = Client::connect(address).await;
        let (stream, _) = listener.accept().await.unwrap();
        let slot = shared.connections.clone().try_acquire_owned().unwrap();
        let mut unreaped = tokio::task::JoinSet::new();
        unreaped.spawn(serve_connection(stream, slot, shared.clone()));
        let response = client.call("GET", "/api/sessions/x/config", None).await;
        assert_eq!(response.status, 404);
        assert_eq!(shared.connections.available_permits(), 0);
        client.stream.shutdown().await.unwrap();
        assert!(!client.fill().await, "the server closes the connection");
        assert_eq!(unreaped.len(), 1);
        assert_eq!(shared.connections.available_permits(), 1);
    }

    /// The write timeout bounds a whole response: a client that keeps reading, but slowly, does
    /// not extend it.
    #[tokio::test]
    async fn a_slowly_read_response_ends_at_the_write_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        // far less than the response, whatever a system's default is
        socket2::SockRef::from(&stream)
            .set_send_buffer_size(64 * 1024)
            .unwrap();
        let (ended, mut end) = tokio::sync::oneshot::channel::<()>();
        // at most 3 MiB a second: 64 MiB take over 20 seconds
        let reader = tokio::spawn(async move {
            let mut piece = vec![0u8; 64 * 1024];
            let mut read = 0;
            while end.try_recv().is_err() {
                read += client.read(&mut piece).await.unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            read
        });
        let response = vec![b'x'; 64 * 1024 * 1024];
        let written = tokio::time::timeout(
            Duration::from_secs(10),
            write_timed(&mut stream, Duration::from_secs(1), &response),
        )
        .await
        .expect("the write ends at its timeout");
        assert_eq!(written.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        let _ = ended.send(());
        assert!(reader.await.unwrap() > 0, "the client was reading");
    }

    /// The 503 refusals over the cap are bounded: with every refusal slot taken (each lingers
    /// while its client keeps the socket open), one more connection is closed without an answer.
    #[tokio::test]
    async fn refusals_over_the_cap_are_bounded() {
        let (server, _) = serve(vec![], |o| o.max_connections = 2).await;
        let address = server.address();
        let mut first = Client::connect(address).await;
        let mut second = Client::connect(address).await;
        for client in [&mut first, &mut second] {
            let response = client.call("GET", "/api/sessions/x/config", None).await;
            assert_eq!(response.status, 404);
        }
        let mut refused = Vec::new();
        for _ in 0..MAX_REFUSALS + 8 {
            refused.push(TcpStream::connect(address).await.unwrap());
        }
        let mut answers = Vec::new();
        for socket in &mut refused {
            let mut bytes = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(20), socket.read_to_end(&mut bytes))
                .await
                .expect("the server closes the connection");
            answers.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        let (answered, rest) = answers.split_at(MAX_REFUSALS);
        for answer in answered {
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer:?}");
        }
        assert!(
            rest.iter().any(String::is_empty),
            "every connection over the refusal slots was answered: {rest:?}"
        );
        drop(refused);
        drop((first, second));
        server.close().await;
    }

    /// Send `head` and a `body_len`-byte body without waiting for the server to read it, and
    /// return everything the server sent until it closed.
    async fn refused_with_body(address: SocketAddr, head: String, body_len: usize) -> String {
        let (mut read, mut write) = TcpStream::connect(address).await.unwrap().into_split();
        let writer = tokio::spawn(async move {
            let _ = write.write_all(head.as_bytes()).await;
            let _ = write.write_all(&vec![b'x'; body_len]).await;
        });
        let mut out = Vec::new();
        let mut scratch = [0u8; 8192];
        loop {
            match tokio::time::timeout(Duration::from_secs(10), read.read(&mut scratch)).await {
                Ok(Ok(n)) if n > 0 => out.extend_from_slice(&scratch[..n]),
                _ => break,
            }
        }
        let _ = writer.await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn refusals_before_the_body_is_read_still_reach_the_client() {
        const BODY: usize = 300 * 1024;
        let post = |port: u16, extra: &str| {
            format!(
                "POST /api/sessions HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Content-Length: {BODY}\r\n\r\n"
            )
        };
        // the size limit is checked before the browser guard, so it has its own server
        for (max, extra, status) in [
            (1024, "Content-Type: application/json\r\n", "413"),
            (BODY, "Content-Type: text/plain\r\n", "415"),
            (
                BODY,
                "Content-Type: application/json\r\nOrigin: https://evil.example\r\n",
                "403",
            ),
        ] {
            let (server, _) = serve(vec![], |o| o.max_body_bytes = max).await;
            let port = server.address().port();
            let answer = refused_with_body(server.address(), post(port, extra), BODY).await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")) && answer.ends_with('}'),
                "{status}: {answer:?}"
            );
            server.close().await;
        }
        let (server, _) = serve(vec![], |o| o.auth_token = Some("t".into())).await;
        let port = server.address().port();
        let answer = refused_with_body(
            server.address(),
            post(port, "Content-Type: application/json\r\n"),
            BODY,
        )
        .await;
        assert!(
            answer.starts_with("HTTP/1.1 401 ") && answer.ends_with('}'),
            "{answer:?}"
        );
        server.close().await;
    }

    #[tokio::test]
    async fn event_streams_leave_room_for_short_requests() {
        // 4 connections: 3 may be event streams, one is kept for short requests
        let (server, _) = serve(vec![], |o| o.max_connections = 4).await;
        let address = server.address();
        let mut control = Client::connect(address).await;
        let id = new_session(&mut control, json!({})).await;
        let mut streams = Vec::new();
        for _ in 0..3 {
            let mut watcher = Client::connect(address).await;
            watcher
                .open_sse("GET", &format!("/api/sessions/{id}/events"), &[], None)
                .await;
            streams.push(watcher);
        }
        let mut short = control;
        // a fourth stream, in any spelling, is refused and the connection keeps serving
        for path in [
            format!("/api/sessions/{id}/events"),
            format!("/api/sessions/{id}/%65vents"),
        ] {
            let refused = short.call("GET", &path, None).await;
            assert_eq!(refused.status, 503, "{path}: {}", refused.body);
            assert_eq!(refused.body["code"], "invalid_request");
        }
        let prompt = short
            .call(
                "POST",
                &format!("/api/sessions/{id}/prompt"),
                Some(json!({"text": "hi"})),
            )
            .await;
        assert_eq!(prompt.status, 503, "a prompt needs a stream slot too");
        // control requests still get through: the server full of streams can be managed
        let mode = short
            .call(
                "PUT",
                &format!("/api/sessions/{id}/mode"),
                Some(json!({"mode": "ask"})),
            )
            .await;
        assert_eq!(mode.status, 200, "{}", mode.body);
        drop(streams.pop());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut again = Client::connect(address).await;
            again
                .send("GET", &format!("/api/sessions/{id}/events"), &[], None)
                .await;
            let (status, _) = again.head().await;
            if status == 200 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slot was not freed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server.close().await;
    }

    #[tokio::test]
    async fn no_spelling_of_an_acting_route_passes_a_typed_url() {
        let (server, host) = serve(vec![], |_| {}).await;
        let address = server.address();
        let own_host = format!("127.0.0.1:{}", address.port());
        let mut client = Client::connect(address).await;
        let id = new_session(&mut client, json!({})).await;
        for (method, path) in [
            ("POST", format!("/api/sessions/{id}/cancel")),
            ("POST", format!("/api/sessions/{id}/%63ancel")),
            ("POST", format!("/api/sessions/{id}/cancel?x=1")),
            ("POST", format!("/api/sessions//{id}/cancel")),
            ("DELETE", format!("/api/sessions/{id}")),
            ("DELETE", format!("/api/sessions/{id}/")),
            ("POST", "/api/sessions".to_string()),
            ("post", "/api/sessions".to_string()),
        ] {
            let answer = exchange(
                address,
                method,
                &path,
                &[("Host", &own_host), ("Sec-Fetch-Site", "none")],
                "",
            )
            .await;
            assert!(
                answer.status == 403 || answer.status == 400,
                "{method} {path}: {} {}",
                answer.status,
                answer.body
            );
        }
        assert_eq!(host.list_sessions().unwrap().len(), 1);
        assert!(!host.session(&id).unwrap().is_closed());
        server.close().await;
    }
}

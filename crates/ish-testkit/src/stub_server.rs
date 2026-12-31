//! Scripted HTTP/1.1 stub server for testing model-provider clients.
//!
//! Binds a loopback port, records every request, and answers with scripted
//! [`Reply`] values consumed in request order (across all connections). Once
//! the script is exhausted every request gets `599 stub exhausted`.
//!
//! Depends only on `std`, `tokio` and `serde_json` so it can be
//! `#[path]`-included into other crates' tests.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

/// One piece of a streamed (chunked) body.
pub struct Chunk {
    pub bytes: Vec<u8>,
    pub delay_before: Duration,
}

pub enum Body {
    /// Sent with Content-Length.
    Full(Vec<u8>),
    /// Transfer-Encoding: chunked; each chunk is written (and flushed) after its delay.
    Stream {
        chunks: Vec<Chunk>,
        /// true: after the chunks, send the terminating chunk; false: close the TCP
        /// connection abruptly WITHOUT the terminating chunk (a broken stream).
        complete: bool,
    },
}

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    /// Wait this long after reading the request before writing the status line.
    pub delay_headers: Duration,
}

impl Reply {
    pub fn json(status: u16, body: &serde_json::Value) -> Reply {
        Reply {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Body::Full(body.to_string().into_bytes()),
            delay_headers: Duration::ZERO,
        }
    }

    pub fn text(status: u16, body: &str) -> Reply {
        Reply {
            status,
            headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
            body: Body::Full(body.as_bytes().to_vec()),
            delay_headers: Duration::ZERO,
        }
    }

    fn sse_with(chunks: Vec<Chunk>, complete: bool) -> Reply {
        Reply {
            status: 200,
            headers: vec![
                ("content-type".into(), "text/event-stream".into()),
                ("cache-control".into(), "no-cache".into()),
            ],
            body: Body::Stream { chunks, complete },
            delay_headers: Duration::ZERO,
        }
    }

    /// 200 `text/event-stream`, complete stream, no delays.
    pub fn sse(chunks: Vec<Vec<u8>>) -> Reply {
        let chunks = chunks
            .into_iter()
            .map(|bytes| Chunk {
                bytes,
                delay_before: Duration::ZERO,
            })
            .collect();
        Reply::sse_with(chunks, true)
    }

    /// Like [`Reply::sse`] but each chunk is preceded by its own delay.
    pub fn sse_slow(chunks: Vec<(Vec<u8>, Duration)>) -> Reply {
        let chunks = chunks
            .into_iter()
            .map(|(bytes, delay_before)| Chunk {
                bytes,
                delay_before,
            })
            .collect();
        Reply::sse_with(chunks, true)
    }

    /// Like [`Reply::sse`] but the connection is closed abruptly with no terminator.
    pub fn sse_broken(chunks: Vec<Vec<u8>>) -> Reply {
        let chunks = chunks
            .into_iter()
            .map(|bytes| Chunk {
                bytes,
                delay_before: Duration::ZERO,
            })
            .collect();
        Reply::sse_with(chunks, false)
    }

    pub fn with_header(mut self, k: &str, v: &str) -> Reply {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }

    pub fn with_delay_headers(mut self, d: Duration) -> Reply {
        self.delay_headers = d;
        self
    }

    /// Empty body with the given status.
    pub fn status_only(status: u16) -> Reply {
        Reply {
            status,
            headers: Vec::new(),
            body: Body::Full(Vec::new()),
            delay_headers: Duration::ZERO,
        }
    }
}

/// One SSE frame: `event: NAME\ndata: DATA\n\n` (no event line when `None`).
pub fn sse_frame(event: Option<&str>, data: &str) -> Vec<u8> {
    let mut s = String::new();
    if let Some(e) = event {
        s.push_str("event: ");
        s.push_str(e);
        s.push('\n');
    }
    s.push_str("data: ");
    s.push_str(data);
    s.push_str("\n\n");
    s.into_bytes()
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    /// Path without query.
    pub path: String,
    pub query: String,
    /// Names lowercased, in order received.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub received_at: Instant,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Body parsed as JSON; panics with the body text if it is not JSON.
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "request body is not JSON ({e}): {}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

#[derive(Default)]
struct State {
    replies: VecDeque<Reply>,
    requests: Vec<RecordedRequest>,
    conns: Vec<AbortHandle>,
    /// No request is answered before this many were recorded.
    hold_until: usize,
}

struct Shared {
    state: Mutex<State>,
}

pub struct StubServer {
    addr: std::net::SocketAddr,
    shared: Arc<Shared>,
    accept: AbortHandle,
}

impl StubServer {
    /// Binds 127.0.0.1:0 and serves on a background tokio task. Replies are
    /// consumed in request order across all connections; when exhausted every
    /// further request gets 599 "stub exhausted" and is still recorded.
    pub async fn start(replies: Vec<Reply>) -> StubServer {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                replies: replies.into(),
                ..State::default()
            }),
        });
        let accept_shared = shared.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let conn_shared = accept_shared.clone();
                let handle = tokio::spawn(async move {
                    let _ = serve_connection(stream, conn_shared).await;
                });
                let mut st = accept_shared.state.lock().unwrap();
                st.conns.retain(|h| !h.is_finished());
                st.conns.push(handle.abort_handle());
            }
        })
        .abort_handle();
        StubServer {
            addr,
            shared,
            accept,
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.shared.state.lock().unwrap().requests.clone()
    }

    pub fn request_count(&self) -> usize {
        self.shared.state.lock().unwrap().requests.len()
    }

    /// Append another scripted reply while running.
    pub fn push_reply(&self, reply: Reply) {
        self.shared.state.lock().unwrap().replies.push_back(reply);
    }

    /// Answers no request before `n` requests were recorded (or 30 s passed), so that calls which
    /// start together are all sent before the first of them hears of its reply.
    pub fn hold_replies_until(&self, n: usize) {
        self.shared.state.lock().unwrap().hold_until = n;
    }

    /// Wait until at least `n` requests were recorded; false on timeout.
    pub async fn wait_for_requests(&self, n: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.request_count() >= n {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.accept.abort();
        if let Ok(st) = self.shared.state.lock() {
            for h in &st.conns {
                h.abort();
            }
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        599 => "Stub Exhausted",
        _ => "Status",
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Read more bytes into `buf`; Ok(false) on EOF.
async fn fill(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<bool> {
    let mut tmp = [0u8; 16 * 1024];
    let n = stream.read(&mut tmp).await?;
    buf.extend_from_slice(&tmp[..n]);
    Ok(n > 0)
}

fn eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "eof")
}

/// Take one CRLF-terminated line out of `buf` (without the CRLF).
async fn read_line(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<String> {
    loop {
        if let Some(i) = find(buf, b"\r\n") {
            let line = String::from_utf8_lossy(&buf[..i]).into_owned();
            buf.drain(..i + 2);
            return Ok(line);
        }
        if !fill(stream, buf).await? {
            return Err(eof());
        }
    }
}

async fn read_exact_buf(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    n: usize,
) -> io::Result<Vec<u8>> {
    while buf.len() < n {
        if !fill(stream, buf).await? {
            return Err(eof());
        }
    }
    Ok(buf.drain(..n).collect())
}

/// Read one request. Ok(None) on clean EOF before any request bytes.
async fn read_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> io::Result<Option<RecordedRequest>> {
    let head_end = loop {
        if let Some(i) = find(buf, b"\r\n\r\n") {
            break i;
        }
        if !fill(stream, buf).await? {
            return if buf.is_empty() { Ok(None) } else { Err(eof()) };
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    buf.drain(..head_end + 4);

    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };

    if get("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
    }

    let body =
        if get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
            let mut body = Vec::new();
            loop {
                let line = read_line(stream, buf).await?;
                let size_str = line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(size_str, 16)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
                if size == 0 {
                    // trailers until the empty line
                    while !read_line(stream, buf).await?.is_empty() {}
                    break;
                }
                body.extend(read_exact_buf(stream, buf, size).await?);
                read_exact_buf(stream, buf, 2).await?; // CRLF
            }
            body
        } else if let Some(len) = get("content-length").and_then(|v| v.parse::<usize>().ok()) {
            read_exact_buf(stream, buf, len).await?
        } else {
            Vec::new()
        };

    Ok(Some(RecordedRequest {
        method,
        path,
        query,
        headers,
        body,
        received_at: Instant::now(),
    }))
}

async fn serve_connection(mut stream: TcpStream, shared: Arc<Shared>) -> io::Result<()> {
    let mut buf = Vec::new();
    while let Some(req) = read_request(&mut stream, &mut buf).await? {
        let close_requested = req
            .header("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let (reply, hold_until) = {
            let mut st = shared.state.lock().unwrap();
            st.requests.push(req);
            let reply = st.replies.pop_front();
            (
                reply.unwrap_or_else(|| Reply::text(599, "stub exhausted")),
                st.hold_until,
            )
        };
        let held = Instant::now();
        while shared.state.lock().unwrap().requests.len() < hold_until
            && held.elapsed() < Duration::from_secs(30)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let keep_open = write_reply(&mut stream, reply).await?;
        if !keep_open || close_requested {
            let _ = stream.shutdown().await;
            break;
        }
    }
    Ok(())
}

/// Write a reply; returns whether the connection may be reused.
async fn write_reply(stream: &mut TcpStream, reply: Reply) -> io::Result<bool> {
    if !reply.delay_headers.is_zero() {
        tokio::time::sleep(reply.delay_headers).await;
    }
    let mut head = format!("HTTP/1.1 {} {}\r\n", reply.status, reason(reply.status));
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    match reply.body {
        Body::Full(bytes) => {
            head.push_str(&format!(
                "content-length: {}\r\nconnection: keep-alive\r\n\r\n",
                bytes.len()
            ));
            let mut out = head.into_bytes();
            out.extend_from_slice(&bytes);
            stream.write_all(&out).await?;
            stream.flush().await?;
            Ok(true)
        }
        Body::Stream { chunks, complete } => {
            head.push_str("transfer-encoding: chunked\r\nconnection: keep-alive\r\n\r\n");
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await?;
            for chunk in chunks {
                if !chunk.delay_before.is_zero() {
                    tokio::time::sleep(chunk.delay_before).await;
                }
                if chunk.bytes.is_empty() {
                    continue; // a zero-size chunk would terminate the body
                }
                let mut out = format!("{:x}\r\n", chunk.bytes.len()).into_bytes();
                out.extend_from_slice(&chunk.bytes);
                out.extend_from_slice(b"\r\n");
                stream.write_all(&out).await?;
                stream.flush().await?;
            }
            if complete {
                stream.write_all(b"0\r\n\r\n").await?;
                stream.flush().await?;
            }
            Ok(complete)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Resp {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        chunk_times: Vec<Instant>,
        complete: bool,
    }

    struct Client {
        stream: TcpStream,
        buf: Vec<u8>,
    }

    impl Client {
        async fn connect(srv: &StubServer) -> Client {
            let stream = TcpStream::connect(srv.addr).await.unwrap();
            Client {
                stream,
                buf: Vec::new(),
            }
        }

        async fn send(&mut self, bytes: &[u8]) {
            self.stream.write_all(bytes).await.unwrap();
        }

        async fn post(&mut self, path: &str, body: &[u8]) {
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            self.send(head.as_bytes()).await;
            self.send(body).await;
        }

        async fn read_response(&mut self) -> Resp {
            let head_end = loop {
                if let Some(i) = find(&self.buf, b"\r\n\r\n") {
                    break i;
                }
                assert!(
                    fill(&mut self.stream, &mut self.buf).await.unwrap(),
                    "eof in head"
                );
            };
            let head = String::from_utf8_lossy(&self.buf[..head_end]).into_owned();
            self.buf.drain(..head_end + 4);
            let mut lines = head.split("\r\n");
            let status: u16 = lines
                .next()
                .unwrap()
                .split(' ')
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let h = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
            let mut body = Vec::new();
            let mut chunk_times = Vec::new();
            let mut complete = true;
            if let Some(len) = h("content-length") {
                let n: usize = len.parse().unwrap();
                body = read_exact_buf(&mut self.stream, &mut self.buf, n)
                    .await
                    .unwrap();
            } else if h("transfer-encoding").as_deref() == Some("chunked") {
                loop {
                    let line = match read_line(&mut self.stream, &mut self.buf).await {
                        Ok(l) => l,
                        Err(_) => {
                            complete = false;
                            break;
                        }
                    };
                    let size = usize::from_str_radix(line.trim(), 16).unwrap();
                    if size == 0 {
                        read_line(&mut self.stream, &mut self.buf).await.unwrap();
                        break;
                    }
                    match read_exact_buf(&mut self.stream, &mut self.buf, size + 2).await {
                        Ok(mut d) => {
                            chunk_times.push(Instant::now());
                            d.truncate(size);
                            body.extend(d);
                        }
                        Err(_) => {
                            complete = false;
                            break;
                        }
                    }
                }
            }
            Resp {
                status,
                headers,
                body,
                chunk_times,
                complete,
            }
        }
    }

    #[tokio::test]
    async fn records_method_path_query_headers_body() {
        let srv = StubServer::start(vec![Reply::json(200, &json!({"ok": true}))]).await;
        let mut c = Client::connect(&srv).await;
        c.send(
            b"POST /v1/chat?a=1&b=2 HTTP/1.1\r\nHost: x\r\nX-Api-Key: secret\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n{\"k\":\"v\"}",
        )
        .await;
        let r = c.read_response().await;
        assert_eq!(r.status, 200);
        assert_eq!(r.body, br#"{"ok":true}"#);
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 1);
        let q = &reqs[0];
        assert_eq!(q.method, "POST");
        assert_eq!(q.path, "/v1/chat");
        assert_eq!(q.query, "a=1&b=2");
        assert_eq!(q.header("X-API-KEY"), Some("secret"));
        assert_eq!(q.headers[0].0, "host");
        assert_eq!(q.json(), json!({"k": "v"}));
        assert!(srv.url().starts_with("http://127.0.0.1:"));
    }

    #[tokio::test]
    async fn replies_in_order_then_599_and_keep_alive() {
        let srv = StubServer::start(vec![Reply::text(200, "one"), Reply::status_only(429)]).await;
        let mut c = Client::connect(&srv).await;
        let mut got = Vec::new();
        for i in 0..3 {
            c.post(&format!("/r{i}"), b"").await;
            let r = c.read_response().await;
            got.push((r.status, r.body));
        }
        assert_eq!(got[0], (200, b"one".to_vec()));
        assert_eq!(got[1], (429, Vec::new()));
        assert_eq!(got[2], (599, b"stub exhausted".to_vec()));
        assert_eq!(srv.request_count(), 3);
    }

    #[tokio::test]
    async fn full_vs_stream_bodies() {
        let srv = StubServer::start(vec![
            Reply::text(200, "hello").with_header("x-id", "7"),
            Reply::sse(vec![sse_frame(Some("a"), "1"), sse_frame(None, "2")]),
        ])
        .await;
        let mut c = Client::connect(&srv).await;
        c.post("/", b"").await;
        let r = c.read_response().await;
        assert!(r
            .headers
            .iter()
            .any(|(k, v)| k == "content-length" && v == "5"));
        assert!(r.headers.iter().any(|(k, v)| k == "x-id" && v == "7"));
        assert_eq!(r.body, b"hello");
        c.post("/", b"").await;
        let r = c.read_response().await;
        assert!(r
            .headers
            .iter()
            .any(|(k, v)| k == "transfer-encoding" && v == "chunked"));
        assert!(r
            .headers
            .iter()
            .any(|(k, v)| k == "content-type" && v == "text/event-stream"));
        assert_eq!(r.body, b"event: a\ndata: 1\n\ndata: 2\n\n");
        assert!(r.complete);
        assert_eq!(r.chunk_times.len(), 2);
    }

    #[tokio::test]
    async fn broken_stream_has_no_terminator_and_closes() {
        let srv = StubServer::start(vec![Reply::sse_broken(vec![sse_frame(None, "x")])]).await;
        let mut c = Client::connect(&srv).await;
        c.post("/", b"").await;
        let r = c.read_response().await;
        assert!(!r.complete);
        assert_eq!(r.body, b"data: x\n\n");
        // socket is closed afterwards
        let mut tmp = [0u8; 8];
        assert_eq!(c.stream.read(&mut tmp).await.unwrap_or(0), 0);
    }

    #[tokio::test]
    async fn delay_headers_delays() {
        let srv = StubServer::start(vec![
            Reply::text(200, "late").with_delay_headers(Duration::from_millis(200))
        ])
        .await;
        let mut c = Client::connect(&srv).await;
        let t0 = Instant::now();
        c.post("/", b"").await;
        let r = c.read_response().await;
        assert!(
            t0.elapsed() >= Duration::from_millis(190),
            "{:?}",
            t0.elapsed()
        );
        assert_eq!(r.body, b"late");
    }

    #[tokio::test]
    async fn slow_chunks_are_observable_in_real_time() {
        let d = Duration::from_millis(150);
        let srv = StubServer::start(vec![Reply::sse_slow(vec![
            (sse_frame(None, "1"), Duration::ZERO),
            (sse_frame(None, "2"), d),
            (sse_frame(None, "3"), d),
        ])])
        .await;
        let mut c = Client::connect(&srv).await;
        c.post("/", b"").await;
        let r = c.read_response().await;
        assert_eq!(r.chunk_times.len(), 3);
        assert!(r.chunk_times[1] - r.chunk_times[0] >= Duration::from_millis(130));
        assert!(r.chunk_times[2] - r.chunk_times[1] >= Duration::from_millis(130));
    }

    #[tokio::test]
    async fn concurrent_connections_and_large_and_chunked_bodies() {
        let srv = StubServer::start(vec![
            Reply::status_only(200),
            Reply::status_only(200),
            Reply::status_only(200),
        ])
        .await;
        let big = vec![b'a'; 5 * 1024 * 1024];
        let mut a = Client::connect(&srv).await;
        let mut b = Client::connect(&srv).await;
        let mut c = Client::connect(&srv).await;
        a.post("/big", &big).await;
        b.send(b"POST /chunked HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n")
            .await;
        c.post("/small", b"hi").await;
        let (ra, rb, rc) = tokio::join!(a.read_response(), b.read_response(), c.read_response());
        assert_eq!((ra.status, rb.status, rc.status), (200, 200, 200));
        assert!(srv.wait_for_requests(3, Duration::from_secs(2)).await);
        let reqs = srv.requests();
        let by = |p: &str| reqs.iter().find(|r| r.path == p).unwrap().clone();
        assert_eq!(by("/big").body.len(), big.len());
        assert_eq!(by("/chunked").body, b"abcde");
        assert_eq!(by("/small").body, b"hi");
    }

    #[tokio::test]
    async fn push_reply_and_wait_for_requests() {
        let srv = StubServer::start(vec![]).await;
        assert!(!srv.wait_for_requests(1, Duration::from_millis(50)).await);
        let mut c = Client::connect(&srv).await;
        c.post("/", b"").await;
        assert_eq!(c.read_response().await.status, 599);
        srv.push_reply(Reply::text(503, "later"));
        c.post("/", b"").await;
        let r = c.read_response().await;
        assert_eq!((r.status, r.body), (503, b"later".to_vec()));
        assert!(srv.wait_for_requests(2, Duration::from_millis(50)).await);
    }

    #[tokio::test]
    async fn client_disconnect_mid_reply_does_not_break_server() {
        let srv = StubServer::start(vec![
            Reply::sse_slow(vec![(sse_frame(None, "1"), Duration::from_millis(100))]),
            Reply::text(200, "ok"),
        ])
        .await;
        {
            let mut c = Client::connect(&srv).await;
            c.post("/", b"").await;
            assert!(srv.wait_for_requests(1, Duration::from_secs(1)).await);
        } // dropped before the reply is written
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut c = Client::connect(&srv).await;
        c.post("/", b"").await;
        assert_eq!(c.read_response().await.body, b"ok");
    }
}

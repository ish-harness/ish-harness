use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::time::Instant;

use super::http::{server_request_reply, HttpTransport, Outgoing, SESSION_EXPIRED};
use super::process::{ServerProcess, StderrTail};
use super::{
    client_catalog_continue_bounded, client_catalog_page, client_notification, client_request,
    client_result, client_tool_output, client_tool_text, ClientToolOutput, MCP_LEGACY_VERSION,
    MCP_MAX_CATALOG_PAGES, MCP_MODERN_VERSION,
};

/// Longest message read from a server (a stdio line, an HTTP body or one SSE event). The MCP specification sets no message size limit; this
/// generous cap (enough for tool results carrying large base64 images) bounds the memory one
/// server can make the client hold. A longer line is discarded and the client stays usable.
pub(crate) const MCP_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// How long the reader waits for the server's stderr to close after its stdout closes, so the
/// error it reports carries the server's last words.
const STDERR_SETTLE: Duration = Duration::from_millis(500);

/// Most replies to the server's own requests (`ping` and the like) being written at once; a further
/// request meanwhile is refused with an error.
const MAX_SERVER_REQUEST_REPLIES: usize = 4;
/// Most of those errors being written at once: a server that only sends and never reads gets no more.
const MAX_SERVER_REQUEST_REFUSALS: usize = 64;

/// The reason a request fails when the client itself was closed.
pub(crate) const CLIENT_CLOSED: &str = "MCP client is closed";

/// Why a request failed, kept apart so the server's stderr tail is added exactly once, where the
/// error leaves the client, and only to failures of the connection.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RequestError {
    /// The connection failed: the server exited, closed its output or stopped reading.
    Transport(String),
    /// The server answered with an error, or its answer could not be used.
    Reply(String),
    Timeout(String),
    /// HTTP only: the server ended the session; the client opens a new one
    /// (`NativeMcpClient::after_session_expired`). `sent`: the message went out and the server
    /// answered 404 to its session id; otherwise it was held back because a session the server
    /// ended was not replaced yet.
    SessionExpired {
        sent: bool,
    },
    /// HTTP only: a page request carried a cursor from a session the server ended; the listing
    /// starts again from its first page on the new session.
    CursorOfEndedSession,
    /// HTTP only, 2026 protocol: the server found the headers of the request missing, malformed
    /// or different from its body (HTTP 400, JSON-RPC error -32020) and did not act on it.
    HeaderMismatch(String),
}

impl RequestError {
    fn message(&self) -> &str {
        match self {
            Self::Transport(message)
            | Self::Reply(message)
            | Self::Timeout(message)
            | Self::HeaderMismatch(message) => message,
            Self::SessionExpired { .. } => SESSION_EXPIRED,
            Self::CursorOfEndedSession => CURSOR_OF_ENDED_SESSION,
        }
    }
}

/// A `tools/call` the server refused because it had ended the session is not sent again by
/// itself: the server's state from the old session (what earlier calls set up) is gone, so the
/// call might not mean the same on the new one. The model gets this error and decides.
const TOOL_CALL_ON_ENDED_SESSION: &str = "MCP server ended the session (HTTP 404 for its \
     Mcp-Session-Id) before running this tool call, so the call did not run. A new session was \
     started; whatever the server kept for the old session is gone. Call the tool again if it is \
     still needed.";

/// Appended to an error that ends a `tools/call` after the server ended the session, when the
/// call never ran (the server answered 404, or it was never sent).
const TOOL_CALL_DID_NOT_RUN: &str =
    "The tool call did not run; call the tool again if it is still needed.";

const CURSOR_OF_ENDED_SESSION: &str =
    "MCP server ended the session during a paged listing; the listing starts again";

/// The last attempt to open a session that replaces one the server ended, kept under
/// `NativeMcpClient::renewing` for the requests that waited for it.
#[derive(Default)]
struct Renewal {
    /// Its error, when it failed: a request that queued behind it fails with the same error
    /// instead of trying once more in turn.
    failure: Option<RequestError>,
}

type ReplySender = oneshot::Sender<Result<Value, RequestError>>;

#[derive(Default)]
struct PendingState {
    waiters: HashMap<u64, ReplySender>,
    /// Set once the server can no longer answer; every pending and later request fails with it.
    closed: Option<String>,
}

type PendingRequests = Arc<Mutex<PendingState>>;

fn lock_pending(pending: &PendingRequests) -> std::sync::MutexGuard<'_, PendingState> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Marks the connection as finished (the first reason wins) and fails every pending request.
fn close_pending(pending: &PendingRequests, reason: String) {
    let mut state = lock_pending(pending);
    let reason = state.closed.get_or_insert(reason).clone();
    for (_, tx) in state.waiters.drain() {
        let _ = tx.send(Err(RequestError::Transport(reason.clone())));
    }
}

/// Fails every pending request with `reason` and keeps the connection usable.
fn fail_pending(pending: &PendingRequests, reason: &str) {
    for (_, tx) in lock_pending(pending).waiters.drain() {
        let _ = tx.send(Err(RequestError::Reply(reason.to_string())));
    }
}

struct PendingRequestGuard {
    pending: PendingRequests,
    request_id: u64,
}

impl PendingRequestGuard {
    fn new(pending: PendingRequests, request_id: u64) -> Self {
        Self {
            pending,
            request_id,
        }
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        lock_pending(&self.pending).waiters.remove(&self.request_id);
    }
}

/// State of a stdio connection shared by the client and its reader task.
struct StdioShared {
    /// `None` once the client stopped writing (closed, or a write could not finish in time).
    stdin: AsyncMutex<Option<tokio::process::ChildStdin>>,
    pending: PendingRequests,
    stderr: StderrTail,
    /// The values of the server's environment variables that no error repeats.
    withheld: Arc<Withheld>,
    /// Set by `close`: a write in progress gives up at once, so the client can close stdin.
    closing: tokio::sync::watch::Sender<bool>,
    /// Bounds the tasks that write replies to the server's own requests.
    reply_slots: Arc<tokio::sync::Semaphore>,
}

impl StdioShared {
    /// Registers a waiter for `request_id`, or fails at once when the server is gone.
    fn register(
        &self,
        request_id: u64,
    ) -> Result<oneshot::Receiver<Result<Value, RequestError>>, RequestError> {
        let mut state = lock_pending(&self.pending);
        if let Some(reason) = &state.closed {
            return Err(RequestError::Transport(reason.clone()));
        }
        let (tx, rx) = oneshot::channel();
        state.waiters.insert(request_id, tx);
        Ok(rx)
    }

    fn closed_reason(&self) -> Option<String> {
        lock_pending(&self.pending).closed.clone()
    }

    /// Writes one message line, finishing by `deadline`, in a task of its own: a message the
    /// server has begun to read is completed even when the caller stops waiting (its run was
    /// cancelled), so the server never sees half a message followed by the next one. A message
    /// whose caller stopped waiting before its first byte (another message was still being
    /// written) is not sent at all. Writes are serialized by the `stdin` lock. `written` is told
    /// once the whole line is in the pipe (and dropped when it never will be), for what must only
    /// be written after it.
    async fn write_line(
        shared: &Arc<Self>,
        bytes: Vec<u8>,
        deadline: Instant,
        timeout: Duration,
        written: Option<oneshot::Sender<()>>,
    ) -> Result<(), RequestError> {
        let shared = shared.clone();
        let abandoned = Arc::new(AtomicBool::new(false));
        let caller = SetOnDrop(abandoned.clone());
        let result = tokio::spawn(async move {
            let result = shared
                .write_line_now(&bytes, deadline, timeout, Some(&abandoned))
                .await;
            if let (Ok(()), Some(written)) = (&result, written) {
                let _ = written.send(());
            }
            result
        })
        .await;
        drop(caller);
        result.unwrap_or_else(|error| {
            Err(RequestError::Transport(format!(
                "Failed to write to MCP server stdin: {error}"
            )))
        })
    }

    /// Writes one message line, finishing by `deadline`, unless `abandoned` is set when its turn
    /// comes. A write that cannot finish in time leaves a partial message in the pipe, so the
    /// connection is closed for good; so does a write that fails (the reason is kept for every
    /// later request). Both happen while the `stdin` lock is still held, so that no message
    /// waiting for it is written after the partial one. Errors are not annotated with the
    /// server's stderr; the caller does that once.
    async fn write_line_now(
        &self,
        bytes: &[u8],
        deadline: Instant,
        timeout: Duration,
        abandoned: Option<&AtomicBool>,
    ) -> Result<(), RequestError> {
        let mut closing = self.closing.subscribe();
        let stalled = || {
            let reason = format!(
                "MCP server stopped reading its input: a message could not be written within {timeout:?}"
            );
            close_pending(&self.pending, reason.clone());
            RequestError::Transport(reason)
        };
        // Nothing of this message is in the pipe: it fails alone, and the write before it, which
        // has a time limit of its own, says whether the server still reads.
        let Ok(mut stdin) = tokio::time::timeout_at(deadline, self.stdin.lock()).await else {
            return Err(RequestError::Timeout(format!(
                "MCP request was not sent: another message was still being written to the server \
                 after {timeout:?}"
            )));
        };
        let Some(pipe) = stdin.as_mut() else {
            return Err(RequestError::Transport(
                self.closed_reason()
                    .unwrap_or_else(|| CLIENT_CLOSED.to_string()),
            ));
        };
        if abandoned.is_some_and(|abandoned| abandoned.load(Ordering::SeqCst)) {
            // nobody waits for this error
            return Err(RequestError::Transport(
                "MCP request was cancelled before it was written".to_string(),
            ));
        }
        let mut pipe = crate::quiet_pipe::QuietPipe(pipe);
        let write = async {
            tokio::select! {
                result = async {
                    pipe.write_all(bytes).await?;
                    pipe.flush().await
                } => result,
                _ = closing.wait_for(|closing| *closing) => {
                    Err(std::io::Error::other(CLIENT_CLOSED))
                }
            }
        };
        match tokio::time::timeout_at(deadline, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                *stdin = None;
                if self.closed_reason().is_none() {
                    // The server probably exited; let the reader record that and the stderr settle.
                    self.stderr.settle(STDERR_SETTLE).await;
                }
                // Recorded, so that later requests fail with this reason, not "client is closed".
                close_pending(
                    &self.pending,
                    format!("Failed to write to MCP server stdin: {error}"),
                );
                Err(RequestError::Transport(
                    self.closed_reason()
                        .unwrap_or_else(|| format!("Failed to write to MCP server stdin: {error}")),
                ))
            }
            Err(_) => {
                *stdin = None;
                Err(stalled())
            }
        }
    }

    /// The error as it leaves the client: a connection failure carries the server's stderr tail,
    /// and no error repeats a value of the server's environment variables.
    fn surface(&self, error: RequestError) -> String {
        match error {
            RequestError::Transport(message) if message != CLIENT_CLOSED => {
                self.with_stderr(&message)
            }
            other => bounded_error(&self.withheld.apply(other.message().to_string())),
        }
    }

    /// `message`, bounded, followed by the server's stderr tail.
    fn with_stderr(&self, message: &str) -> String {
        let message = bounded_error(&self.withheld.apply(message.to_string()));
        self.stderr
            .annotate(&message, |tail, cut| self.withheld.apply_to_tail(tail, cut))
    }
}

/// Sets the flag when dropped: how a task learns that its caller stopped waiting for it.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// One line read by [`next_line`].
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Complete,
    /// Longer than the cap; its bytes were discarded.
    TooLong,
    Eof,
}

/// The most of a line's buffer kept between lines.
const LINE_KEEP_CAPACITY: usize = 64 * 1024;
/// How much of a line over the cap is kept, to read the message's id.
const TOO_LONG_PREFIX: usize = 4096;

/// What the start of a line says about the message on it.
#[derive(Debug, PartialEq)]
enum Begins {
    /// The reply to the request of this id.
    Reply(u64),
    /// A request (with its id) or a notification (without one) of the server's own, or a copy of
    /// one that it logs. A request whose id is not within the text looks like a notification.
    NotReply(Option<Value>),
    /// Neither can be told: not a JSON object (a log line, even one that quotes a message), or
    /// one whose `id` and `method` are not within the text.
    Unknown,
}

/// Reads the `method` and `id` members at the top level of the JSON object `text` begins (which
/// may be cut short).
fn begins(text: &[u8]) -> Begins {
    let text = text.trim_ascii_start();
    if text.first() != Some(&b'{') {
        return Begins::Unknown;
    }
    let mut id = None;
    let mut asked_as = None;
    let mut is_method = false;
    let mut depth = 0usize;
    let mut index = 0;
    while index < text.len() {
        match text[index] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                let Some(outer) = depth.checked_sub(1) else {
                    break;
                };
                depth = outer;
            }
            b'"' => {
                let start = index + 1;
                let mut end = start;
                while end < text.len() && text[end] != b'"' {
                    end += if text[end] == b'\\' { 2 } else { 1 };
                }
                let Some(key) = text.get(start..end) else {
                    break;
                };
                index = end + 1;
                let Some(rest) = text.get(index..).map(<[u8]>::trim_ascii_start) else {
                    break;
                };
                // a string followed by `:` is a key
                if let (1, Some(value)) = (depth, rest.strip_prefix(b":")) {
                    if key == b"method" {
                        is_method = true;
                    }
                    if key == b"id" {
                        let value = value.trim_ascii_start();
                        asked_as = serde_json::Deserializer::from_slice(value)
                            .into_iter::<Value>()
                            .next()
                            .and_then(Result::ok)
                            .filter(|id| id.is_string() || id.is_number())
                            .or(asked_as);
                        let digits = value.iter().take_while(|b| b.is_ascii_digit()).count();
                        id = std::str::from_utf8(&value[..digits])
                            .ok()
                            .and_then(|digits| digits.parse().ok())
                            .or(id);
                    }
                }
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    if is_method {
        return Begins::NotReply(asked_as);
    }
    id.map_or(Begins::Unknown, Begins::Reply)
}

/// Reads the next newline-terminated line into `line` (without the newline), keeping at most
/// `cap` bytes in memory however long the line is. A line over the cap keeps its first
/// [`TOO_LONG_PREFIX`] bytes, so its id can still be read.
async fn next_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<Line> {
    line.clear();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if too_long || line.is_empty() {
                Line::Eof
            } else {
                Line::Complete
            });
        }
        let (chunk, used, ends) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (&available[..index], index + 1, true),
            None => (available, available.len(), false),
        };
        if !too_long {
            if line.len() + chunk.len() > cap {
                too_long = true;
                let room = TOO_LONG_PREFIX.saturating_sub(line.len());
                line.extend_from_slice(&chunk[..room.min(chunk.len())]);
                line.truncate(TOO_LONG_PREFIX);
                line.shrink_to_fit();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        reader.consume(used);
        if ends {
            return Ok(if too_long {
                Line::TooLong
            } else {
                Line::Complete
            });
        }
    }
}

/// Reads the server's stdout until it closes, routing replies to their waiters by id and answering
/// the server's own requests. Lines that are not UTF-8 JSON are skipped.
async fn read_server_output(
    stdout: tokio::process::ChildStdout,
    shared: Arc<StdioShared>,
    timeout: Duration,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        match next_line(&mut reader, &mut line, MCP_MAX_MESSAGE_BYTES).await {
            Ok(Line::Complete) => {}
            Ok(Line::TooLong) => {
                // The discarded line was most likely a reply. When its start names the id, only
                // that request fails; otherwise every pending one does, as none can be matched.
                let reason = format!(
                    "MCP server sent a message larger than {MCP_MAX_MESSAGE_BYTES} bytes; it was discarded"
                );
                // a request or notification of the server's own answers nothing: none fails
                match begins(&line) {
                    // The server may wait for the answer to its request before it goes on.
                    Begins::NotReply(Some(id)) => answer_server(
                        &shared,
                        json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32600,
                            "message": "the request is longer than the client reads",
                        }}),
                        timeout,
                    ),
                    Begins::NotReply(None) => {}
                    Begins::Reply(id) => {
                        let waiter = lock_pending(&shared.pending).waiters.remove(&id);
                        match waiter {
                            Some(tx) => {
                                let _ = tx.send(Err(RequestError::Reply(reason)));
                            }
                            None => fail_pending(&shared.pending, &reason),
                        }
                    }
                    Begins::Unknown => fail_pending(&shared.pending, &reason),
                }
                line = Vec::new();
                continue;
            }
            Ok(Line::Eof) | Err(_) => break,
        }
        // A line that is no message is skipped (a server that logs to stdout stays usable).
        // When its start names the id of a waiting request, it was that request's reply: the
        // request fails with the reason now, where it would otherwise wait out its time limit
        // with nothing to say why.
        let parsed = match std::str::from_utf8(&line).map(str::trim) {
            Ok("") => None,
            Ok(text) => Some(serde_json::from_str::<Value>(text).map_err(|_| "not valid JSON")),
            Err(_) => Some(Err("not valid UTF-8")),
        };
        if let Some(Err(what)) = &parsed {
            let waiter = match begins(&line) {
                Begins::Reply(id) => lock_pending(&shared.pending).waiters.remove(&id),
                Begins::NotReply(_) | Begins::Unknown => None,
            };
            if let Some(tx) = waiter {
                let _ = tx.send(Err(RequestError::Reply(format!(
                    "MCP server sent a reply that is {what}; it was discarded"
                ))));
            }
        }
        if line.capacity() > LINE_KEEP_CAPACITY {
            // A large message does not keep its buffer for the life of the connection.
            line = Vec::new();
        }
        let Some(Ok(message)) = parsed else {
            continue;
        };
        route_server_message(&shared, message, timeout);
    }
    shared.stderr.settle(STDERR_SETTLE).await;
    close_pending(
        &shared.pending,
        "MCP server closed its output (the process exited or closed stdout) and is not started again by itself: load \
         the session again, or connect again, to start it"
            .to_string(),
    );
}

/// Answers a request of the server's own, beside the reading of what it sends next.
fn answer_server(shared: &Arc<StdioShared>, mut reply: Value, timeout: Duration) {
    let Ok(slot) = shared.reply_slots.clone().try_acquire_owned() else {
        return;
    };
    if shared.reply_slots.available_permits() < MAX_SERVER_REQUEST_REFUSALS {
        let error = json!({"code": -32000, "message": "Too many requests at once"});
        reply = json!({"jsonrpc": "2.0", "id": reply["id"], "error": error});
    }
    let Ok(mut bytes) = serde_json::to_vec(&reply) else {
        return;
    };
    bytes.push(b'\n');
    let shared = shared.clone();
    tokio::spawn(async move {
        let _ = shared
            .write_line_now(&bytes, Instant::now() + timeout, timeout, None)
            .await;
        drop(slot);
    });
}

fn route_server_message(shared: &Arc<StdioShared>, message: Value, timeout: Duration) {
    if message.get("method").is_some() {
        // A request from the server (it carries an id) or a notification; never a reply.
        let Some(reply) = server_request_reply(&message) else {
            return;
        };
        answer_server(shared, reply, timeout);
        return;
    }
    let Some(id) = message.get("id").and_then(Value::as_u64) else {
        return;
    };
    let waiter = lock_pending(&shared.pending).waiters.remove(&id);
    if let Some(tx) = waiter {
        let _ = tx.send(client_result(&message).map_err(RequestError::Reply));
    }
}

/// Most items one catalog listing (`tools/list`, ...) may return, over all its pages.
pub const MCP_MAX_CATALOG_ITEMS: usize = 10_000;
/// Most bytes one catalog listing may return, over all its pages.
pub const MCP_MAX_CATALOG_BYTES: usize = 32 * 1024 * 1024;

/// The longest request timeout a client accepts, in seconds (one day), as for a session's MCP
/// servers.
pub use ish_data_plane::events::MCP_MAX_TIMEOUT_SECS;

/// Seconds a request may take when no timeout is given: starting the server (the version probe
/// and `initialize`), a listing, and every other request but a tool call.
pub const MCP_DEFAULT_TIMEOUT_SECS: f64 = 30.0;
/// Seconds one `tools/call` may take when no timeout is given: tools do real work, so they get
/// longer than the handshake (the same as a sandbox `bash` call).
pub const MCP_DEFAULT_TOOL_CALL_TIMEOUT_SECS: f64 = 300.0;

/// A request timeout in seconds as a duration: a finite number above zero and at most
/// [`MCP_MAX_TIMEOUT_SECS`].
pub fn checked_timeout(seconds: f64) -> Result<Duration, String> {
    if seconds.is_finite() && seconds > 0.0 && seconds <= MCP_MAX_TIMEOUT_SECS {
        Ok(Duration::from_secs_f64(seconds))
    } else {
        Err(format!(
            "MCP timeout must be a number of seconds above 0 and at most {MCP_MAX_TIMEOUT_SECS}, \
             not {seconds}"
        ))
    }
}

/// The values a server was given in its definition that must not leave the client in an error:
/// those of its environment variables (stdio) and of its headers (HTTP), where its credentials
/// are. A server may repeat one in what it writes to stderr or in an error it answers ("invalid
/// token ..."), and both become part of an error of the client, which a host logs and a session
/// stores. Each occurrence is replaced by `[value of <name>]`, before anything is cut from the
/// text, so that no cut leaves part of a value.
///
/// What this does not cover, by decision:
/// - a value in another form (decoded from a `Basic` credential, URL-encoded, JSON-escaped) or
///   shortened by the server;
/// - a value of fewer than [`Withheld::MIN_CHARS`] characters: those are switches and numbers
///   (`1`, `true`, `debug`, a port), and replacing them would garble unrelated text;
/// - the content of a tool's result, also of one flagged `isError`: it is the tool's data;
/// - a server's `args` and `url`, which are not where its credentials belong.
#[derive(Default)]
struct Withheld(Vec<(String, String)>);

impl Withheld {
    const MIN_CHARS: usize = 8;

    fn new(mut values: Vec<(String, String)>) -> Self {
        values.retain(|(_, value)| value.chars().count() >= Self::MIN_CHARS);
        // a value that contains another is replaced first
        values.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.cmp(b)));
        Self(values)
    }

    fn of_env(env: Option<&HashMap<String, String>>) -> Self {
        Self::new(
            env.into_iter()
                .flatten()
                .map(|(name, value)| (format!("[value of {name}]"), value.clone()))
                .collect(),
        )
    }

    /// A header's whole value and, when it is a scheme and a credential (`Bearer <token>`), the
    /// credential alone.
    fn of_headers(headers: Option<&HashMap<String, String>>) -> Self {
        let mut values = Vec::new();
        for (name, value) in headers.into_iter().flatten() {
            let label = format!("[value of header {name}]");
            if let Some((_, credential)) = value.trim().rsplit_once(char::is_whitespace) {
                values.push((label.clone(), credential.to_string()));
            }
            values.push((label, value.clone()));
        }
        Self::new(values)
    }

    /// `text` with each value replaced by its label, in one pass, so that a label is never
    /// searched for further values. Where several start at one place, the longest is taken.
    fn apply(&self, text: String) -> String {
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some((at, label, value)) = self
            .0
            .iter()
            .filter_map(|(label, value)| rest.find(value.as_str()).map(|at| (at, label, value)))
            .min_by_key(|(at, _, value)| (*at, usize::MAX - value.len()))
        {
            out.push_str(&rest[..at]);
            out.push_str(label);
            rest = &rest[at + value.len()..];
        }
        out.push_str(rest);
        out
    }

    /// A stderr tail with the values replaced. A tail that is `cut` (more was written) may start
    /// inside a value: such a remainder, of 4 characters or more, is replaced too.
    fn apply_to_tail(&self, tail: String, cut: bool) -> String {
        let tail = self.apply(tail);
        if !cut {
            return tail;
        }
        let remainder = self
            .0
            .iter()
            .flat_map(|(label, value)| {
                value
                    .char_indices()
                    .skip(1)
                    .map(move |(from, _)| (label, &value[from..]))
            })
            .filter(|(_, end)| end.len() >= 4 && tail.starts_with(end))
            .max_by_key(|(_, end)| end.len());
        match remainder {
            Some((label, end)) => format!("{label}{}", &tail[end.len()..]),
            None => tail,
        }
    }
}

/// Most characters of one message of a server (the message of a JSON-RPC error, mostly) that an
/// error of the client repeats. A tool's result is cut for a model and stored whole
/// ([`NativeMcpClient::cap_for_model`]); an error has no stored copy, and a server could answer
/// with megabytes of it, which a model would get in every later turn.
const MCP_MAX_ERROR_CHARS: usize = 4_000;
const MCP_ERROR_HEAD_CHARS: usize = 3_000;
const MCP_ERROR_TAIL_CHARS: usize = 1_000;

/// `message`, or its first 3,000 and last 1,000 characters around a marker that says how many
/// were left out, when it has more than 4,000.
fn bounded_error(message: &str) -> String {
    let chars = message.chars().count();
    if chars <= MCP_MAX_ERROR_CHARS {
        return message.to_string();
    }
    let head: String = message.chars().take(MCP_ERROR_HEAD_CHARS).collect();
    let tail: String = message.chars().skip(chars - MCP_ERROR_TAIL_CHARS).collect();
    format!(
        "{head}\n[... {} characters of the MCP server's message left out ...]\n{tail}",
        chars - MCP_ERROR_HEAD_CHARS - MCP_ERROR_TAIL_CHARS
    )
}

/// See [`NativeMcpClient::listed_tools`].
#[derive(Default)]
struct MirroredParameters {
    of_tool: HashMap<String, Vec<super::param_headers::ParamHeader>>,
    rejected: Vec<(String, String)>,
}

/// How long the requests to one MCP server may take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct McpTimeouts {
    /// Starting the server, a listing and every other request but a tool call.
    pub request: Duration,
    /// One `tools/call`.
    pub tool_call: Duration,
}

impl McpTimeouts {
    /// The timeouts of a server given `seconds` (checked by [`checked_timeout`]) for every
    /// request, or none: then [`MCP_DEFAULT_TIMEOUT_SECS`], and
    /// [`MCP_DEFAULT_TOOL_CALL_TIMEOUT_SECS`] for a tool call.
    pub fn of(seconds: Option<f64>) -> Result<Self, String> {
        Ok(match seconds {
            Some(seconds) => {
                let all = checked_timeout(seconds)?;
                Self {
                    request: all,
                    tool_call: all,
                }
            }
            None => Self {
                request: Duration::from_secs_f64(MCP_DEFAULT_TIMEOUT_SECS),
                tool_call: Duration::from_secs_f64(MCP_DEFAULT_TOOL_CALL_TIMEOUT_SECS),
            },
        })
    }

    /// The limit of one request of `method`.
    fn of_method(&self, method: &str) -> Duration {
        if method == "tools/call" {
            self.tool_call
        } else {
            self.request
        }
    }

    /// The longer of the two: how long a connection may be silent while a request is pending.
    pub(crate) fn longest(&self) -> Duration {
        self.request.max(self.tool_call)
    }
}

/// Sends `notifications/cancelled` for a request the client stopped waiting for (it timed out,
/// or the future was dropped because its run was cancelled), so the server can stop working on
/// it and does not run a call the model will retry. Disarmed once the request got an answer.
/// `initialize` is never cancelled (the specification forbids it), and neither is the
/// `server/discover` probe: a 2025 server must get `initialize` before any notification.
///
/// stdio: the notification is written after the request it names, never before it (a server
/// ignores a cancellation of a request it has not seen, and would then run the request), and
/// not at all when the request was never written whole.
///
/// Streamable HTTP: the notification is posted under the 2025 protocol, where closing the
/// connection does not cancel a request. Under the 2026-07-28 protocol nothing is posted:
/// closing the response stream is the cancellation there, and dropping the request closes it.
struct CancelOnDrop {
    send: Option<Box<dyn FnOnce(Vec<u8>) + Send>>,
    request_id: u64,
}

impl CancelOnDrop {
    /// `written` resolves once the request is in the server's input whole.
    fn stdio(
        shared: &Arc<StdioShared>,
        request_id: u64,
        method: &str,
        timeout: Duration,
        written: oneshot::Receiver<()>,
    ) -> Self {
        let shared = shared.clone();
        Self::new(method, request_id, true, move |mut bytes| {
            bytes.push(b'\n');
            spawn_detached(async move {
                if written.await.is_ok() {
                    let _ = shared
                        .write_line_now(&bytes, Instant::now() + timeout, timeout, None)
                        .await;
                }
            });
        })
    }

    fn http(
        http: &Arc<HttpTransport>,
        request_id: u64,
        method: &str,
        protocol_version: &str,
        timeout: Duration,
    ) -> Self {
        let http = http.clone();
        let notified = protocol_version != MCP_MODERN_VERSION;
        let protocol_version = protocol_version.to_string();
        Self::new(method, request_id, notified, move |bytes| {
            spawn_detached(async move {
                let params = json!({ "requestId": request_id });
                let delivery = http.deliver(
                    bytes,
                    Outgoing {
                        method: "notifications/cancelled",
                        params: &params,
                        protocol_version: &protocol_version,
                        param_headers: &[],
                    },
                );
                let _ = tokio::time::timeout(timeout, delivery).await;
            });
        })
    }

    /// `notified`: whether the transport cancels with a notification at all.
    fn new(
        method: &str,
        request_id: u64,
        notified: bool,
        send: impl FnOnce(Vec<u8>) + Send + 'static,
    ) -> Self {
        Self {
            send: (notified && !matches!(method, "initialize" | "server/discover"))
                .then(|| Box::new(send) as Box<dyn FnOnce(Vec<u8>) + Send>),
            request_id,
        }
    }

    fn disarm(&mut self) {
        self.send = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(send) = self.send.take() else {
            return;
        };
        let notification = client_notification(
            "notifications/cancelled",
            json!({
                "requestId": self.request_id,
                "reason": "The client stopped waiting for this request (it timed out or its run was cancelled)",
            }),
        );
        if let Ok(bytes) = serde_json::to_vec(&notification) {
            send(bytes);
        }
    }
}

/// Runs `task` on the current Tokio runtime, if there is one (a drop outside a runtime sends
/// nothing).
fn spawn_detached(task: impl std::future::Future<Output = ()> + Send + 'static) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(task);
    }
}

/// What `server/discover` found out.
enum Discovery {
    /// The server speaks the 2026 protocol.
    Modern,
    /// The server answered otherwise (an error, no 2026 version): the 2025 protocol.
    Legacy,
    /// A stdio server ended the connection instead of answering.
    ConnectionLost,
}

enum TransportBackend {
    Stdio {
        shared: Arc<StdioShared>,
        /// Boxed: a child process handle is large on Windows, and the variants should stay close
        /// in size.
        process: Box<AsyncMutex<ServerProcess>>,
    },
    /// Shared with the tasks that tell the server about abandoned requests.
    Http(Arc<HttpTransport>),
}

pub struct NativeMcpClient {
    backend: TransportBackend,
    req_id: AtomicU64,
    protocol_version: AsyncMutex<String>,
    timeouts: McpTimeouts,
    client_name: String,
    client_version: String,
    /// Most catalog pages one list request follows.
    max_catalog_pages: AtomicUsize,
    /// HTTP: held while a session that replaces one the server ended is opened, so requests that
    /// saw the same 404 open one new session between them.
    renewing: AsyncMutex<Renewal>,
    /// Counts the finished attempts to open a replacement session (see [`Renewal`]).
    renewals: AtomicU64,
    /// Where the whole text of results cut for a model is kept (`model_output`).
    pub(super) stored_outputs: std::sync::OnceLock<Arc<super::McpOutputStore>>,
    /// Streamable HTTP under the 2026 protocol: what the last tool listing said about the
    /// parameters each call sends in `Mcp-Param-*` headers too, and the tools it left out.
    mirrored: std::sync::Mutex<MirroredParameters>,
    /// The values of the server's definition that no error of this client repeats.
    withheld: Arc<Withheld>,
}

pub use super::process::StdioServer;

impl NativeMcpClient {
    /// Starts a stdio server with `timeout_secs` for every request.
    pub async fn start_stdio(
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeout_secs: f64,
    ) -> Result<Self, String> {
        let timeouts = McpTimeouts::of(Some(timeout_secs))?;
        Self::start_stdio_with_client_info(command, cwd, env, timeouts, None, None).await
    }

    pub async fn start_stdio_with_client_info(
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeouts: McpTimeouts,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        let server = StdioServer {
            command,
            argv0: None,
            cwd,
            env,
        };
        Self::start_stdio_server(server, timeouts, client_name, client_version).await
    }

    pub async fn start_stdio_server(
        server: StdioServer,
        timeouts: McpTimeouts,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        if server.command.is_empty() {
            return Err("MCP stdio command cannot be empty".to_string());
        }
        let spawn = || {
            Self::spawn_stdio(
                &server,
                timeouts,
                client_name.clone(),
                client_version.clone(),
            )
        };

        let client = spawn().await?;
        match client.discover().await {
            Discovery::Modern => {
                *client.protocol_version.lock().await = MCP_MODERN_VERSION.to_string();
                return Ok(client);
            }
            Discovery::Legacy => {
                *client.protocol_version.lock().await = MCP_LEGACY_VERSION.to_string();
                let result = client.open_session().await;
                // A server that answers the probe with an error and then exits is not gone yet
                // when its answer is read: the `initialize` that follows finds it gone.
                let gone = matches!(result, Err(RequestError::Transport(_)))
                    && client.connection_lost().is_some();
                if !gone {
                    return client.started(result).await;
                }
            }
            Discovery::ConnectionLost => {}
        }
        // A server that accepts nothing but `initialize` as its first message (as the 2025
        // protocol asks) may exit on `server/discover`, with or without an answer to it: it is
        // started once more and opened with `initialize` straight away.
        client.close().await;
        let client = spawn().await?;
        *client.protocol_version.lock().await = MCP_LEGACY_VERSION.to_string();
        let result = client.open_session().await;
        client.started(result).await
    }

    /// The client of a stdio server whose start ended with `result`: closed (with the server's
    /// stderr in the error) when that is an error.
    async fn started(self, result: Result<(), RequestError>) -> Result<Self, String> {
        if let Err(error) = result {
            self.close().await;
            return Err(match &self.backend {
                TransportBackend::Stdio { shared, .. } => shared.with_stderr(error.message()),
                TransportBackend::Http(_) => {
                    bounded_error(&self.withheld.apply(error.message().to_string()))
                }
            });
        }
        Ok(self)
    }

    /// Starts a stdio server process and its reader, without any message sent.
    async fn spawn_stdio(
        server: &StdioServer,
        timeouts: McpTimeouts,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        let withheld = Arc::new(Withheld::of_env(server.env.as_ref()));
        let mut cmd = super::process::server_command(server)
            .map_err(|e| format!("Failed to spawn MCP process: {e}"))?;
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        crate::os_sandbox::prepare_child_signal();
        let mut process = ServerProcess::spawn(cmd)
            .await
            .map_err(|e| format!("Failed to spawn MCP process: {e}"))?;
        let child = process.child_mut();
        let stdin = child.stdin.take().ok_or("Failed to open child stdin")?;
        let stdout = child.stdout.take().ok_or("Failed to open child stdout")?;
        let stderr = child.stderr.take().ok_or("Failed to open child stderr")?;

        let shared = Arc::new(StdioShared {
            stdin: AsyncMutex::new(Some(stdin)),
            pending: PendingRequests::default(),
            stderr: StderrTail::drain(stderr),
            closing: tokio::sync::watch::Sender::new(false),
            reply_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_SERVER_REQUEST_REPLIES + MAX_SERVER_REQUEST_REFUSALS,
            )),
            withheld: withheld.clone(),
        });
        tokio::spawn(read_server_output(stdout, shared.clone(), timeouts.request));

        let client = Self {
            backend: TransportBackend::Stdio {
                shared: shared.clone(),
                process: Box::new(AsyncMutex::new(process)),
            },
            req_id: AtomicU64::new(1),
            protocol_version: AsyncMutex::new(MCP_MODERN_VERSION.to_string()),
            timeouts,
            client_name: client_name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "ish".to_string()),
            client_version: client_version
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
            max_catalog_pages: AtomicUsize::new(MCP_MAX_CATALOG_PAGES),
            renewing: AsyncMutex::new(Renewal::default()),
            renewals: AtomicU64::new(0),
            stored_outputs: Default::default(),
            mirrored: Default::default(),
            withheld,
        };
        Ok(client)
    }

    /// Starts a Streamable HTTP client with `timeout_secs` for every request.
    pub async fn start_http(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeout_secs: f64,
    ) -> Result<Self, String> {
        let timeouts = McpTimeouts::of(Some(timeout_secs))?;
        Self::start_http_with_client_info(url, headers, timeouts, None, None).await
    }

    pub async fn start_http_with_client_info(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeouts: McpTimeouts,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        let withheld = Arc::new(Withheld::of_headers(headers.as_ref()));
        let mcp_client = Self {
            backend: TransportBackend::Http(Arc::new(HttpTransport::new(url, headers, timeouts)?)),
            req_id: AtomicU64::new(1),
            protocol_version: AsyncMutex::new(MCP_MODERN_VERSION.to_string()),
            timeouts,
            client_name: client_name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "ish".to_string()),
            client_version: client_version
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
            max_catalog_pages: AtomicUsize::new(MCP_MAX_CATALOG_PAGES),
            renewing: AsyncMutex::new(Renewal::default()),
            renewals: AtomicU64::new(0),
            stored_outputs: Default::default(),
            mirrored: Default::default(),
            withheld,
        };

        mcp_client.initialize().await?;
        Ok(mcp_client)
    }

    pub async fn initialize(&self) -> Result<(), String> {
        self.initialize_raw()
            .await
            .map_err(|error| self.surface(error))
    }

    /// Discovers the protocol version and, for the 2025 protocol, opens the session.
    async fn initialize_raw(&self) -> Result<(), RequestError> {
        match self.discover().await {
            Discovery::Modern => {
                *self.protocol_version.lock().await = MCP_MODERN_VERSION.to_string();
                Ok(())
            }
            Discovery::Legacy => {
                *self.protocol_version.lock().await = MCP_LEGACY_VERSION.to_string();
                self.open_session().await
            }
            Discovery::ConnectionLost => Err(RequestError::Transport(
                self.connection_lost()
                    .unwrap_or_else(|| "MCP server closed the connection".to_string()),
            )),
        }
    }

    /// Asks the server for the protocol versions it supports (`server/discover`, 2026 protocol).
    async fn discover(&self) -> Discovery {
        let discovery = self.request("server/discover", &json!({})).await.ok();
        let has_modern = discovery
            .as_ref()
            .and_then(|v| v.get("supportedVersions"))
            .and_then(Value::as_array)
            .is_some_and(|versions| {
                versions
                    .iter()
                    .any(|v| v.as_str() == Some(MCP_MODERN_VERSION))
            });
        if has_modern {
            Discovery::Modern
        } else if discovery.is_none() && self.connection_lost().is_some() {
            Discovery::ConnectionLost
        } else {
            Discovery::Legacy
        }
    }

    /// Why a stdio server's connection ended, once it has (never for HTTP).
    fn connection_lost(&self) -> Option<String> {
        match &self.backend {
            TransportBackend::Stdio { shared, .. } => shared.closed_reason(),
            TransportBackend::Http(_) => None,
        }
    }

    /// The 2025 protocol's `initialize` and `notifications/initialized`, at the protocol version
    /// set (when a session the server ended is replaced, the version negotiated first is offered
    /// again). Nothing here opens a new session on a 404.
    async fn open_session(&self) -> Result<(), RequestError> {
        let init_result = self.request("initialize", &json!({})).await?;
        if let Some(negotiated) = init_result.get("protocolVersion").and_then(Value::as_str) {
            *self.protocol_version.lock().await = negotiated.to_string();
        }
        // Over HTTP the new session becomes usable only once the server accepted this; if it
        // fails, the session stays unusable and the next message opens one again.
        self.notify("notifications/initialized", &json!({})).await
    }

    pub async fn send_request(&self, method: &str, params: &Value) -> Result<Value, String> {
        self.exchange(method, params)
            .await
            .map_err(|error| self.surface(error))
    }

    /// One request, with a new session opened (and the request sent again, when that is safe) if
    /// the server ended the current one.
    async fn exchange(&self, method: &str, params: &Value) -> Result<Value, RequestError> {
        match self.request(method, params).await {
            Err(RequestError::SessionExpired { sent }) => {
                let renewal = self.after_session_expired(method, params, sent);
                // One deadline for the whole: the wait for a new session and its opening, then
                // the request on it.
                let deadline = self.timeouts.of_method(method) * 2;
                let result = tokio::time::timeout(deadline, renewal)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "{SESSION_EXPIRED}, and no new session was ready within {deadline:?}"
                        )))
                    });
                result.map_err(|error| Self::with_tool_call_note(method, error))
            }
            // The server did not act on the call: the parameters it wants in headers are not
            // the ones this client knows (the tool changed, or was never listed here). As the
            // specification advises, the tools are listed again and the call is sent once more,
            // if that changes its headers.
            Err(RequestError::HeaderMismatch(refusal)) if method == "tools/call" => {
                // One time limit, that of the call, for the listing and the second call.
                let limit = self.timeouts.of_method(method);
                let recovery = async {
                    let before = self.param_headers(params);
                    let listed = Box::pin(self.list_catalog("tools")).await;
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                    // a tool the new listing no longer offers is not called
                    let rejected = self.rejected_tools().iter().any(|(tool, _)| tool == name);
                    if listed.is_err() || rejected || self.param_headers(params) == before {
                        return Err(RequestError::Reply(refusal));
                    }
                    self.request(method, params)
                        .await
                        .map_err(|error| match error {
                            RequestError::HeaderMismatch(refusal) => RequestError::Reply(refusal),
                            other => other,
                        })
                };
                tokio::time::timeout(limit, recovery)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "MCP server refused the headers of the request, and the call was not \
                             answered within {limit:?} of listing its tools again"
                        )))
                    })
            }
            other => other,
        }
    }

    /// The `Mcp-Param-*` headers of the `tools/call` with `params`, from what the last tool
    /// listing said about the tool; none for a tool that was not listed.
    fn param_headers(&self, params: &Value) -> Result<Vec<(String, String)>, String> {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let mirrored = self.mirrored();
        match mirrored.of_tool.get(name) {
            Some(headers) => super::param_headers::header_values(
                headers,
                params.get("arguments").unwrap_or(&Value::Null),
            ),
            None => Ok(Vec::new()),
        }
    }

    fn mirrored(&self) -> std::sync::MutexGuard<'_, MirroredParameters> {
        self.mirrored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The tools the last listing left out because their definitions break the rules for
    /// `x-mcp-header`, each with the reason (Streamable HTTP under the 2026 protocol; empty
    /// otherwise).
    pub fn rejected_tools(&self) -> Vec<(String, String)> {
        self.mirrored().rejected.clone()
    }

    /// A tool listing as this client gives it. Over Streamable HTTP under the 2026 protocol a
    /// tool whose `x-mcp-header` annotations are invalid is left out, as the specification
    /// requires, and the annotated parameters of the others are kept for their calls.
    async fn listed_tools(&self, tools: Vec<Value>) -> Vec<Value> {
        let modern = *self.protocol_version.lock().await == MCP_MODERN_VERSION;
        if !modern || !matches!(self.backend, TransportBackend::Http(_)) {
            return tools;
        }
        let mut next = MirroredParameters::default();
        let tools = tools
            .into_iter()
            .filter(|tool| {
                let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
                match super::param_headers::param_headers(tool) {
                    Ok(headers) => {
                        if !headers.is_empty() {
                            next.of_tool.insert(name.to_string(), headers);
                        }
                        true
                    }
                    Err(reason) => {
                        next.rejected.push((name.to_string(), reason));
                        false
                    }
                }
            })
            .collect();
        *self.mirrored() = next;
        tools
    }

    /// For a `tools/call` that ends with the session error, the note that it did not run: true
    /// for every such error, since the call either got a 404 or was never sent.
    fn with_tool_call_note(method: &str, error: RequestError) -> RequestError {
        match error {
            RequestError::Transport(message) | RequestError::Timeout(message)
                if method == "tools/call" && message.starts_with(SESSION_EXPIRED) =>
            {
                RequestError::Transport(format!("{message}. {TOOL_CALL_DID_NOT_RUN}"))
            }
            other => other,
        }
    }

    /// A request the server refused because it ended the session (HTTP 404 for the session id;
    /// the MCP specification then requires a new session, opened with an `initialize` that
    /// carries no session id), or one held back because that session was not replaced yet.
    /// Opens one session (once for every request that saw the same 404; at most one
    /// `initialize` per request), then sends the request on it, except a `tools/call` the
    /// server already received (`sent`), which fails with [`TOOL_CALL_ON_ENDED_SESSION`] and
    /// lets later calls use the new session, and a page request with a cursor from the ended
    /// session, which restarts the listing. A 404 on the new session fails the request.
    async fn after_session_expired(
        &self,
        method: &str,
        params: &Value,
        sent: bool,
    ) -> Result<Value, RequestError> {
        self.open_new_session().await?;
        if sent && method == "tools/call" {
            return Err(RequestError::Reply(TOOL_CALL_ON_ENDED_SESSION.to_string()));
        }
        if method.ends_with("/list") && params.get("cursor").is_some() {
            return Err(RequestError::CursorOfEndedSession);
        }
        self.request(method, params)
            .await
            .map_err(Self::expired_again)
    }

    /// Opens the session that replaces one the server ended, unless a request that saw the same
    /// 404 already did. A request that waited while another attempt failed gets that attempt's
    /// error instead of trying again in turn; a later request tries again.
    async fn open_new_session(&self) -> Result<(), RequestError> {
        let TransportBackend::Http(http) = &self.backend else {
            return Err(RequestError::SessionExpired { sent: false });
        };
        let attempts_before = self.renewals.load(Ordering::SeqCst);
        let mut renewal = self.renewing.lock().await;
        if !http.needs_new_session() {
            return Ok(());
        }
        if self.renewals.load(Ordering::SeqCst) != attempts_before {
            if let Some(error) = &renewal.failure {
                return Err(error.clone());
            }
        }
        let result = self.open_session().await.map_err(|error| {
            RequestError::Transport(format!(
                "{SESSION_EXPIRED}, and a new session could not be opened: {}",
                error.message()
            ))
        });
        renewal.failure = result.as_ref().err().cloned();
        self.renewals.fetch_add(1, Ordering::SeqCst);
        result
    }

    /// A message sent again on a new session ended like the first: an error, not another try.
    fn expired_again(error: RequestError) -> RequestError {
        match error {
            RequestError::SessionExpired { .. } => RequestError::Transport(format!(
                "{SESSION_EXPIRED} again, after a new session was opened"
            )),
            other => other,
        }
    }

    /// An error as it leaves the client: a connection failure of a stdio server carries its
    /// stderr tail ([`StdioShared::surface`]), and no error repeats a value of the server's
    /// environment variables or headers ([`Withheld`]).
    fn surface(&self, error: RequestError) -> String {
        match &self.backend {
            TransportBackend::Stdio { shared, .. } => shared.surface(error),
            TransportBackend::Http(_) => {
                bounded_error(&self.withheld.apply(error.message().to_string()))
            }
        }
    }

    async fn request(&self, method: &str, params: &Value) -> Result<Value, RequestError> {
        let req_id = self.req_id.fetch_add(1, Ordering::SeqCst);
        let proto = self.protocol_version.lock().await.clone();
        let timeout = self.timeouts.of_method(method);

        match &self.backend {
            TransportBackend::Stdio { shared, .. } => {
                let deadline = Instant::now() + timeout;
                let rx = shared.register(req_id)?;
                let _pending_guard = PendingRequestGuard::new(shared.pending.clone(), req_id);

                let raw_val = client_request(
                    json!(req_id),
                    method,
                    params.clone(),
                    &proto,
                    &self.client_name,
                    &self.client_version,
                );
                let raw_str = serde_json::to_string(&raw_val).map_err(|e| {
                    RequestError::Reply(format!("Failed to serialize MCP request: {e}"))
                })?;
                let mut raw_bytes = raw_str.into_bytes();
                raw_bytes.push(b'\n');

                // If this future is dropped (the run was cancelled) or the request times out, the
                // server is told to stop working on it; the notification is written after the
                // request, which is always written whole.
                let (written, was_written) = oneshot::channel();
                let mut cancel = CancelOnDrop::stdio(shared, req_id, method, timeout, was_written);
                StdioShared::write_line(shared, raw_bytes, deadline, timeout, Some(written))
                    .await?;

                match tokio::time::timeout_at(deadline, rx).await {
                    Ok(Ok(result)) => {
                        cancel.disarm();
                        result
                    }
                    Ok(Err(_)) => Err(RequestError::Transport(
                        shared
                            .closed_reason()
                            .unwrap_or_else(|| "MCP request channel closed".into()),
                    )),
                    Err(_) => Err(RequestError::Timeout(format!(
                        "MCP request timed out after {timeout:?}"
                    ))),
                }
            }
            TransportBackend::Http(http) => {
                let raw_val = client_request(
                    json!(req_id),
                    method,
                    params.clone(),
                    &proto,
                    &self.client_name,
                    &self.client_version,
                );
                let body = serde_json::to_vec(&raw_val).map_err(|e| {
                    RequestError::Reply(format!("Failed to serialize MCP request: {e}"))
                })?;
                let param_headers = if method == "tools/call" && proto == MCP_MODERN_VERSION {
                    self.param_headers(params).map_err(RequestError::Reply)?
                } else {
                    Vec::new()
                };
                let mut cancel = CancelOnDrop::http(http, req_id, method, &proto, timeout);
                let exchange = http.request(
                    req_id,
                    body,
                    Outgoing {
                        method,
                        params,
                        protocol_version: &proto,
                        param_headers: &param_headers,
                    },
                );
                let result = tokio::time::timeout(timeout, exchange)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "MCP request timed out after {timeout:?}"
                        )))
                    });
                if !matches!(result, Err(RequestError::Timeout(_))) {
                    cancel.disarm();
                }
                result
            }
        }
    }

    /// Sends a notification. On HTTP, a 404 for the session id opens a new session (as for a
    /// request) and the notification is sent once more on it.
    pub async fn send_notification(&self, method: &str, params: &Value) -> Result<(), String> {
        let result = match self.notify(method, params).await {
            Err(RequestError::SessionExpired { .. }) => match self.open_new_session().await {
                Ok(()) => self
                    .notify(method, params)
                    .await
                    .map_err(Self::expired_again),
                Err(error) => Err(error),
            },
            other => other,
        };
        result.map_err(|error| self.surface(error))
    }

    /// Sends a notification once; a 404 for the session id is returned as such.
    async fn notify(&self, method: &str, params: &Value) -> Result<(), RequestError> {
        let raw_val = client_notification(method, params.clone());
        let raw_str = serde_json::to_string(&raw_val).map_err(|e| {
            RequestError::Reply(format!("Failed to serialize MCP notification: {e}"))
        })?;
        match &self.backend {
            TransportBackend::Stdio { shared, .. } => {
                let mut raw_bytes = raw_str.into_bytes();
                raw_bytes.push(b'\n');
                StdioShared::write_line(
                    shared,
                    raw_bytes,
                    Instant::now() + self.timeouts.request,
                    self.timeouts.request,
                    None,
                )
                .await
            }
            TransportBackend::Http(http) => {
                let proto = self.protocol_version.lock().await.clone();
                let exchange = http.deliver(
                    raw_str.into_bytes(),
                    Outgoing {
                        method,
                        params,
                        protocol_version: &proto,
                        param_headers: &[],
                    },
                );
                tokio::time::timeout(self.timeouts.request, exchange)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "MCP notification timed out after {:?}",
                            self.timeouts.request
                        )))
                    })
            }
        }
    }

    async fn list_catalog(&self, kind: &str) -> Result<Vec<Value>, String> {
        let method = format!("{kind}/list");
        let mut cursor: Option<String> = None;
        let mut seen_cursors: Vec<String> = Vec::new();
        let mut items: Vec<Value> = Vec::new();
        let mut pages = 0;
        let mut restarted = false;
        let mut listed_bytes = 0usize;

        loop {
            let params = if let Some(ref c) = cursor {
                json!({"cursor": c})
            } else {
                json!({})
            };
            let result = match self.exchange(&method, &params).await {
                // The server ended the session mid-listing: its cursors mean nothing on the new
                // session, so the listing starts again (once).
                Err(RequestError::CursorOfEndedSession) if !restarted => {
                    restarted = true;
                    cursor = None;
                    seen_cursors.clear();
                    items.clear();
                    pages = 0;
                    listed_bytes = 0;
                    continue;
                }
                other => other.map_err(|error| self.surface(error))?,
            };
            listed_bytes += serde_json::to_vec(&result).map_or(0, |bytes| bytes.len());
            let (page_items, next_cursor) = client_catalog_page(&result, kind)?;
            items.extend(page_items);
            if items.len() > MCP_MAX_CATALOG_ITEMS || listed_bytes > MCP_MAX_CATALOG_BYTES {
                return Err(format!(
                    "MCP server listed more than {MCP_MAX_CATALOG_ITEMS} {kind} or more than \
                     {MCP_MAX_CATALOG_BYTES} bytes of them; the listing was refused"
                ));
            }
            pages += 1;

            let should_continue = client_catalog_continue_bounded(
                next_cursor.as_deref(),
                &seen_cursors,
                pages,
                self.max_catalog_pages(),
            )?;
            if !should_continue {
                return Ok(if kind == "tools" {
                    self.listed_tools(items).await
                } else {
                    items
                });
            }
            let next = next_cursor.ok_or("Catalog pagination expected cursor")?;
            seen_cursors.push(next.clone());
            cursor = Some(next);
        }
    }

    /// Follow at most `pages` catalog pages per list request (at least 1).
    pub fn set_max_catalog_pages(&self, pages: usize) {
        self.max_catalog_pages
            .store(pages.max(1), Ordering::Relaxed);
    }

    /// Most catalog pages one list request follows.
    pub fn max_catalog_pages(&self) -> usize {
        self.max_catalog_pages.load(Ordering::Relaxed)
    }

    pub async fn list_tools(&self) -> Result<Vec<Value>, String> {
        self.list_catalog("tools").await
    }

    pub async fn call_tool(&self, name: &str, arguments: &Value) -> Result<String, String> {
        let params = json!({"name": name, "arguments": arguments});
        let result = self.send_request("tools/call", &params).await?;
        Ok(client_tool_text(&result))
    }

    /// `tools/call` as typed output: the server's `isError` flag and the content as parts
    /// (images included). [`NativeMcpClient::call_tool`] is its text form.
    pub async fn call_tool_output(
        &self,
        name: &str,
        arguments: &Value,
    ) -> Result<ClientToolOutput, String> {
        let params = json!({"name": name, "arguments": arguments});
        let result = self.send_request("tools/call", &params).await?;
        Ok(client_tool_output(&result))
    }

    pub async fn list_resources(&self) -> Result<Vec<Value>, String> {
        self.list_catalog("resources").await
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value, String> {
        let params = json!({"uri": uri});
        self.send_request("resources/read", &params).await
    }

    pub async fn list_prompts(&self) -> Result<Vec<Value>, String> {
        self.list_catalog("prompts").await
    }

    pub async fn get_prompt(&self, name: &str, arguments: Option<&Value>) -> Result<Value, String> {
        let params = json!({
            "name": name,
            "arguments": arguments.unwrap_or(&json!({})),
        });
        self.send_request("prompts/get", &params).await
    }

    /// Ends the connection. For a stdio server this closes its stdin, gives it a moment to exit,
    /// then ends it and every process it started; pending and later requests fail at once.
    /// Dropping the client without calling this kills them without the grace period.
    pub async fn close(&self) {
        if let TransportBackend::Stdio { shared, process } = &self.backend {
            close_pending(&shared.pending, CLIENT_CLOSED.to_string());
            // A write in progress (to a server that stopped reading) gives up on this signal and
            // releases stdin, so the server always sees end of input before it is signalled.
            shared.closing.send_replace(true);
            shared.stdin.lock().await.take();
            process.lock().await.terminate().await;
        }
        if let TransportBackend::Http(http) = &self.backend {
            let proto = self.protocol_version.lock().await.clone();
            http.close(&proto).await;
        }
    }
}

#[cfg(test)]
mod pending_request_tests {
    use super::{
        close_pending, next_line, Line, PendingRequestGuard, PendingRequests, RequestError,
    };
    use tokio::sync::oneshot;

    #[test]
    fn pending_request_is_removed_when_waiter_is_cancelled() {
        let pending = PendingRequests::default();
        let (tx, _rx) = oneshot::channel();
        pending.lock().unwrap().waiters.insert(42, tx);

        {
            let _guard = PendingRequestGuard::new(pending.clone(), 42);
            assert_eq!(pending.lock().unwrap().waiters.len(), 1);
            // Dropping the request future drops this guard, including on cancellation.
        }

        assert!(pending.lock().unwrap().waiters.is_empty());
    }

    #[test]
    fn closing_fails_pending_requests_with_the_first_reason() {
        let pending = PendingRequests::default();
        let (tx, mut rx) = oneshot::channel();
        pending.lock().unwrap().waiters.insert(7, tx);
        close_pending(&pending, "server exited".into());
        close_pending(&pending, "client closed".into());
        assert_eq!(
            rx.try_recv().unwrap(),
            Err(RequestError::Transport("server exited".to_string()))
        );
        assert_eq!(
            pending.lock().unwrap().closed.as_deref(),
            Some("server exited")
        );
    }

    #[test]
    fn a_timeout_must_be_a_positive_number_of_seconds_up_to_a_day() {
        use super::checked_timeout;
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e19, 86_400.5] {
            assert!(checked_timeout(bad).is_err(), "{bad}");
        }
        assert_eq!(
            checked_timeout(0.25).unwrap(),
            std::time::Duration::from_millis(250)
        );
        assert!(checked_timeout(86_400.0).is_ok());
    }

    /// Without a timeout a tool call gets longer than the other requests; a timeout is for all.
    #[test]
    fn a_tool_call_gets_longer_than_other_requests_unless_a_timeout_is_given() {
        use super::McpTimeouts;
        use std::time::Duration;
        let defaults = McpTimeouts::of(None).unwrap();
        assert_eq!(defaults.request, Duration::from_secs(30));
        assert_eq!(defaults.tool_call, Duration::from_secs(300));
        assert_eq!(defaults.of_method("tools/call"), Duration::from_secs(300));
        for other in ["initialize", "server/discover", "tools/list", "prompts/get"] {
            assert_eq!(
                defaults.of_method(other),
                Duration::from_secs(30),
                "{other}"
            );
        }
        assert_eq!(defaults.longest(), Duration::from_secs(300));
        let given = McpTimeouts::of(Some(45.0)).unwrap();
        assert_eq!(given.request, Duration::from_secs(45));
        assert_eq!(given.tool_call, Duration::from_secs(45));
        assert!(McpTimeouts::of(Some(0.0)).is_err());
    }

    #[test]
    fn the_id_of_a_cut_off_message_is_read_from_its_top_level() {
        use super::{begins, Begins};
        assert_eq!(
            begins(br#"{"jsonrpc":"2.0","id":17,"result":{"text":"xx"#),
            Begins::Reply(17)
        );
        assert_eq!(
            begins(br#"{"result":{"id":3,"a":"x\"id\":9"},"id" : 42}"#),
            Begins::Reply(42)
        );
        assert_eq!(
            begins(br#"{"jsonrpc":"2.0","id":4,"method":"ping","params":"xx"#),
            Begins::NotReply(Some(4.into()))
        );
        assert_eq!(
            begins(br#"{"method":"ping","id":"s-1","params":"xx"#),
            Begins::NotReply(Some("s-1".into()))
        );
        assert_eq!(
            begins(br#"{"jsonrpc":"2.0","method":"note","params":{"id":4,"data":"xx"#),
            Begins::NotReply(None)
        );
        for unknown in [
            br#"{"result":{"id":3,"text":"xxxxx"#.as_slice(),
            br#"{"id":"text-id","result":1}"#,
            b"not json",
        ] {
            assert_eq!(begins(unknown), Begins::Unknown);
        }
    }

    #[tokio::test]
    async fn line_reader_discards_lines_over_the_cap_and_keeps_going() {
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(b"short\n");
        input.extend(std::iter::repeat_n(b'x', 100));
        input.extend_from_slice(b"\nafter\r\ntail-no-eol");
        // A small read buffer makes the long line arrive in many pieces.
        let mut reader = tokio::io::BufReader::with_capacity(7, &input[..]);
        let mut line = Vec::new();
        let cap = 16;

        assert_eq!(
            next_line(&mut reader, &mut line, cap).await.unwrap(),
            Line::Complete
        );
        assert_eq!(line, b"short");
        assert_eq!(
            next_line(&mut reader, &mut line, cap).await.unwrap(),
            Line::TooLong
        );
        assert!(line.capacity() <= cap + 7, "kept {} bytes", line.capacity());
        assert_eq!(
            next_line(&mut reader, &mut line, cap).await.unwrap(),
            Line::Complete
        );
        assert_eq!(line, b"after\r");
        assert_eq!(
            next_line(&mut reader, &mut line, cap).await.unwrap(),
            Line::Complete
        );
        assert_eq!(line, b"tail-no-eol");
        assert_eq!(
            next_line(&mut reader, &mut line, cap).await.unwrap(),
            Line::Eof
        );
    }
}

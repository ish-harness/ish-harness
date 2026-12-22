use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

/// Most replies to the server's own requests (`ping` and the like) being written at once; further
/// requests while that many are in flight go unanswered.
const MAX_SERVER_REQUEST_REPLIES: usize = 4;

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
}

impl RequestError {
    fn message(&self) -> &str {
        match self {
            Self::Transport(message) | Self::Reply(message) | Self::Timeout(message) => message,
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

    /// Writes one message line, finishing by `deadline`. A write that cannot finish in time leaves
    /// a partial message in the pipe, so the connection is closed for good. Errors are not
    /// annotated with the server's stderr; the caller does that once.
    async fn write_line(
        &self,
        bytes: &[u8],
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(), RequestError> {
        let mut closing = self.closing.subscribe();
        let write = async {
            let mut stdin = self.stdin.lock().await;
            let Some(pipe) = stdin.as_mut() else {
                return Err(self
                    .closed_reason()
                    .unwrap_or_else(|| CLIENT_CLOSED.to_string()));
            };
            let result = tokio::select! {
                result = async {
                    pipe.write_all(bytes).await?;
                    pipe.flush().await
                } => result,
                _ = closing.wait_for(|closing| *closing) => {
                    Err(std::io::Error::other(CLIENT_CLOSED))
                }
            };
            if result.is_err() {
                *stdin = None;
            }
            Ok(result)
        };
        match tokio::time::timeout_at(deadline, write).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => {
                if self.closed_reason().is_none() {
                    // The server probably exited; let the reader record that and the stderr settle.
                    self.stderr.settle(STDERR_SETTLE).await;
                }
                Err(RequestError::Transport(
                    self.closed_reason()
                        .unwrap_or_else(|| format!("Failed to write to MCP server stdin: {error}")),
                ))
            }
            Ok(Err(reason)) => Err(RequestError::Transport(reason)),
            Err(_) => {
                let reason = format!(
                    "MCP server stopped reading its input: a message could not be written within {timeout:?}"
                );
                if let Ok(mut stdin) = self.stdin.try_lock() {
                    *stdin = None;
                }
                close_pending(&self.pending, reason.clone());
                Err(RequestError::Transport(reason))
            }
        }
    }

    /// The error as it leaves the client: a connection failure carries the server's stderr tail.
    fn surface(&self, error: RequestError) -> String {
        match error {
            RequestError::Transport(message) if message != CLIENT_CLOSED => {
                self.stderr.annotate(&message)
            }
            other => other.message().to_string(),
        }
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

/// Reads the next newline-terminated line into `line` (without the newline), keeping at most
/// `cap` bytes in memory however long the line is.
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
                *line = Vec::new();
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
                // The discarded line was most likely a reply; its id cannot be read any more.
                fail_pending(
                    &shared.pending,
                    &format!(
                        "MCP server sent a message larger than {MCP_MAX_MESSAGE_BYTES} bytes; it was discarded"
                    ),
                );
                continue;
            }
            Ok(Line::Eof) | Err(_) => break,
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        route_server_message(&shared, message, timeout);
    }
    shared.stderr.settle(STDERR_SETTLE).await;
    close_pending(
        &shared.pending,
        "MCP server closed its output (the process exited or closed stdout)".to_string(),
    );
}

fn route_server_message(shared: &Arc<StdioShared>, message: Value, timeout: Duration) {
    if message.get("method").is_some() {
        // A request from the server (it carries an id) or a notification; never a reply.
        let Some(reply) = server_request_reply(&message) else {
            return;
        };
        let Ok(mut bytes) = serde_json::to_vec(&reply) else {
            return;
        };
        bytes.push(b'\n');
        let Ok(slot) = shared.reply_slots.clone().try_acquire_owned() else {
            return;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let _ = shared
                .write_line(&bytes, Instant::now() + timeout, timeout)
                .await;
            drop(slot);
        });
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

enum TransportBackend {
    Stdio {
        shared: Arc<StdioShared>,
        /// Boxed: a child process handle is large on Windows, and the variants should stay close
        /// in size.
        process: Box<AsyncMutex<ServerProcess>>,
    },
    Http(HttpTransport),
}

pub struct NativeMcpClient {
    backend: TransportBackend,
    req_id: AtomicU64,
    protocol_version: AsyncMutex<String>,
    timeout: Duration,
    client_name: String,
    client_version: String,
    /// Most catalog pages one list request follows.
    max_catalog_pages: AtomicUsize,
    /// HTTP: held while a session that replaces one the server ended is opened, so requests that
    /// saw the same 404 open one new session between them.
    renewing: AsyncMutex<Renewal>,
    /// Counts the finished attempts to open a replacement session (see [`Renewal`]).
    renewals: AtomicU64,
}

impl NativeMcpClient {
    pub async fn start_stdio(
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeout_secs: f64,
    ) -> Result<Self, String> {
        Self::start_stdio_with_client_info(command, cwd, env, timeout_secs, None, None).await
    }

    pub async fn start_stdio_with_client_info(
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeout_secs: f64,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        if command.is_empty() {
            return Err("MCP stdio command cannot be empty".to_string());
        }

        let mut cmd = super::process::server_command(&command, cwd, env);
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

        let timeout = Duration::from_secs_f64(timeout_secs.max(0.001));
        let shared = Arc::new(StdioShared {
            stdin: AsyncMutex::new(Some(stdin)),
            pending: PendingRequests::default(),
            stderr: StderrTail::drain(stderr),
            closing: tokio::sync::watch::Sender::new(false),
            reply_slots: Arc::new(tokio::sync::Semaphore::new(MAX_SERVER_REQUEST_REPLIES)),
        });
        tokio::spawn(read_server_output(stdout, shared.clone(), timeout));

        let client = Self {
            backend: TransportBackend::Stdio {
                shared: shared.clone(),
                process: Box::new(AsyncMutex::new(process)),
            },
            req_id: AtomicU64::new(1),
            protocol_version: AsyncMutex::new(MCP_MODERN_VERSION.to_string()),
            timeout,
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
        };

        if let Err(error) = client.initialize_raw().await {
            client.close().await;
            return Err(shared.stderr.annotate(error.message()));
        }
        Ok(client)
    }

    pub async fn start_http(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeout_secs: f64,
    ) -> Result<Self, String> {
        Self::start_http_with_client_info(url, headers, timeout_secs, None, None).await
    }

    pub async fn start_http_with_client_info(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeout_secs: f64,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Self, String> {
        let timeout = Duration::from_secs_f64(timeout_secs.max(0.001));
        let mcp_client = Self {
            backend: TransportBackend::Http(HttpTransport::new(url, headers, timeout)?),
            req_id: AtomicU64::new(1),
            protocol_version: AsyncMutex::new(MCP_MODERN_VERSION.to_string()),
            timeout,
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
        let discovery = self.request("server/discover", &json!({})).await.ok();
        let supported_versions = discovery
            .as_ref()
            .and_then(|v| v.get("supportedVersions"))
            .and_then(Value::as_array);

        let has_modern = supported_versions.is_some_and(|versions| {
            versions
                .iter()
                .any(|v| v.as_str() == Some(MCP_MODERN_VERSION))
        });

        if has_modern {
            *self.protocol_version.lock().await = MCP_MODERN_VERSION.to_string();
            return Ok(());
        }

        *self.protocol_version.lock().await = MCP_LEGACY_VERSION.to_string();
        self.open_session().await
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
                let deadline = self.timeout * 2;
                let result = tokio::time::timeout(deadline, renewal)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "{SESSION_EXPIRED}, and no new session was ready within {deadline:?}"
                        )))
                    });
                result.map_err(|error| Self::with_tool_call_note(method, error))
            }
            other => other,
        }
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

    /// A connection failure as it leaves the client; see [`StdioShared::surface`].
    fn surface(&self, error: RequestError) -> String {
        match &self.backend {
            TransportBackend::Stdio { shared, .. } => shared.surface(error),
            TransportBackend::Http(_) => error.message().to_string(),
        }
    }

    async fn request(&self, method: &str, params: &Value) -> Result<Value, RequestError> {
        let req_id = self.req_id.fetch_add(1, Ordering::SeqCst);
        let proto = self.protocol_version.lock().await.clone();

        match &self.backend {
            TransportBackend::Stdio { shared, .. } => {
                let deadline = Instant::now() + self.timeout;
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

                shared
                    .write_line(&raw_bytes, deadline, self.timeout)
                    .await?;

                match tokio::time::timeout_at(deadline, rx).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => Err(RequestError::Transport(
                        shared
                            .closed_reason()
                            .unwrap_or_else(|| "MCP request channel closed".into()),
                    )),
                    Err(_) => Err(RequestError::Timeout(format!(
                        "MCP request timed out after {:?}",
                        self.timeout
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
                let exchange = http.request(
                    req_id,
                    body,
                    Outgoing {
                        method,
                        params,
                        protocol_version: &proto,
                    },
                );
                tokio::time::timeout(self.timeout, exchange)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "MCP request timed out after {:?}",
                            self.timeout
                        )))
                    })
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
                shared
                    .write_line(&raw_bytes, Instant::now() + self.timeout, self.timeout)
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
                    },
                );
                tokio::time::timeout(self.timeout, exchange)
                    .await
                    .unwrap_or_else(|_| {
                        Err(RequestError::Timeout(format!(
                            "MCP notification timed out after {:?}",
                            self.timeout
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
                    continue;
                }
                other => other.map_err(|error| self.surface(error))?,
            };
            let (page_items, next_cursor) = client_catalog_page(&result, kind)?;
            items.extend(page_items);
            pages += 1;

            let should_continue = client_catalog_continue_bounded(
                next_cursor.as_deref(),
                &seen_cursors,
                pages,
                self.max_catalog_pages(),
            )?;
            if !should_continue {
                return Ok(items);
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

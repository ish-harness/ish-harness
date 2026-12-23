//! The ACP (Agent Client Protocol) runner: `serve_acp` speaks newline-delimited JSON-RPC 2.0 over
//! any byte stream (stdio for editors) on top of [`SessionHost`].
//!
//! Message framing, the core-event ↔ ACP mapping and the error table live in
//! `ish_data_plane::acp`; this module wires them to the session runtime:
//!
//! * the read loop never blocks on a turn: a task starts the turn of a `session/prompt` (a
//!   `session/cancel` right behind it waits for that start and cancels it) and another answers the
//!   request when the turn ends;
//! * one pump task per session owns the session's event cursor. It maps each event, sends the
//!   standard ones as `session/update`, turns a permission request into the agent-to-client
//!   request `session/request_permission`, sends the events that happen between turns as
//!   `_ish/session_event`, and hands the turn's end (with the extension events still queued) to the
//!   prompt waiting for it;
//! * the client's `fs` / `terminal` capabilities are used only when `initialize` advertised them.

mod auth;
mod client;
mod link;
mod pump;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

pub use auth::{SignIn, TerminalAuth};
pub use client::{AcpClientBackend, ANSWER_WAIT};
pub use link::{Link, MAX_QUEUED_BYTES};

use crate::session::{Session, SessionHost};
use ish_data_plane::acp::jsonrpc::{self, Incoming, RpcError};
use ish_data_plane::acp::{mapping, method};
use ish_data_plane::events::{
    kind, ContentPart, McpServerSpec, SessionOptions, UiError, UiErrorCode,
};
use parking_lot::Mutex;
use pump::{Replay, SessionCtx};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Looks up an environment variable (credential check of `authenticate`).
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Everything `serve_acp` needs.
#[derive(Clone)]
pub struct AcpServerConfig {
    pub host: SessionHost,
    /// The credential variables the provider reads, plus `ish code --api-key-env`: one `env_var:`
    /// auth method each.
    pub auth_env_names: Vec<String>,
    pub env_lookup: EnvLookup,
    /// The longest message (one line) the server reads; a longer one is skipped and refused.
    pub max_message_bytes: usize,
    /// The bytes a client may leave unread before the server stops producing updates; past four
    /// times as many it also stops reading the client's messages until the client reads.
    pub max_queued_bytes: usize,
    /// While the server does not read for that reason, a client that takes nothing at all for
    /// this long ends the connection (it may be blocked writing to a server that waits for it).
    pub stall_limit: Duration,
    /// How long the client has to answer `terminal/kill` and `terminal/output`.
    pub answer_wait: Duration,
    /// The program's own sign-in, when it has one.
    pub sign_in: Option<Arc<dyn SignIn>>,
}

/// The default of [`AcpServerConfig::max_message_bytes`]: room for the largest file the `edit`
/// tool changes (64 MiB) as a JSON string, and a bound on what a client can make the server hold.
pub const MAX_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

/// The default of [`AcpServerConfig::stall_limit`].
pub const STALL_LIMIT: Duration = Duration::from_secs(5 * 60);

impl AcpServerConfig {
    /// The factory's credential names, `std::env::var` as the lookup.
    pub fn new(host: SessionHost) -> Self {
        let names = host.factory().auth_env_names();
        let mut config = Self {
            host,
            auth_env_names: Vec::new(),
            env_lookup: Arc::new(|name| std::env::var(name).ok()),
            max_message_bytes: MAX_MESSAGE_BYTES,
            answer_wait: ANSWER_WAIT,
            max_queued_bytes: MAX_QUEUED_BYTES,
            stall_limit: STALL_LIMIT,
            sign_in: None,
        };
        config.add_auth_env_names(names);
        config
    }

    /// Add credential variables (de-duplicated, order kept).
    pub fn add_auth_env_names(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            if !name.is_empty() && !self.auth_env_names.contains(&name) {
                self.auth_env_names.push(name);
            }
        }
    }

    pub fn with_env_lookup(mut self, lookup: EnvLookup) -> Self {
        self.env_lookup = lookup;
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("ACP connection i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// Serve ACP on the process's stdin and stdout.
pub async fn serve_acp_stdio(config: AcpServerConfig) -> Result<(), AcpError> {
    serve_acp(tokio::io::stdin(), tokio::io::stdout(), config).await
}

/// Serve ACP until `reader` ends (the client disconnected) or writing to `writer` fails (the client
/// can no longer hear the server, though it may keep the input open). Running turns are
/// cancelled; the sessions and their stored logs stay.
pub async fn serve_acp<R, W>(reader: R, writer: W, config: AcpServerConfig) -> Result<(), AcpError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, queue) = mpsc::unbounded_channel::<Vec<u8>>();
    let stop_writer = CancellationToken::new();
    let writer_failed = CancellationToken::new();
    let link = Link::new(out, config.max_queued_bytes);
    let mut writer_task = {
        let (stop, failed) = (stop_writer.clone(), writer_failed.clone());
        let queued = link.queued.clone();
        tokio::spawn(async move {
            let written = write_loop(writer, queue, queued, stop).await;
            if written.is_err() {
                failed.cancel();
            }
            written
        })
    };
    let (max_message_bytes, stall_limit) = (config.max_message_bytes, config.stall_limit);
    let server = Arc::new(Server::new(config, link.clone()));

    let mut reader = BufReader::new(reader);
    let mut read_error = None;
    let mut stalled = false;
    let mut buffer = Vec::new();
    let mut head = Vec::new();
    loop {
        // a client that only writes is not read either until it reads what it was sent
        tokio::select! {
            room = link.room_unless_stalled(4, stall_limit) => if !room {
                stalled = true;
                break;
            },
            _ = writer_failed.cancelled() => break,
        }
        let read = tokio::select! {
            read = read_message(&mut reader, &mut buffer, &mut head, max_message_bytes) => read,
            _ = writer_failed.cancelled() => break,
        };
        match read {
            Ok(Message::End) => break,
            Ok(Message::TooLong) => {
                let skipped = RpcError::new(
                    jsonrpc::INVALID_REQUEST,
                    format!("a message of more than {max_message_bytes} bytes was skipped"),
                );
                // the request this answered would otherwise wait until its turn is cancelled
                if let Some(id) = answered_id(&head) {
                    link.resolve(&Value::from(id), Err(skipped.clone()));
                }
                link.respond_error(&Value::Null, &skipped);
            }
            Ok(Message::Line) => {
                let line = String::from_utf8_lossy(&buffer);
                let line = line.trim();
                if !line.is_empty() {
                    tokio::select! {
                        _ = server.handle_line(line) => {}
                        _ = writer_failed.cancelled() => break,
                    }
                }
            }
            Err(error) => {
                read_error = Some(error);
                break;
            }
        }
    }

    if stalled {
        // the writer is stuck in a write the client never takes: nothing more can be said
        writer_task.abort();
    }
    server.shutdown().await;
    link.fail_all();
    stop_writer.cancel();
    // the last messages have the same limit: a client may leave its end open and never read
    let drained = if stalled {
        None
    } else {
        link.finish_unless_stalled(&mut writer_task, stall_limit)
            .await
    };
    let written = match drained {
        Some(written) => written.unwrap_or(Ok(())),
        None => {
            writer_task.abort();
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("the client read nothing for {} s", stall_limit.as_secs()),
            ))
        }
    };
    match (read_error, written) {
        (Some(error), _) | (None, Err(error)) => Err(AcpError::Io(error)),
        (None, Ok(())) => Ok(()),
    }
}

/// What [`read_message`] read.
#[derive(Debug, PartialEq)]
enum Message {
    /// One line, in the buffer (without its line end).
    Line,
    /// A line of more than the allowed bytes: read to its end and dropped.
    TooLong,
    /// The input ended.
    End,
}

/// The capacity the read buffer keeps between messages.
const BUFFER_KEPT: usize = 64 * 1024;

/// How much of a line over the limit is kept, to tell which request it answered.
const HEAD_KEPT: usize = 4_096;

/// The id of the request a message answers, as far as its start shows it: a top-level numeric
/// `id` beside `result` or `error`, with no `method`. The message is cut off, so it is not parsed
/// as a whole.
fn answered_id(head: &[u8]) -> Option<i64> {
    /// The end of the string starting at `from` (after its closing quote).
    fn string_end(head: &[u8], from: usize) -> Option<usize> {
        let mut at = from + 1;
        while at < head.len() {
            match head[at] {
                b'\\' => at += 2,
                b'"' => return Some(at + 1),
                _ => at += 1,
            }
        }
        None
    }
    let (mut at, mut depth) = (0, 0usize);
    let (mut id, mut answers) = (None, false);
    while at < head.len() {
        match head[at] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => {
                let Some(end) = string_end(head, at) else {
                    break;
                };
                let after = head[end..].trim_ascii_start();
                if let (1, Some(value)) = (depth, after.strip_prefix(b":")) {
                    match &head[at + 1..end - 1] {
                        b"method" => return None,
                        b"result" | b"error" => answers = true,
                        b"id" => {
                            let value = value.trim_ascii_start();
                            let digits = value
                                .iter()
                                .take_while(|byte| byte.is_ascii_digit() || **byte == b'-')
                                .count();
                            // a number cut off at the end of the head could go on
                            let ended = value[digits..]
                                .first()
                                .is_some_and(|byte| !byte.is_ascii_alphanumeric());
                            if ended {
                                id = std::str::from_utf8(&value[..digits])
                                    .ok()
                                    .and_then(|number| number.parse().ok());
                            }
                        }
                        _ => {}
                    }
                }
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    id.filter(|_| answers)
}

/// Read one line into `buffer`, holding at most `max` bytes of it: a longer line is read to its
/// end without being kept, but for its first [`HEAD_KEPT`] bytes in `head`. The last line of the input needs no line end.
async fn read_message<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    head: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Message> {
    buffer.clear();
    // a large message's memory is not kept for the ones after it
    buffer.shrink_to(BUFFER_KEPT);
    head.clear();
    let (mut any, mut too_long) = (false, false);
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(match (any, too_long) {
                (false, _) => Message::End,
                (true, false) => Message::Line,
                (true, true) => Message::TooLong,
            });
        }
        any = true;
        let end = available.iter().position(|byte| *byte == b'\n');
        let piece = &available[..end.unwrap_or(available.len())];
        if !too_long && buffer.len() + piece.len() <= max {
            buffer.extend_from_slice(piece);
        } else {
            if !too_long {
                head.extend_from_slice(&buffer[..buffer.len().min(HEAD_KEPT)]);
                head.extend_from_slice(&piece[..piece.len().min(HEAD_KEPT - head.len())]);
            }
            too_long = true;
            buffer.clear();
        }
        let used = end.map_or(available.len(), |end| end + 1);
        reader.consume(used);
        if end.is_some() {
            return Ok(if too_long {
                Message::TooLong
            } else {
                Message::Line
            });
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut queue: mpsc::UnboundedReceiver<Vec<u8>>,
    queued: Arc<link::Queued>,
    stop: CancellationToken,
) -> std::io::Result<()> {
    async fn write_one<W: AsyncWrite + Unpin>(
        writer: &mut W,
        line: &[u8],
        queued: &link::Queued,
    ) -> std::io::Result<()> {
        // in pieces, so that a slow client is seen to be reading
        for piece in line.chunks(64 * 1024) {
            writer.write_all(piece).await?;
            writer.flush().await?;
            queued.written(piece.len());
        }
        Ok(())
    }
    loop {
        tokio::select! {
            line = queue.recv() => match line {
                Some(line) => write_one(&mut writer, &line, &queued).await?,
                None => break,
            },
            _ = stop.cancelled() => {
                while let Ok(line) = queue.try_recv() {
                    write_one(&mut writer, &line, &queued).await?;
                }
                break;
            }
        }
    }
    writer.shutdown().await.ok();
    Ok(())
}

/// What `initialize` told ish about the client.
#[derive(Default, Clone, Copy)]
struct ClientCaps {
    fs: bool,
    terminal: bool,
}

/// A `session/prompt` whose turn has not started yet: its images are being checked and the
/// session's events followed, which the read loop does not wait for.
#[derive(Clone, Default)]
struct Starting {
    /// Cancels the turn, also before it starts.
    cancel: CancellationToken,
    /// Cancelled once the turn has started or the prompt was refused.
    started: CancellationToken,
}

/// How many sessions one `session/list` answer holds.
const LIST_PAGE: usize = 100;

type SessionMap = Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>;

pub(crate) struct Server {
    sign_in: Option<Arc<dyn SignIn>>,
    /// The sign-in status the client was last told.
    auth_reported: Mutex<Option<Value>>,
    host: SessionHost,
    auth_env_names: Vec<String>,
    env_lookup: EnvLookup,
    link: Link,
    answer_wait: Duration,
    caps: Mutex<ClientCaps>,
    /// `initialize` was answered: until then every other request is refused.
    initialized: AtomicBool,
    sessions: SessionMap,
    /// By session id.
    starting: Mutex<HashMap<String, Starting>>,
}

/// The parts and the session id of a `session/prompt`. The parameters are checked before the
/// session they name is looked up.
fn prompt_params(params: &Value) -> Result<(Vec<ContentPart>, String), RpcError> {
    require_object(params)?;
    let id = string_param(params, "sessionId")?.to_string();
    let blocks = params
        .get("prompt")
        .filter(|prompt| prompt.as_array().is_some_and(|blocks| !blocks.is_empty()))
        .ok_or_else(|| {
            RpcError::invalid_params("'prompt' must be an array of at least one content block")
        })?;
    let parts = mapping::parts_from_blocks(blocks)
        .map_err(|error| RpcError::invalid_params(error.message))?;
    Ok((parts, id))
}

fn turn_running() -> UiError {
    UiError::invalid_request("a turn is already running in this session")
}

fn rpc(error: UiError) -> RpcError {
    RpcError::from_ui(&error)
}

/// The error of a request that names a session: for an unknown session ACP wants the id the
/// request named in `data.sessionId` (the code is -32002, resource not found).
fn session_rpc(params: &Value, error: UiError) -> RpcError {
    let unknown = error.code == UiErrorCode::SessionNotFound;
    let mut error = rpc(error);
    if let (true, Some(data), Some(id)) = (unknown, error.data.as_mut(), params.get("sessionId")) {
        data["sessionId"] = id.clone();
    }
    error
}

/// The answer of a `session/load`, once its history has been replayed (or could not be read).
fn load_answer(
    link: Link,
    request: Value,
    params: Value,
    session: Arc<Session>,
) -> Box<dyn FnOnce(Result<(), UiError>) + Send> {
    Box::new(move |outcome| match outcome {
        Ok(()) => link.respond(&request, Server::session_state(&session)),
        Err(error) => link.respond_error(&request, &session_rpc(&params, error)),
    })
}

/// The refusal of a request that lost its session to a close: what the same request gets a moment
/// later. A close that the store's failure caused is not that: the request says what failed.
fn lost_to_close(session: &Session, error: UiError) -> UiError {
    match error.code {
        UiErrorCode::InvalidRequest if session.is_closed() && session.log_failure().is_none() => {
            UiError::session_not_found(session.id())
        }
        _ => error,
    }
}

/// `cwd` of `session/new` and `session/load`: ACP requires an absolute path.
fn cwd_param(params: &Value) -> Result<String, RpcError> {
    let cwd = string_param(params, "cwd")?;
    let path = std::path::Path::new(cwd);
    if !path.is_absolute() {
        Err(RpcError::invalid_params(format!(
            "'cwd' must be an absolute path, not '{cwd}'"
        )))
    } else if !path.is_dir() {
        Err(RpcError::invalid_params(format!(
            "'cwd' is not an existing folder: '{cwd}'"
        )))
    } else {
        Ok(cwd.to_string())
    }
}

fn string_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("'{key}' must be a string")))
}

fn require_object(params: &Value) -> Result<(), RpcError> {
    if params.is_object() {
        Ok(())
    } else {
        Err(RpcError::invalid_params("params must be an object"))
    }
}

impl Server {
    fn new(config: AcpServerConfig, link: Link) -> Self {
        Self {
            host: config.host,
            auth_env_names: config.auth_env_names,
            env_lookup: config.env_lookup,
            link,
            sign_in: config.sign_in,
            auth_reported: Mutex::new(None),
            answer_wait: config.answer_wait,
            caps: Mutex::new(ClientCaps::default()),
            initialized: AtomicBool::new(false),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            starting: Default::default(),
        }
    }

    async fn handle_line(self: &Arc<Self>, line: &str) {
        match jsonrpc::parse_line(line) {
            Err(failure) => {
                let (id, error) = *failure;
                self.link.respond_error(&id, &error)
            }
            Ok(Incoming::Response { id, outcome }) => self.link.resolve(&id, outcome),
            Ok(Incoming::Notification { method, params }) => self.notification(&method, &params),
            Ok(Incoming::Request { id, method, params }) => self.request(id, method, params).await,
        }
    }

    fn notification(&self, name: &str, params: &Value) {
        if name == method::SESSION_CANCEL {
            if let Some(session) = params
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|id| self.host.session(id).ok())
            {
                session.cancel();
            }
            // also the prompt whose turn is about to start
            if let Some(starting) = params
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|id| self.starting.lock().get(id).cloned())
            {
                starting.cancel.cancel();
            }
        }
        // every other notification (unknown, or an extension this server does not use) is ignored
    }

    async fn request(self: &Arc<Self>, id: Value, name: String, params: Value) {
        if name != method::INITIALIZE && !self.initialized.load(Ordering::SeqCst) {
            return self.link.respond_error(
                &id,
                &RpcError::new(
                    jsonrpc::INVALID_REQUEST,
                    format!("'{name}' arrived before initialization: send 'initialize' first"),
                ),
            );
        }
        match name.as_str() {
            method::INITIALIZE => self.answer(&id, self.initialize(&params)),
            method::AUTHENTICATE => {
                self.answer(&id, self.authenticate(&params));
                self.report_auth();
            }
            method::AUTH_STATUS if self.sign_in.is_some() => {
                self.answer(&id, self.auth_status(&params))
            }
            method::LOGOUT if self.sign_in.is_some() => {
                self.answer(&id, self.logout(&params));
                self.report_auth();
            }
            method::SESSION_SET_MODE => self.answer(&id, self.set_mode(&params)),
            method::SESSION_SET_CONFIG_OPTION => self.answer(&id, self.set_config_option(&params)),
            method::SESSION_PROMPT => self.prompt(id, params),
            method::SESSION_LIST => self.answer(&id, self.session_list(&params)),
            method::SESSION_NEW => {
                let server = self.clone();
                tokio::spawn(async move {
                    let result = server.session_new(&params).await;
                    server.answer(&id, result);
                    server.report_auth();
                });
            }
            method::SESSION_LOAD => {
                let server = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = server.session_load(&id, &params).await {
                        server.link.respond_error(&id, &error);
                    }
                });
            }
            method::SESSION_CLOSE => {
                let server = self.clone();
                tokio::spawn(async move {
                    let result = server.session_close(&params).await;
                    server.answer(&id, result);
                });
            }
            method::SESSION_DELETE => {
                let server = self.clone();
                tokio::spawn(async move {
                    let result = server.session_delete(&params).await;
                    server.answer(&id, result);
                });
            }
            other => self.link.respond_error(
                &id,
                &RpcError::new(
                    jsonrpc::METHOD_NOT_FOUND,
                    format!("method '{other}' not found"),
                ),
            ),
        }
    }

    fn answer(&self, id: &Value, result: Result<Value, RpcError>) {
        match result {
            Ok(value) => self.link.respond(id, value),
            Err(error) => self.link.respond_error(id, &error),
        }
    }

    // ----- handshake -----

    fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        if params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .is_none()
        {
            return Err(RpcError::invalid_params(
                "'protocolVersion' must be an integer",
            ));
        }
        let capabilities = params
            .get("clientCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        let flag = |pointer: &str| {
            capabilities
                .pointer(pointer)
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        *self.caps.lock() = ClientCaps {
            fs: flag("/fs/readTextFile") && flag("/fs/writeTextFile"),
            terminal: flag("/terminal"),
        };
        self.initialized.store(true, Ordering::SeqCst);
        let (name, version) = self.host.factory().agent_info();
        // whatever version the client asks for, ish speaks protocol version 1
        // only a client that says it can run one is offered a terminal sign-in
        let terminal = self
            .sign_in
            .as_ref()
            .filter(|_| flag("/auth/terminal"))
            .map(|sign_in| sign_in.terminal());
        *self.auth_reported.lock() = self.sign_in.as_ref().map(|sign_in| sign_in.status());
        Ok(mapping::initialize_result(
            &name,
            &version,
            &self.auth_env_names,
            terminal.as_ref(),
            self.sign_in.is_some(),
        ))
    }

    fn authenticate(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let method_id = string_param(params, "methodId")?;
        if let Some(sign_in) = &self.sign_in {
            // a client may name the terminal sign-in once it has run it
            if sign_in.terminal().id == method_id {
                return if sign_in.signed_in() {
                    Ok(json!({}))
                } else {
                    Err(rpc(UiError::new(
                        UiErrorCode::AuthRequired,
                        "authentication required: the sign-in stored no key",
                    )
                    .with_details(json!({"variables": self.auth_env_names}))))
                };
            }
        }
        if self.auth_env_names.is_empty() {
            return Ok(json!({}));
        }
        let Some(name) = self
            .auth_env_names
            .iter()
            .find(|name| format!("env_var:{name}") == method_id)
        else {
            return Err(RpcError::invalid_params(format!(
                "unknown authentication method '{method_id}'"
            )));
        };
        let set = (self.env_lookup)(name).is_some_and(|value| !value.is_empty())
            || self
                .sign_in
                .as_ref()
                .is_some_and(|sign_in| sign_in.signed_in());
        if set {
            Ok(json!({}))
        } else {
            Err(rpc(UiError::new(
                UiErrorCode::AuthRequired,
                format!("authentication required: set the environment variable {name}"),
            )
            .with_details(json!({"variables": self.auth_env_names}))))
        }
    }

    fn auth_status(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        Ok(self.sign_in.as_ref().map_or(Value::Null, |s| s.status()))
    }

    fn logout(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        if let Some(sign_in) = &self.sign_in {
            sign_in
                .logout()
                .map_err(|message| RpcError::new(jsonrpc::INTERNAL_ERROR, message))?;
        }
        Ok(json!({}))
    }

    /// Sends `auth/status_update` when the sign-in's status is no longer what the client was
    /// told (it signed in or out in a terminal meanwhile, say).
    fn report_auth(&self) {
        let Some(sign_in) = &self.sign_in else {
            return;
        };
        if !self.initialized.load(Ordering::SeqCst) {
            return;
        }
        let now = sign_in.status();
        let mut reported = self.auth_reported.lock();
        if reported.as_ref() != Some(&now) {
            self.link.notify(method::AUTH_STATUS_UPDATE, now.clone());
            *reported = Some(now);
        }
    }

    // ----- sessions -----

    fn client_backend(&self) -> Option<Arc<dyn crate::session::ClientBackend>> {
        let caps = *self.caps.lock();
        if caps.fs || caps.terminal {
            Some(Arc::new(
                AcpClientBackend::new(self.link.clone(), caps.fs, caps.terminal)
                    .with_answer_wait(self.answer_wait),
            ))
        } else {
            None
        }
    }

    fn mcp_servers(params: &Value) -> Result<Vec<McpServerSpec>, RpcError> {
        match params.get("mcpServers") {
            Some(list) if list.is_array() => mapping::mcp_servers_from_acp(list).map_err(rpc),
            _ => Err(RpcError::invalid_params("'mcpServers' must be an array")),
        }
    }

    /// The pump of a live session on this connection, created on first use (a session another
    /// entry point started is reachable too). With `replay`, the pump first replays the log to the
    /// client: an existing pump up to the last event it delivered, a new one up to `after`.
    async fn follow(
        &self,
        session: &Arc<Session>,
        after: u64,
        mut replay: Option<Replay>,
    ) -> Arc<SessionCtx> {
        loop {
            let ended = {
                let mut sessions = self.sessions.lock();
                match sessions.get(session.id()).cloned() {
                    Some(existing) if Arc::ptr_eq(&existing.session, session) => {
                        match replay.take().map(|replay| existing.replay(replay)) {
                            None | Some(Ok(())) => return existing,
                            // its pump ended (the session closed under the load)
                            Some(Err(back)) => {
                                replay = Some(back);
                                sessions.remove(session.id());
                                existing
                            }
                        }
                    }
                    // the pump of this id's earlier session object, which closed
                    Some(earlier) => {
                        sessions.remove(session.id());
                        earlier
                    }
                    None => {
                        let ctx = SessionCtx::start(
                            session.clone(),
                            after,
                            self.link.clone(),
                            self.sessions.clone(),
                            replay.take(),
                        );
                        sessions.insert(session.id().to_string(), ctx.clone());
                        return ctx;
                    }
                }
            };
            // it sends the rest of its log before the new pump sends anything
            ended.finish().await;
        }
    }

    fn live(&self, params: &Value) -> Result<(Arc<Session>, String), RpcError> {
        let id = string_param(params, "sessionId")?.to_string();
        let session = self
            .host
            .session(&id)
            .map_err(|error| session_rpc(params, error))?;
        Ok((session, id))
    }

    /// Announce the factory's commands as a core event (so the log and every adapter carry it) when
    /// they differ from the last announcement of this session.
    fn announce_commands(&self, session: &Session) {
        let commands = self.host.factory().available_commands();
        if commands.is_empty() {
            return;
        }
        let commands = Value::Array(commands);
        let last = self
            .host
            .last_stored_event(session.id(), kind::AVAILABLE_COMMANDS)
            .ok()
            .flatten()
            .and_then(|event| event.payload.get("commands").cloned());
        if last.as_ref() != Some(&commands) {
            session.emit(kind::AVAILABLE_COMMANDS, json!({"commands": commands}));
        }
    }

    fn session_state(session: &Session) -> Value {
        json!({
            "modes": mapping::modes_state(session.mode()),
            "configOptions": mapping::config_options_acp(&session.config()),
        })
    }

    async fn session_new(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let cwd = cwd_param(params)?;
        let mcp_servers = Self::mcp_servers(params)?;
        let session = self
            .host
            .start_session(SessionOptions {
                cwd: Some(cwd),
                mcp_servers,
                ..Default::default()
            })
            .await
            .map_err(rpc)?;
        if let Some(backend) = self.client_backend() {
            session.set_client_backend(Some(backend));
        }
        let mut result = Self::session_state(&session);
        result["sessionId"] = json!(session.id());
        // the pump starts from the beginning of the log, so a failed MCP server's error event
        // (written during start-up) reaches the client right after this response
        self.follow(&session, 0, None).await;
        self.announce_commands(&session);
        Ok(result)
    }

    /// `session/load`: the session's pump replays the log, then this request is answered, then the
    /// pump goes on live. `Ok` means the pump answers (or has answered) the request.
    async fn session_load(&self, request: &Value, params: &Value) -> Result<(), RpcError> {
        require_object(params)?;
        let id = string_param(params, "sessionId")?.to_string();
        let cwd = cwd_param(params)?;
        let mcp_servers = Self::mcp_servers(params)?;
        let loaded = self
            .host
            .load_session_in(&id, Some(cwd), Some(mcp_servers))
            .await
            .map_err(|error| session_rpc(params, error))?;
        if let Some(backend) = self.client_backend() {
            loaded.session.set_client_backend(Some(backend));
        }
        let replay = Replay {
            host: self.host.clone(),
            answer: load_answer(
                self.link.clone(),
                request.clone(),
                params.clone(),
                loaded.session.clone(),
            ),
        };
        self.follow(&loaded.session, loaded.last_sequence, Some(replay))
            .await;
        self.announce_commands(&loaded.session);
        Ok(())
    }

    /// `session/close`: the running turn is cancelled (its prompt answers `cancelled`), background
    /// jobs end (unless the factory keeps them, isolated), MCP servers stop. The log stays, so
    /// `session/load` can open it again. Closing is idempotent: a session that is not open here,
    /// or that does not exist, has nothing to free and gets the same answer.
    async fn session_close(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let id = string_param(params, "sessionId")?;
        self.cancel_starting(id).await;
        if let Ok(session) = self.host.session(id) {
            session.close().await;
        }
        Ok(json!({}))
    }

    /// `session/delete`: closes the session as `session/close` does, then removes its log and
    /// what the factory kept for it (its stored tool-output folder). A session that is already
    /// deleted, or never existed, is deleted: ACP has that succeed silently.
    async fn session_delete(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let id = string_param(params, "sessionId")?;
        self.cancel_starting(id).await;
        match self.host.delete_session(id).await {
            Err(error) if error.code != UiErrorCode::SessionNotFound => Err(rpc(error)),
            _ => Ok(json!({})),
        }
    }

    /// `session/list`: the agent's stored sessions, the most recently used first, in pages of
    /// [`LIST_PAGE`]; `cwd` keeps only that folder's.
    fn session_list(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let text = |key: &str| match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.as_str())),
            Some(_) => Err(RpcError::invalid_params(format!(
                "'{key}' must be a string"
            ))),
        };
        let folder = text("cwd")?.map(std::path::Path::new);
        if folder.is_some_and(|folder| !folder.is_absolute()) {
            return Err(RpcError::invalid_params("'cwd' must be an absolute path"));
        }
        // the cursor names the last session of the page before it
        let after = match text("cursor")? {
            None => None,
            Some(cursor) => Some(
                cursor
                    .split_once(':')
                    .and_then(|(ms, id)| Some((ms.parse::<i64>().ok()?, id)))
                    .ok_or_else(|| {
                        RpcError::invalid_params("'cursor' is not one this agent gave")
                    })?,
            ),
        };
        let mut sessions = self.host.listed_sessions().map_err(rpc)?;
        sessions.retain(|session| {
            folder.is_none_or(|folder| std::path::Path::new(&session.cwd) == folder)
                && after.is_none_or(|(ms, id)| {
                    session.updated_ms < ms
                        || (session.updated_ms == ms && session.id.as_str() > id)
                })
        });
        let more = sessions.len() > LIST_PAGE;
        sessions.truncate(LIST_PAGE);
        let next = sessions
            .last()
            .filter(|_| more)
            .map(|last| format!("{}:{}", last.updated_ms, last.id));
        let listed: Vec<Value> = sessions
            .into_iter()
            .map(|session| {
                let mut info = json!({"sessionId": session.id, "cwd": session.cwd});
                if let Some(title) = session.title {
                    info["title"] = json!(title);
                }
                if let Some(updated) = chrono::DateTime::from_timestamp_millis(session.updated_ms) {
                    info["updatedAt"] = json!(updated.to_rfc3339());
                }
                info
            })
            .collect();
        let mut answer = json!({"sessions": listed});
        if let Some(next) = next {
            answer["nextCursor"] = json!(next);
        }
        Ok(answer)
    }

    // ----- controls -----

    /// `session/prompt`: the parameters are checked here, in the order the client's messages
    /// arrive, and the turn is started in a task of its own.
    fn prompt(self: &Arc<Self>, id: Value, params: Value) {
        let (parts, session_id) = match prompt_params(&params) {
            Ok(checked) => checked,
            Err(error) => return self.link.respond_error(&id, &error),
        };
        // A prompt sent right behind one that is still being started is refused as a second
        // turn, also when the first is then refused: the read loop does not wait to learn that.
        let starting = Starting::default();
        {
            let mut all = self.starting.lock();
            if all.contains_key(&session_id) {
                return self.link.respond_error(&id, &rpc(turn_running()));
            }
            all.insert(session_id.clone(), starting.clone());
        }
        let server = self.clone();
        tokio::spawn(async move {
            server.report_auth();
            let started = server
                .start_prompt(&params, parts, starting.cancel.clone())
                .await;
            server.starting.lock().remove(&session_id);
            starting.started.cancel();
            match started {
                Ok(done) => match done.await {
                    Ok(Ok(result)) => server.link.respond(&id, result),
                    Ok(Err(error)) => server.link.respond_error(&id, &rpc(error)),
                    Err(_) => server.link.respond_error(
                        &id,
                        &RpcError::new(
                            jsonrpc::INTERNAL_ERROR,
                            "the session ended before the turn finished",
                        ),
                    ),
                },
                Err(error) => server.link.respond_error(&id, &error),
            }
        });
    }

    /// Cancel the prompt being started in session `id`, if any, and wait until it has its turn
    /// (which then ends cancelled) or was refused.
    async fn cancel_starting(&self, id: &str) {
        let starting = self.starting.lock().get(id).cloned();
        if let Some(starting) = starting {
            starting.cancel.cancel();
            starting.started.cancelled().await;
        }
    }

    async fn start_prompt(
        &self,
        params: &Value,
        parts: Vec<ContentPart>,
        cancel: CancellationToken,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Value, UiError>>, RpcError> {
        let (session, _) = self.live(params)?;
        let ctx = self.follow(&session, session.last_sequence(), None).await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut waiter = ctx.waiter.lock();
            if waiter.is_some() {
                return Err(rpc(turn_running()));
            }
            *waiter = Some(tx);
        }
        match session.prompt_cancellable(parts, cancel).await {
            // the pump follows the turn through the session's log
            Ok(_handle) => Ok(rx),
            Err(error) => {
                ctx.waiter.lock().take();
                Err(session_rpc(params, lost_to_close(&session, error)))
            }
        }
    }

    fn set_mode(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let mode = string_param(params, "modeId")?;
        let (session, _) = self.live(params)?;
        session
            .set_mode(mode)
            .map_err(|error| session_rpc(params, lost_to_close(&session, error)))?;
        Ok(json!({}))
    }

    fn set_config_option(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let key = string_param(params, "configId")?;
        let value = match params.get("value") {
            Some(value @ (Value::String(_) | Value::Bool(_))) => value.clone(),
            _ => {
                return Err(RpcError::invalid_params(
                    "'value' must be a string or a boolean",
                ))
            }
        };
        let (session, _) = self.live(params)?;
        session
            .set_config(key, value)
            .map_err(|error| session_rpc(params, lost_to_close(&session, error)))?;
        Ok(json!({"configOptions": mapping::config_options_acp(&session.config())}))
    }

    /// The client disconnected: cancel running turns, give them a moment to end, stop the pumps.
    /// Sessions, their logs, MCP servers and jobs are left as they are.
    async fn shutdown(&self) {
        let contexts: Vec<Arc<SessionCtx>> = self.sessions.lock().values().cloned().collect();
        for ctx in &contexts {
            ctx.session.cancel();
        }
        for starting in self.starting.lock().values() {
            starting.cancel.cancel();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while (!self.starting.lock().is_empty()
            || contexts
                .iter()
                .any(|ctx| ctx.session.turn_running() || ctx.waiter.lock().is_some()))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for ctx in &contexts {
            ctx.stop();
        }
        self.sessions.lock().clear();
    }
}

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
#[cfg(test)]
mod auth_tests;
mod client;
mod ext;
mod link;
#[cfg(test)]
mod manage_tests;
mod pump;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

pub use client::{AcpClientBackend, ANSWER_WAIT};
pub use link::{Link, MAX_QUEUED_BYTES};

use crate::session::{LoadOptions, Session, SessionFiles, SessionHost};
use ish_data_plane::acp::client::ClientCaps;
use ish_data_plane::acp::jsonrpc::{self, Incoming, RpcError};
use ish_data_plane::acp::{mapping, method};
use ish_data_plane::events::{
    ContentPart, ListRequest, McpServerSpec, SessionDeleted, SessionOptions, SettingsChange,
    UiError, UiErrorCode,
};
use parking_lot::Mutex;
use pump::{LoadAnswer, PromptWaiter, Replay, SessionCtx};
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
    /// The sessions of this connection read the settings files. Off: they go by what the factory says.
    pub settings_files: bool,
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
    /// When the client left, close the sessions this connection started or loaded (not the ones an
    /// SDK handle holds; one another client follows when the last of them leaves) and wait for that at most this long. `None`: they stay open in the host,
    /// for a caller that closes the host itself.
    pub close_sessions: Option<Duration>,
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
            settings_files: false,
            env_lookup: Arc::new(|name| std::env::var(name).ok()),
            max_message_bytes: MAX_MESSAGE_BYTES,
            answer_wait: ANSWER_WAIT,
            max_queued_bytes: MAX_QUEUED_BYTES,
            stall_limit: STALL_LIMIT,
            close_sessions: None,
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

/// Serve ACP until `reader` ends (the client disconnected) or writing to `writer` fails (the client
/// can no longer hear the server, though it may keep the input open). Running turns are
/// cancelled; the stored logs stay, and [`AcpServerConfig::close_sessions`] says what becomes of the sessions.
///
/// A client that left closed both ends: what was still to be said to it (that a turn was cancelled or
/// a session closed) finds nobody to read it, and that is no error. Output that breaks while the input
/// stays open is one.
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
    let mut input_ended = false;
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
            Ok(Message::End) => {
                input_ended = true;
                break;
            }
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
        (Some(error), _) => Err(AcpError::Io(error)),
        // (The output may break before the end of the input was read.)
        (None, Err(error))
            if peer_gone(&error) && (input_ended || input_ends(&mut reader).await) =>
        {
            Ok(())
        }
        (None, Err(error)) => Err(AcpError::Io(error)),
        (None, Ok(())) => Ok(()),
    }
}

/// How long the input of a client that no longer reads may take to end for the client to have left.
const LEAVING: Duration = Duration::from_millis(500);

/// Whether a write failed because the other end is closed.
fn peer_gone(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
    matches!(
        error.kind(),
        BrokenPipe | ConnectionAborted | ConnectionReset
    )
}

/// Whether the input ends within [`LEAVING`]; what is left of it is read and dropped.
async fn input_ends<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> bool {
    let rest = async {
        loop {
            match reader.fill_buf().await.map(<[u8]>::len) {
                Ok(0) | Err(_) => break,
                Ok(read) => reader.consume(read),
            }
        }
    };
    tokio::time::timeout(LEAVING, rest).await.is_ok()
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

/// A `session/prompt` whose turn has not started yet: its images are being checked and the
/// session's events followed, which the read loop does not wait for.
#[derive(Clone, Default)]
struct Starting {
    /// Cancels the turn, also before it starts.
    cancel: CancellationToken,
    /// Cancelled once the turn has started or the prompt was refused.
    started: CancellationToken,
}

type SessionMap = Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>;

pub(crate) struct Server {
    sign_in: Option<Arc<dyn crate::session::SignIn>>,
    /// The sign-in status the client knows of ([`Server::report_auth`]).
    auth_reported: Mutex<Option<Value>>,
    host: SessionHost,
    auth_env_names: Vec<String>,
    settings_files: bool,
    env_lookup: EnvLookup,
    link: Link,
    answer_wait: Duration,
    caps: Mutex<ClientCaps>,
    /// `initialize` was answered: until then every other request is refused.
    initialized: AtomicBool,
    sessions: SessionMap,
    /// By session id.
    starting: Mutex<HashMap<String, Starting>>,
    /// The requests that make, load, close or delete a session and have not ended.
    requests: Mutex<tokio::task::JoinSet<()>>,
    /// The sessions this connection made live.
    opened: Mutex<Vec<Arc<Session>>>,
    close_sessions: Option<Duration>,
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

/// The answer of a `session/load` or `session/resume`, once the client has the history (or it could
/// not be read).
fn load_answer(link: Link, request: Value, params: Value, server: LoadedHere) -> LoadAnswer {
    Box::new(move |outcome| match outcome {
        Ok(sequence) => {
            let LoadedHere {
                session,
                caps,
                resumed,
            } = server;
            let mut state = Server::session_state(&session, caps);
            if resumed {
                state["_meta"] = json!({"ish": {
                    "last_sequence": sequence, "turn_running": session.turn_running(),
                }});
            }
            link.respond(&request, state)
        }
        Err(error) => link.respond_error(&request, &session_rpc(&params, error)),
    })
}

/// A session a load or resume opened on this connection.
struct LoadedHere {
    session: Arc<Session>,
    caps: ClientCaps,
    resumed: bool,
}

/// `additionalDirectories`: the complete list of the folders added to `cwd`. Left out: none.
fn additional_folders(params: &Value, files: &SessionFiles) -> Result<Vec<String>, RpcError> {
    let wrong =
        || RpcError::invalid_params("'additionalDirectories' must be an array of absolute paths");
    let Some(given) = params.get("additionalDirectories").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let given = given.as_array().ok_or_else(wrong)?;
    given
        .iter()
        .map(|path| {
            let path = path.as_str().ok_or_else(wrong)?;
            let path = files
                .client_folder(path)
                .map_err(RpcError::invalid_params)?;
            files.is_absolute(&path).then_some(path).ok_or_else(wrong)
        })
        .collect()
}

/// The start options of a session whose client is on this connection: a person who answers requests
/// and types the prompts. `settings_files`: see [`AcpServerConfig::settings_files`].
fn client_settings(
    params: &Value,
    files: &SessionFiles,
    settings_files: bool,
) -> Result<SettingsChange, RpcError> {
    Ok(SettingsChange {
        interactive: Some(true),
        commands: Some(true),
        additional_folders: Some(additional_folders(params, files)?),
        settings_files: settings_files.then_some(true),
        ..SettingsChange::default()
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

/// `cwd` of `session/new` and `session/load`: ACP requires an absolute path. Whether it is a folder can be seen here
/// only when the session works on this machine; the session's own rule decides about one inside a sandbox.
fn cwd_param(params: &Value, files: &SessionFiles) -> Result<String, RpcError> {
    let cwd = &files
        .client_folder(string_param(params, "cwd")?)
        .map_err(RpcError::invalid_params)?;
    if !files.is_absolute(cwd) {
        Err(RpcError::invalid_params(format!(
            "'cwd' must be an absolute path, not '{cwd}'"
        )))
    } else if matches!(files, SessionFiles::Machine) && !std::path::Path::new(cwd).is_dir() {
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
            sign_in: config.host.factory().sign_in(),
            host: config.host,
            auth_env_names: config.auth_env_names,
            settings_files: config.settings_files,
            env_lookup: config.env_lookup,
            link,
            auth_reported: Mutex::new(None),
            answer_wait: config.answer_wait,
            caps: Mutex::new(ClientCaps::default()),
            initialized: AtomicBool::new(false),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            starting: Default::default(),
            requests: Default::default(),
            opened: Default::default(),
            close_sessions: config.close_sessions,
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
            method::INITIALIZE => {
                self.answer(&id, self.initialize(&params));
                self.report_auth();
            }
            method::AUTHENTICATE | method::AUTH_STATUS | method::LOGOUT
                if self.sign_in.is_some() =>
            {
                self.account_request(id, name, params)
            }
            method::AUTHENTICATE => self.answer(&id, self.authenticate(&params)),
            method::SESSION_SET_MODE => self.answer(&id, self.set_mode(&params)),
            method::SESSION_SET_CONFIG_OPTION => self.answer(&id, self.set_config_option(&params)),
            method::SESSION_PROMPT => self.prompt(id, params),
            method::SESSION_LIST => self.answer(&id, self.session_list(&params)),
            method::SESSION_NEW => {
                let server = self.clone();
                self.spawn(async move {
                    let result = server.session_new(&params).await;
                    server.answer(&id, result);
                    server.report_auth();
                });
            }
            method::SESSION_LOAD | method::SESSION_RESUME => {
                let server = self.clone();
                let resumed = name == method::SESSION_RESUME;
                self.spawn(async move {
                    if let Err(error) = server.session_load(&id, &params, resumed).await {
                        server.link.respond_error(&id, &error);
                    }
                    server.report_auth();
                });
            }
            method::SESSION_CLOSE => {
                let server = self.clone();
                self.spawn(async move {
                    let result = server.session_close(&params).await;
                    server.answer(&id, result);
                });
            }
            method::SESSION_DELETE => {
                let server = self.clone();
                self.spawn(async move {
                    let result = server.session_delete(&params).await;
                    server.answer(&id, result);
                });
            }
            other if ext::operation(other).is_some() => {
                let server = self.clone();
                // (Waited for at the disconnect: it may load a session the connection closes.)
                self.spawn(async move {
                    let result = match server.open_for(&name, &params).await {
                        Ok(()) => ext::call(&server.host, &name, params).await,
                        Err(error) => Err(error),
                    };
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

    fn spawn(&self, request: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut requests = self.requests.lock();
        while requests.try_join_next().is_some() {}
        requests.spawn(request);
    }

    /// A stored session is opened for a request that works with its record.
    async fn open_for(&self, name: &str, params: &Value) -> Result<(), RpcError> {
        let reads = ext::operation(name).is_some_and(crate::session::reads_record);
        let Some(id) = params.get("sessionId").and_then(Value::as_str) else {
            return Ok(());
        };
        if !reads || self.host.session(id).is_ok() {
            return Ok(());
        }
        let failed = |error| session_rpc(params, error);
        self.host.known(id).map_err(failed)?;
        let loaded = self.host.load_session(id, None).await.map_err(failed)?;
        if loaded.newly_live {
            self.opened(&loaded.session);
        }
        Ok(())
    }

    /// The session is this connection's to close.
    fn opened(&self, session: &Arc<Session>) {
        let mut opened = self.opened.lock();
        opened.retain(|session| !session.close_finished());
        opened.push(session.clone());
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
        *self.caps.lock() = ClientCaps::from_acp(&capabilities);
        self.initialized.store(true, Ordering::SeqCst);
        let (name, version) = self.host.factory().agent_info();
        // only a client that says it can run one is offered a terminal sign-in
        let terminal = self
            .sign_in
            .as_ref()
            .filter(|_| flag("/auth/terminal"))
            .map(|sign_in| sign_in.terminal());
        // whatever version the client asks for, ish speaks protocol version 1
        Ok(mapping::initialize_result(
            &name,
            &version,
            &self.auth_env_names,
            terminal.as_ref(),
            self.sign_in.is_some(),
            &ext::served(),
            crate::session::built("session.set_title"),
        ))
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
                            *self.caps.lock(),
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

    fn session_state(session: &Session, caps: ClientCaps) -> Value {
        json!({
            "modes": mapping::modes_state(session.mode()),
            "configOptions": mapping::config_options_acp(&session.config(), caps.boolean_options),
        })
    }

    /// Give a session what this connection's client can do.
    fn attach(&self, session: &Session) {
        if let Some(backend) = self.client_backend() {
            session.set_client_backend(Some(backend));
        }
    }

    async fn session_new(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let files = self.host.factory().files();
        let cwd = cwd_param(params, &files)?;
        let mcp_servers = Self::mcp_servers(params)?;
        let settings = client_settings(params, &files, self.settings_files)?;
        let session = self
            .host
            .start_session(SessionOptions {
                cwd: Some(cwd),
                mcp_servers,
                settings,
                ..Default::default()
            })
            .await
            .map_err(rpc)?;
        self.opened(&session);
        self.attach(&session);
        let mut result = Self::session_state(&session, *self.caps.lock());
        result["sessionId"] = json!(session.id());
        // the pump starts from the beginning of the log, so a failed MCP server's error event
        // (written during start-up) reaches the client right after this response
        self.follow(&session, 0, None).await;
        Ok(result)
    }

    /// `session/load`: the session's pump replays the log, then this request is answered, then the
    /// pump goes on live. `session/resume`: the same without the replay. `Ok` means the pump answers
    /// (or has answered) the request.
    async fn session_load(
        &self,
        request: &Value,
        params: &Value,
        resumed: bool,
    ) -> Result<(), RpcError> {
        require_object(params)?;
        let id = string_param(params, "sessionId")?.to_string();
        let files = self.host.factory().files();
        let cwd = cwd_param(params, &files)?;
        let mcp_servers = match params.get("mcpServers") {
            // left out of a resume, the session keeps those it has
            None | Some(Value::Null) if resumed => None,
            _ => Some(Self::mcp_servers(params)?),
        };
        let options = LoadOptions {
            cwd: Some(cwd),
            mcp_servers,
            settings: client_settings(params, &files, self.settings_files)?,
        };
        let loaded = self
            .host
            .load_session_with(&id, options)
            .await
            .map_err(|error| session_rpc(params, error))?;
        if loaded.newly_live {
            self.opened(&loaded.session);
        }
        self.attach(&loaded.session);
        let replay = Replay {
            host: self.host.clone(),
            shown: !resumed,
            answer: load_answer(
                self.link.clone(),
                request.clone(),
                params.clone(),
                LoadedHere {
                    session: loaded.session.clone(),
                    caps: *self.caps.lock(),
                    resumed,
                },
            ),
        };
        self.follow(&loaded.session, loaded.last_sequence, Some(replay))
            .await;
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
            Ok(deleted) if deleted == SessionDeleted::default() => Ok(json!({})),
            Ok(deleted) => Ok(json!({"_meta": {"ish": deleted}})),
            Err(error) if error.code == UiErrorCode::SessionNotFound => Ok(json!({})),
            Err(error) => Err(rpc(error)),
        }
    }

    /// `session/list`: the agent's stored sessions, the most recently used first, in pages; `cwd`
    /// keeps only that folder's.
    fn session_list(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let text = |key: &str| match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(RpcError::invalid_params(format!(
                "'{key}' must be a string"
            ))),
        };
        let files = self.host.factory().files();
        let request = ListRequest {
            // No session is in a folder the sandbox does not have.
            cwd: text("cwd")?.map(|cwd| files.client_folder(&cwd).unwrap_or(cwd)),
            cursor: text("cursor")?,
            limit: None,
        };
        let page = self.host.list(&request).map_err(rpc)?;
        let listed = page.sessions.into_iter().filter_map(|session| {
            // ACP has no form for a session without a folder
            let mut info = json!({"sessionId": session.session_id, "cwd": files.to_client(&session.cwd?),
                                  "updatedAt": session.updated_at});
            if let Some(title) = session.title {
                info["title"] = json!(title);
            }
            let folders = session.folders.iter().map(|folder| files.to_client(folder));
            let folders: Vec<String> = folders.collect();
            if !folders.is_empty() {
                info["additionalDirectories"] = json!(folders);
            }
            info["_meta"] = json!({"ish": {
                "created_at": session.created_at,
                "last_sequence": session.last_sequence,
                "closed_reason": session.closed_reason,
            }});
            Some(info)
        });
        let mut answer = json!({"sessions": listed.collect::<Vec<_>>()});
        if let Some(next) = page.next_cursor {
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
                return self.link.respond_error(&id, &rpc(UiError::turn_running()));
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
        let turn_id = uuid::Uuid::new_v4().to_string();
        {
            let mut waiter = ctx.waiter.lock();
            if waiter.is_some() {
                return Err(rpc(UiError::turn_running()));
            }
            *waiter = Some(PromptWaiter {
                turn_id: turn_id.clone(),
                done: tx,
            });
        }
        match session.prompt_cancellable(parts, cancel, turn_id).await {
            // the pump follows the turn through the session's log
            Ok(_handle) => Ok(rx),
            Err(error) => {
                let waiter = ctx.waiter.lock().take();
                if crate::session::is_prompt_cancelled(&error) {
                    if let Some(waiter) = waiter {
                        let _ = waiter.done.send(Ok(json!({"stopReason": "cancelled"})));
                    }
                    return Ok(rx);
                }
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
        // `on` and `off` for a client that has no switch
        let value = mapping::option_value(&session.config(), key, value);
        session
            .set_config(key, value)
            .map_err(|error| session_rpc(params, lost_to_close(&session, error)))?;
        Ok(
            json!({"configOptions": mapping::config_options_acp(&session.config(), self.caps.lock().boolean_options)}),
        )
    }

    /// The client disconnected: cancel running turns (not of a session another client follows),
    /// give them a moment to end, stop the pumps.
    /// Sessions, their MCP servers and jobs are left as they are, unless the connection closes the ones it opened.
    async fn shutdown(&self) {
        let mut contexts: Vec<Arc<SessionCtx>> = self.sessions.lock().values().cloned().collect();
        contexts.retain(|ctx| !ctx.detach());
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
        if let Some(limit) = self.close_sessions {
            // A request that is still making a session ends first: then its session is known.
            let ended = async {
                let mut requests = std::mem::take(&mut *self.requests.lock());
                while requests.join_next().await.is_some() {}
            };
            let since = tokio::time::Instant::now();
            let _ = tokio::time::timeout(limit, ended).await;
            for ctx in self.sessions.lock().values() {
                ctx.detach();
            }
            // One another client follows is closed by the last that leaves it.
            let mut opened = std::mem::take(&mut *self.opened.lock());
            opened.retain(|session| session.close_after_clients(limit));
            let closes = opened.iter().map(|session| session.close_unless_held());
            let closes = futures::future::join_all(closes);
            let _ = tokio::time::timeout_at(since + limit, closes).await;
        }
        let contexts = std::mem::take(&mut *self.sessions.lock());
        for ctx in contexts.values() {
            // (Also one that was still being made when the client left.)
            ctx.detach();
        }
        // Those whose opener left before this client did.
        let left = contexts.values().filter_map(|ctx| {
            let limit = ctx.session.left_to_close()?;
            Some(async move {
                let _ = tokio::time::timeout(limit, ctx.session.close_unless_held()).await;
            })
        });
        futures::future::join_all(left).await;
        for ctx in contexts.values() {
            ctx.stop();
        }
    }
}

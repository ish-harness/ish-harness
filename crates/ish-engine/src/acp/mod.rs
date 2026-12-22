//! The ACP (Agent Client Protocol) runner: `serve_acp` speaks newline-delimited JSON-RPC 2.0 over
//! any byte stream (stdio for editors) on top of [`SessionHost`].
//!
//! Message framing, the core-event ↔ ACP mapping and the error table live in
//! `ish_data_plane::acp`; this module wires them to the session runtime:
//!
//! * the read loop never blocks on a turn: `session/prompt` starts the turn inline (so a
//!   `session/cancel` right behind it finds it) and a task answers the request when the turn ends;
//! * one pump task per session owns the session's event cursor. It maps each event, sends the
//!   standard ones as `session/update`, turns a permission request into the agent-to-client
//!   request `session/request_permission`, sends the events that happen between turns as
//!   `_ish/session_event`, and hands the turn's end (with the extension events still queued) to the
//!   prompt waiting for it;
//! * the client's `fs` / `terminal` capabilities are used only when `initialize` advertised them.

mod client;
mod link;
mod pump;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

pub use client::AcpClientBackend;
pub use link::Link;

use crate::session::{Session, SessionHost};
use ish_data_plane::acp::jsonrpc::{self, Incoming, RpcError};
use ish_data_plane::acp::{mapping, method};
use ish_data_plane::events::{kind, McpServerSpec, SessionOptions, UiError, UiErrorCode};
use parking_lot::Mutex;
use pump::SessionCtx;
use serde_json::{json, Value};
use std::collections::HashMap;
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
    /// The credential variables the provider reads, plus `ish code --api-key-env`: one `env_var`
    /// auth method each.
    pub auth_env_names: Vec<String>,
    pub env_lookup: EnvLookup,
}

impl AcpServerConfig {
    /// The factory's credential names, `std::env::var` as the lookup.
    pub fn new(host: SessionHost) -> Self {
        let names = host.factory().auth_env_names();
        let mut config = Self {
            host,
            auth_env_names: Vec::new(),
            env_lookup: Arc::new(|name| std::env::var(name).ok()),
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
    let (out, queue) = mpsc::unbounded_channel::<Value>();
    let stop_writer = CancellationToken::new();
    let writer_failed = CancellationToken::new();
    let writer_task = {
        let (stop, failed) = (stop_writer.clone(), writer_failed.clone());
        tokio::spawn(async move {
            let written = write_loop(writer, queue, stop).await;
            if written.is_err() {
                failed.cancel();
            }
            written
        })
    };
    let link = Link::new(out);
    let server = Arc::new(Server::new(config, link.clone()));

    let mut reader = BufReader::new(reader);
    let mut read_error = None;
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = tokio::select! {
            read = reader.read_until(b'\n', &mut buffer) => read,
            _ = writer_failed.cancelled() => break,
        };
        match read {
            Ok(0) => break,
            Ok(_) => {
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

    server.shutdown().await;
    link.fail_all();
    stop_writer.cancel();
    let written = writer_task.await.unwrap_or(Ok(()));
    match (read_error, written) {
        (Some(error), _) | (None, Err(error)) => Err(AcpError::Io(error)),
        (None, Ok(())) => Ok(()),
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut queue: mpsc::UnboundedReceiver<Value>,
    stop: CancellationToken,
) -> std::io::Result<()> {
    async fn write_one<W: AsyncWrite + Unpin>(
        writer: &mut W,
        message: &Value,
    ) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(message).unwrap_or_default();
        line.push(b'\n');
        writer.write_all(&line).await?;
        writer.flush().await
    }
    loop {
        tokio::select! {
            message = queue.recv() => match message {
                Some(message) => write_one(&mut writer, &message).await?,
                None => break,
            },
            _ = stop.cancelled() => {
                while let Ok(message) = queue.try_recv() {
                    write_one(&mut writer, &message).await?;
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

type SessionMap = Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>;

pub(crate) struct Server {
    host: SessionHost,
    auth_env_names: Vec<String>,
    env_lookup: EnvLookup,
    link: Link,
    caps: Mutex<ClientCaps>,
    sessions: SessionMap,
}

fn rpc(error: UiError) -> RpcError {
    RpcError::from_ui(&error)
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
            caps: Mutex::new(ClientCaps::default()),
            sessions: Arc::new(Mutex::new(HashMap::new())),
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
        }
        // every other notification (unknown, or an extension this server does not use) is ignored
    }

    async fn request(self: &Arc<Self>, id: Value, name: String, params: Value) {
        match name.as_str() {
            method::INITIALIZE => self.answer(&id, self.initialize(&params)),
            method::AUTHENTICATE => self.answer(&id, self.authenticate(&params)),
            method::SESSION_SET_MODE => self.answer(&id, self.set_mode(&params)),
            method::SESSION_SET_CONFIG_OPTION => self.answer(&id, self.set_config_option(&params)),
            method::SESSION_PROMPT => self.prompt(id, params).await,
            method::SESSION_NEW => {
                let server = self.clone();
                tokio::spawn(async move {
                    let result = server.session_new(&params).await;
                    server.answer(&id, result);
                });
            }
            method::SESSION_LOAD => {
                let server = self.clone();
                tokio::spawn(async move {
                    let result = server.session_load(&params).await;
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
        let (name, version) = self.host.factory().agent_info();
        // whatever version the client asks for, ish speaks protocol version 1
        Ok(mapping::initialize_result(
            &name,
            &version,
            &self.auth_env_names,
        ))
    }

    fn authenticate(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let method_id = string_param(params, "methodId")?;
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
        let set = (self.env_lookup)(name).is_some_and(|value| !value.is_empty());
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

    // ----- sessions -----

    fn client_backend(&self) -> Option<Arc<dyn crate::session::ClientBackend>> {
        let caps = *self.caps.lock();
        if caps.fs || caps.terminal {
            Some(Arc::new(AcpClientBackend::new(
                self.link.clone(),
                caps.fs,
                caps.terminal,
            )))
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

    /// The pump of a live session, created on first use (a session another entry point started
    /// is reachable too).
    fn context(&self, session: &Arc<Session>, after: u64) -> Arc<SessionCtx> {
        let mut sessions = self.sessions.lock();
        if let Some(existing) = sessions.get(session.id()) {
            return existing.clone();
        }
        let ctx = SessionCtx::start(
            session.clone(),
            after,
            self.link.clone(),
            self.sessions.clone(),
        );
        sessions.insert(session.id().to_string(), ctx.clone());
        ctx
    }

    fn live(&self, params: &Value) -> Result<(Arc<Session>, String), RpcError> {
        let id = string_param(params, "sessionId")?.to_string();
        let session = self.host.session(&id).map_err(rpc)?;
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
            .stored_events(session.id(), 0)
            .ok()
            .and_then(|events| {
                events
                    .into_iter()
                    .rev()
                    .find(|e| e.kind == kind::AVAILABLE_COMMANDS)
            })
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
        let cwd = string_param(params, "cwd")?.to_string();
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
        self.context(&session, 0);
        self.announce_commands(&session);
        Ok(result)
    }

    async fn session_load(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let id = string_param(params, "sessionId")?.to_string();
        string_param(params, "cwd")?;
        let mcp_servers = Self::mcp_servers(params)?;
        let loaded = self
            .host
            .load_session(&id, Some(mcp_servers))
            .await
            .map_err(rpc)?;
        if let Some(backend) = self.client_backend() {
            loaded.session.set_client_backend(Some(backend));
        }
        // replay the history view, then answer
        let events = self
            .host
            .stored_history(&id)
            .map_err(rpc)?
            .into_iter()
            .filter(|event| event.sequence <= loaded.last_sequence)
            .collect::<Vec<_>>();
        let mut mapper = mapping::Mapper::replay(&events);
        for event in &events {
            for outbound in mapper.map(event) {
                match outbound {
                    mapping::Outbound::Update(params) => {
                        self.link.notify(method::SESSION_UPDATE, params)
                    }
                    mapping::Outbound::Extension(params) => {
                        self.link.notify(method::ISH_SESSION_EVENT, params)
                    }
                    // a historical request is never asked again
                    mapping::Outbound::Permission { .. } => {}
                }
            }
        }
        self.context(&loaded.session, loaded.last_sequence);
        self.announce_commands(&loaded.session);
        Ok(Self::session_state(&loaded.session))
    }

    // ----- controls -----

    async fn prompt(self: &Arc<Self>, id: Value, params: Value) {
        match self.start_prompt(&params).await {
            Ok(done) => {
                let link = self.link.clone();
                tokio::spawn(async move {
                    match done.await {
                        Ok(Ok(result)) => link.respond(&id, result),
                        Ok(Err(error)) => link.respond_error(&id, &rpc(error)),
                        Err(_) => link.respond_error(
                            &id,
                            &RpcError::new(
                                jsonrpc::INTERNAL_ERROR,
                                "the session ended before the turn finished",
                            ),
                        ),
                    }
                });
            }
            Err(error) => self.link.respond_error(&id, &error),
        }
    }

    /// Validate and start the turn; the receiver yields the `session/prompt` response (or the ish
    /// error it becomes) when the turn ends.
    async fn start_prompt(
        &self,
        params: &Value,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Value, UiError>>, RpcError> {
        require_object(params)?;
        let (session, _) = self.live(params)?;
        let blocks = params
            .get("prompt")
            .filter(|prompt| prompt.is_array())
            .ok_or_else(|| {
                RpcError::invalid_params("'prompt' must be an array of content blocks")
            })?;
        let parts = mapping::parts_from_blocks(blocks).map_err(rpc)?;
        let ctx = self.context(&session, session.last_sequence());
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut waiter = ctx.waiter.lock();
            if waiter.is_some() {
                return Err(rpc(UiError::invalid_request(
                    "a turn is already running in this session",
                )));
            }
            *waiter = Some(tx);
        }
        match session.prompt(parts).await {
            // the pump follows the turn through the session's log
            Ok(_handle) => Ok(rx),
            Err(error) => {
                ctx.waiter.lock().take();
                Err(rpc(error))
            }
        }
    }

    fn set_mode(&self, params: &Value) -> Result<Value, RpcError> {
        require_object(params)?;
        let mode = string_param(params, "modeId")?;
        let (session, _) = self.live(params)?;
        session.set_mode(mode).map_err(rpc)?;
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
        session.set_config(key, value).map_err(rpc)?;
        Ok(json!({"configOptions": mapping::config_options_acp(&session.config())}))
    }

    /// The client disconnected: cancel running turns, give them a moment to end, stop the pumps.
    /// Sessions, their logs, MCP servers and jobs are left as they are.
    async fn shutdown(&self) {
        let contexts: Vec<Arc<SessionCtx>> = self.sessions.lock().values().cloned().collect();
        for ctx in &contexts {
            ctx.session.cancel();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while contexts
            .iter()
            .any(|ctx| ctx.session.turn_running() || ctx.waiter.lock().is_some())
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

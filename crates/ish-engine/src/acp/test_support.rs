//! Test support for ACP suites (this one, and the HTTP and SDK suites that reuse it): a mock ACP
//! client speaking JSON-RPC lines over an in-memory stream, and the wiring that validates **every**
//! message in **both** directions against the vendored official schema.
//!
//! Methods starting with `_` (ish's extensions) are skipped by the validator. A schema failure is
//! recorded; [`MockClient::finish`] fails the test with every recorded failure.

use super::{serve_acp, AcpError, AcpServerConfig, EnvLookup};
use crate::models::ModelBackend;
use crate::session::commands::{NoWorkspace, WorkspaceCommands};
use crate::session::tests::{host_with, ScriptModel, TestFactory};
use crate::session::{
    CommandPlaces, ProcessJobs, SessionContext, SessionFactory, SessionHost, TurnAgent, TurnBuild,
};
use ish_data_plane::acp::schema::{Direction, Validator};
use ish_data_plane::events::{ConfigOption, SandboxMode, UiError};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;

/// Longest any wait in the suites takes before the test fails instead of hanging.
pub(crate) const WAIT: Duration = Duration::from_secs(20);

/// The folder the sessions of these suites work in: it exists on every platform (a stdio MCP server
/// is started in it) and holds nothing. Not the system's temporary folder itself: a session looks
/// through its folder before and after a command, and that folder holds whatever the machine left
/// there, so a turn would take as long as that is large.
pub(crate) fn workspace() -> String {
    let folder = std::env::temp_dir().join("ish-engine-test-workspace");
    std::fs::create_dir_all(&folder).expect("the workspace of the tests");
    folder.to_string_lossy().into_owned()
}

/// One message on the wire.
#[derive(Debug, Clone)]
pub(crate) struct Logged {
    pub from_client: bool,
    pub message: Value,
}

/// What the mock client answers to a request ish sends it.
pub(crate) enum Reply {
    Result(Value),
    Error(i64, String),
    /// Leave the request unanswered.
    Never,
}

type Handler = Box<dyn FnMut(&str, &Value) -> Reply + Send>;

enum Outgoing {
    Line(String),
    Close,
}

struct Shared {
    validator: Mutex<Validator>,
    failures: Mutex<Vec<String>>,
    log: Mutex<Vec<Logged>>,
    waiting: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    changed: Notify,
    handler: Mutex<Handler>,
    out: mpsc::UnboundedSender<Outgoing>,
}

impl Shared {
    fn validate(&self, direction: Direction, message: &Value) {
        // an answer to a line that was not JSON has no request to pair with
        if message.get("id") == Some(&Value::Null) {
            if let Some(error) = message.get("error") {
                if let Err(failure) = self.validator.lock().validate_def("Error", error) {
                    self.failures.lock().push(format!("{message}: {failure}"));
                }
            }
            return;
        }
        if let Err(failure) = self.validator.lock().validate(direction, message) {
            self.failures
                .lock()
                .push(format!("{direction:?}: {message}: {failure}"));
        }
    }

    fn record(&self, from_client: bool, message: &Value) {
        self.log.lock().push(Logged {
            from_client,
            message: message.clone(),
        });
        self.changed.notify_waiters();
    }

    fn send(&self, message: Value, check: bool) {
        if check {
            self.validate(Direction::ClientToAgent, &message);
        } else {
            // register the request for response pairing, ignore its own schema failure
            let _ = self
                .validator
                .lock()
                .validate(Direction::ClientToAgent, &message);
        }
        self.record(true, &message);
        let _ = self.out.send(Outgoing::Line(message.to_string()));
    }
}

/// A reply the mock client is waiting for.
pub(crate) struct PendingReply {
    method: String,
    rx: oneshot::Receiver<Value>,
}

impl PendingReply {
    /// `Ok(result)` or `Err(error object)`.
    pub async fn wait(self) -> Result<Value, Value> {
        let message = tokio::time::timeout(WAIT, self.rx)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for the response to {}", self.method))
            .expect("connection closed before the response");
        match message.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        }
    }
}

pub(crate) struct MockClient {
    shared: Arc<Shared>,
    next_id: AtomicI64,
    server: Mutex<Option<JoinHandle<Result<(), AcpError>>>>,
}

impl MockClient {
    /// Connect a mock client to `serve_acp(config)` over an in-memory stream.
    pub fn start(config: AcpServerConfig) -> Arc<Self> {
        let (client_side, agent_side) = tokio::io::duplex(1 << 20);
        let (agent_read, agent_write) = tokio::io::split(agent_side);
        let server = tokio::spawn(serve_acp(agent_read, agent_write, config));
        let (client_read, mut client_write) = tokio::io::split(client_side);
        let (out, mut queue) = mpsc::unbounded_channel::<Outgoing>();
        let shared = Arc::new(Shared {
            validator: Mutex::new(Validator::new()),
            failures: Mutex::new(Vec::new()),
            log: Mutex::new(Vec::new()),
            waiting: Mutex::new(HashMap::new()),
            changed: Notify::new(),
            handler: Mutex::new(Box::new(default_handler)),
            out,
        });
        tokio::spawn(async move {
            while let Some(item) = queue.recv().await {
                match item {
                    Outgoing::Line(line) => {
                        if client_write
                            .write_all(format!("{line}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let _ = client_write.flush().await;
                    }
                    Outgoing::Close => {
                        let _ = client_write.shutdown().await;
                        break;
                    }
                }
            }
        });
        let reader_shared = shared.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(client_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    reader_shared
                        .failures
                        .lock()
                        .push(format!("agent sent a line that is not JSON: {line}"));
                    continue;
                };
                reader_shared.validate(Direction::AgentToClient, &message);
                reader_shared.record(false, &message);
                let is_request = message.get("method").is_some() && message.get("id").is_some();
                let is_response = message.get("method").is_none();
                if is_response {
                    if let Some(id) = message.get("id").and_then(Value::as_i64) {
                        if let Some(tx) = reader_shared.waiting.lock().remove(&id) {
                            let _ = tx.send(message.clone());
                        }
                    }
                } else if is_request {
                    let method = message["method"].as_str().unwrap_or("").to_string();
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    let reply = {
                        let mut handler = reader_shared.handler.lock();
                        (*handler)(&method, &params)
                    };
                    let id = message["id"].clone();
                    match reply {
                        Reply::Result(result) => reader_shared
                            .send(json!({"jsonrpc": "2.0", "id": id, "result": result}), true),
                        Reply::Error(code, text) => reader_shared.send(
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}}),
                            true,
                        ),
                        Reply::Never => {}
                    }
                }
            }
        });
        Arc::new(Self {
            shared,
            next_id: AtomicI64::new(1),
            server: Mutex::new(Some(server)),
        })
    }

    /// Replace how the client answers requests from ish (default: select the first permission
    /// option, refuse everything else).
    pub fn set_handler(&self, handler: impl FnMut(&str, &Value) -> Reply + Send + 'static) {
        *self.shared.handler.lock() = Box::new(handler);
    }

    // ----- sending -----

    pub fn start_request(&self, method: &str, params: Value) -> PendingReply {
        self.start_request_inner(method, params, true)
    }

    /// A request whose parameters are deliberately not schema-valid (its answer is still checked).
    pub fn start_request_unchecked(&self, method: &str, params: Value) -> PendingReply {
        self.start_request_inner(method, params, false)
    }

    fn start_request_inner(&self, method: &str, params: Value, check: bool) -> PendingReply {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared.waiting.lock().insert(id, tx);
        self.shared.send(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            check,
        );
        PendingReply {
            method: method.to_string(),
            rx,
        }
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Value> {
        self.start_request(method, params).wait().await
    }

    pub async fn request_unchecked(&self, method: &str, params: Value) -> Result<Value, Value> {
        self.start_request_unchecked(method, params).wait().await
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.shared.send(
            json!({"jsonrpc": "2.0", "method": method, "params": params}),
            true,
        );
    }

    /// A notification whose method or parameters are not in the schema (its sending is not checked).
    pub fn notify_unchecked(&self, method: &str, params: Value) {
        self.shared.send(
            json!({"jsonrpc": "2.0", "method": method, "params": params}),
            false,
        );
    }

    /// One raw line, not validated (malformed JSON, not a JSON-RPC object, ...).
    pub fn send_raw(&self, line: &str) {
        let _ = self.shared.out.send(Outgoing::Line(line.to_string()));
    }

    // ----- conveniences -----

    pub async fn initialize(&self, capabilities: Value) -> Value {
        self.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": capabilities,
                   "clientInfo": {"name": "mock-client", "version": "1"}}),
        )
        .await
        .expect("initialize")
    }

    pub async fn new_session(&self, mcp_servers: Value) -> String {
        let cwd = workspace();
        let result = self
            .request(
                "session/new",
                json!({"cwd": cwd, "mcpServers": mcp_servers}),
            )
            .await
            .expect("session/new");
        result["sessionId"].as_str().expect("sessionId").to_string()
    }

    pub fn start_prompt(&self, session_id: &str, text: &str) -> PendingReply {
        self.start_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
        )
    }

    pub async fn prompt(&self, session_id: &str, text: &str) -> Result<Value, Value> {
        self.start_prompt(session_id, text).wait().await
    }

    // ----- reading -----

    /// Everything the agent sent, in order.
    pub fn sent_by_agent(&self) -> Vec<Value> {
        self.shared
            .log
            .lock()
            .iter()
            .filter(|entry| !entry.from_client)
            .map(|entry| entry.message.clone())
            .collect()
    }

    /// Everything on the wire in both directions, in order.
    pub fn log(&self) -> Vec<Logged> {
        self.shared.log.lock().clone()
    }

    /// Params of the agent's notifications and requests named `method`.
    pub fn params_of(&self, method: &str) -> Vec<Value> {
        self.sent_by_agent()
            .into_iter()
            .filter(|message| message["method"] == method)
            .map(|message| message["params"].clone())
            .collect()
    }

    /// The `update` members of the `session/update` notifications for a session.
    pub fn updates(&self, session_id: &str) -> Vec<Value> {
        self.params_of("session/update")
            .into_iter()
            .filter(|params| params["sessionId"] == session_id)
            .map(|params| params["update"].clone())
            .collect()
    }

    /// The `event` members of the `_ish/session_event` notifications for a session.
    pub fn session_events(&self, session_id: &str) -> Vec<Value> {
        self.params_of("_ish/session_event")
            .into_iter()
            .filter(|params| params["sessionId"] == session_id)
            .map(|params| params["event"].clone())
            .collect()
    }

    /// Wait until `check` is true for what the agent has sent so far.
    pub async fn wait_until(&self, what: &str, check: impl Fn(&[Value]) -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let notified = self.shared.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let seen = self.sent_by_agent();
            if check(&seen) {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                panic!("timed out waiting for {what}; the agent sent: {seen:#?}");
            }
        }
    }

    /// Schema failures recorded so far.
    pub fn failures(&self) -> Vec<String> {
        self.shared.failures.lock().clone()
    }

    /// Disconnect, wait for `serve_acp` to return `Ok`, and fail on any schema failure.
    pub async fn finish(&self) {
        let _ = self.shared.out.send(Outgoing::Close);
        let server = self.server.lock().take().expect("finish called once");
        let result = tokio::time::timeout(WAIT, server)
            .await
            .expect("serve_acp did not return after the client disconnected")
            .expect("serve_acp task");
        result.expect("serve_acp returned an error");
        let failures = self.failures();
        assert!(
            failures.is_empty(),
            "ACP schema failures:\n{}",
            failures.join("\n")
        );
    }
}

fn default_handler(method: &str, params: &Value) -> Reply {
    match method {
        "session/request_permission" => {
            let option = params["options"][0]["optionId"]
                .as_str()
                .unwrap_or("allow_once");
            Reply::Result(json!({"outcome": {"outcome": "selected", "optionId": option}}))
        }
        other => Reply::Error(
            -32601,
            format!("the mock client does not implement {other}"),
        ),
    }
}

/// A permission answer handler: select `option` for every permission request.
pub(crate) fn select_option(option: &'static str) -> impl FnMut(&str, &Value) -> Reply + Send {
    move |method, _params| match method {
        "session/request_permission" => {
            Reply::Result(json!({"outcome": {"outcome": "selected", "optionId": option}}))
        }
        other => Reply::Error(
            -32601,
            format!("the mock client does not implement {other}"),
        ),
    }
}

// ----- agent side -----

/// A session factory for ACP tests: the plain test factory plus credential names, commands and a
/// boolean option.
pub(crate) struct AcpFactory {
    inner: Arc<TestFactory>,
    pub auth: Vec<String>,
    pub workspace: Arc<dyn WorkspaceCommands>,
    /// What holds for a session that names none.
    pub sandbox: SandboxMode,
}

impl SessionFactory for AcpFactory {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        let mut options = self.inner.config_options(context);
        options.push(ConfigOption {
            key: "verbose".into(),
            name: "Verbose".into(),
            description: "Verbose output".into(),
            value_type: "bool".into(),
            value: json!(false),
            allowed_values: vec![json!(true), json!(false)],
            category: None,
        });
        options
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.inner.build_turn(build)
    }
    fn command_places(&self, _context: &SessionContext) -> CommandPlaces {
        CommandPlaces {
            sandbox: self.sandbox,
            ..CommandPlaces::default()
        }
    }
    fn workspace(&self, _context: &SessionContext) -> Arc<dyn WorkspaceCommands> {
        self.workspace.clone()
    }
    fn auth_env_names(&self) -> Vec<String> {
        self.auth.clone()
    }
}

pub(crate) struct Setup {
    pub client: Arc<MockClient>,
    pub host: SessionHost,
    pub model: Arc<ScriptModel>,
    pub jobs: Arc<ProcessJobs>,
}

pub(crate) struct Options {
    pub auth: Vec<String>,
    pub workspace: Arc<dyn WorkspaceCommands>,
    pub env: HashMap<String, String>,
    pub max_turns: usize,
    pub sandbox: SandboxMode,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            auth: vec!["ISH_TEST_KEY".into()],
            workspace: Arc::new(NoWorkspace),
            env: HashMap::new(),
            max_turns: 8,
            sandbox: SandboxMode::Workspace,
        }
    }
}

pub(crate) fn lookup(env: HashMap<String, String>) -> EnvLookup {
    Arc::new(move |name| env.get(name).cloned())
}

/// An in-memory host with a scripted model, served to a mock client.
pub(crate) fn setup(
    script: Vec<crate::types::ModelResponse>,
    tools: Vec<Arc<dyn ToolBackend>>,
    options: Options,
) -> Setup {
    let model = ScriptModel::new(script);
    let mut inner = TestFactory::new(model.clone(), tools);
    Arc::get_mut(&mut inner).expect("fresh factory").max_turns = options.max_turns;
    let factory: Arc<dyn SessionFactory> = Arc::new(AcpFactory {
        inner,
        auth: options.auth,
        workspace: options.workspace,
        sandbox: options.sandbox,
    });
    let (host, jobs) = host_with(factory);
    let client = serve(&host, options.env);
    Setup {
        client,
        host,
        model,
        jobs,
    }
}

/// Serve an existing host (e.g. one over a file store) to a new mock client.
pub(crate) fn serve(host: &SessionHost, env: HashMap<String, String>) -> Arc<MockClient> {
    let config = AcpServerConfig::new(host.clone()).with_env_lookup(lookup(env));
    MockClient::start(config)
}

/// A factory whose every turn uses `model` (and no tools): for failure and overflow turns.
pub(crate) struct ModelFactory(pub Arc<dyn ModelBackend>);

impl SessionFactory for ModelFactory {
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        Ok(TurnAgent {
            model: self.0.clone(),
            tools: vec![],
            config: crate::RunnerConfig::default(),
            system_prompt: None,
            host: None,
        })
    }
}

/// A model that always fails with `message`.
pub(crate) struct FailingModel(pub &'static str);

#[async_trait::async_trait]
impl ModelBackend for FailingModel {
    async fn generate(
        &self,
        _history: &[crate::types::ChatMessage],
    ) -> Result<crate::types::ModelResponse, String> {
        Err(self.0.to_string())
    }
}

/// A model whose every call fails with this typed error.
pub(crate) struct FailsWith(pub crate::models::ModelError);

#[async_trait::async_trait]
impl ModelBackend for FailsWith {
    async fn generate(
        &self,
        _history: &[crate::types::ChatMessage],
    ) -> Result<crate::types::ModelResponse, String> {
        Err(self.0.to_string())
    }
    async fn call(
        &self,
        _history: &[crate::types::ChatMessage],
        _tools: &[serde_json::Value],
        _schema: Option<&serde_json::Value>,
        _options: &crate::models::ModelCallOptions,
        _on_event: &mut (dyn FnMut(crate::models::ModelEvent) + Send),
    ) -> Result<crate::models::ModelReply, crate::models::ModelError> {
        Err(self.0.clone())
    }
}

pub(crate) fn serve_model(model: Arc<dyn ModelBackend>) -> (Arc<MockClient>, SessionHost) {
    let (host, _) = host_with(Arc::new(ModelFactory(model)));
    (serve(&host, HashMap::new()), host)
}

//! The session routes of the control plane: `SessionApi` mounted under `/api/sessions`, the
//! factory that builds each turn from the session's `agent` options, and the SSE response body.
//!
//! Credentials come from the server's settings (`ControlPlaneSettings.provider_api_keys` and the
//! provider environment variables), never from a request body: an `agent` member that names a key
//! is rejected with `invalid_request`, at session creation and again when a turn is built.
//!
//! Two operator policies ([`ResolvedSettings`]) bound what the admin API may ask for: MCP servers
//! with the `stdio` transport (a command run on this host) are refused unless
//! `ISH_ALLOW_STDIO_MCP` enables them, and an `agent.base_url` is accepted only when it is on
//! `ISH_ALLOWED_BASE_URLS`, since the server's own provider key is sent there.

use crate::{
    append_persistent_audit_event, json_response, AppState, AuthIdentity, ResolvedSettings,
};
use async_trait::async_trait;
use http_body_util::{combinators::BoxBody, BodyExt, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper::{HeaderMap, Method, Response, StatusCode};
use ish_data_plane::events::{ConfigOption, McpServerSpec, UiError, UiErrorCode};
use ish_data_plane::tool_backend::ToolBackend;
use ish_data_plane::types::{ChatMessage, ModelResponse, ToolCall};
use ish_engine::http_api::{ApiReply, ApiRequest};
use ish_engine::session::{SessionFactory, TurnAgent, TurnBuild};
use ish_engine::sse::{SseNext, SseStream, KEEPALIVE_COMMENT};
use ish_engine::{ModelBackend, RunnerConfig};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Idle time on an SSE stream before a keepalive comment is written.
pub const SSE_KEEPALIVE: Duration = Duration::from_secs(15);

/// Model name used when neither the session's `model` option nor `agent.model` names one.
pub const DEFAULT_MODEL: &str = "gpt-4o-mini";

const DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant.";

const AGENT_MEMBERS: &[&str] = &[
    "provider",
    "model",
    "base_url",
    "temperature",
    "max_output_tokens",
    "instructions",
    "system_prompt",
    "max_turns",
    "max_tokens",
    "max_cost_usd",
    "budget",
    "workspace_tools",
    "mock_responses",
    "mock_tools",
];

fn invalid(message: impl Into<String>) -> UiError {
    UiError::new(UiErrorCode::InvalidRequest, message)
}

/// A scripted tool of the `mock` provider.
#[derive(Debug, Clone, PartialEq)]
struct MockToolSpec {
    name: String,
    delay: Duration,
}

/// The `agent` members of a session, checked.
#[derive(Debug, Clone)]
pub(crate) struct AgentOptions {
    provider: String,
    model: Option<String>,
    base_url: Option<String>,
    temperature: Option<f64>,
    max_output_tokens: Option<u64>,
    instructions: Option<String>,
    max_turns: usize,
    max_total_tokens: Option<usize>,
    max_cost_usd: Option<f64>,
    workspace_tools: bool,
    mock_responses: Vec<Value>,
    mock_tools: Vec<MockToolSpec>,
}

fn is_key_member(name: &str) -> bool {
    let flat: String = name
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(flat.as_str(), "apikey" | "key" | "secret" | "token")
}

fn optional_str(map: &Map<String, Value>, name: &str) -> Result<Option<String>, UiError> {
    match map.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid(format!("agent.{name} must be a string"))),
    }
}

fn optional_u64(map: &Map<String, Value>, name: &str) -> Result<Option<u64>, UiError> {
    match map.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("agent.{name} must be a non-negative integer"))),
    }
}

fn optional_f64(map: &Map<String, Value>, name: &str) -> Result<Option<f64>, UiError> {
    match map.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or_else(|| invalid(format!("agent.{name} must be a number"))),
    }
}

impl AgentOptions {
    /// Check the `agent` member of a session's options (absent or null: all defaults).
    pub(crate) fn parse(agent: Option<&Value>) -> Result<Self, UiError> {
        let empty = Map::new();
        let map = match agent {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(map)) => map,
            Some(_) => return Err(invalid("agent must be a JSON object")),
        };
        for name in map.keys() {
            if is_key_member(name) {
                return Err(invalid(format!(
                    "agent.{name}: credentials are never read from a request; configure the \
                     server's provider key (environment or control-plane settings)"
                )));
            }
            if !AGENT_MEMBERS.contains(&name.as_str()) {
                return Err(invalid(format!("unknown agent member '{name}'")));
            }
        }
        let provider = optional_str(map, "provider")?.unwrap_or_else(|| "mock".to_string());
        if !matches!(
            provider.as_str(),
            "mock" | "openai" | "openai-compatible" | "anthropic" | "gemini"
        ) {
            return Err(invalid(
                "agent.provider must be one of: mock, openai, openai-compatible, anthropic, gemini",
            ));
        }
        let budget = match map.get("budget") {
            None | Some(Value::Null) => None,
            Some(Value::Object(budget)) => Some(budget),
            Some(_) => return Err(invalid("agent.budget must be an object")),
        };
        let max_total_tokens = match budget.and_then(|b| b.get("max_tokens")) {
            Some(value) if !value.is_null() => Some(value.as_u64().ok_or_else(|| {
                invalid("agent.budget.max_tokens must be a non-negative integer")
            })?),
            _ => optional_u64(map, "max_tokens")?,
        };
        let max_cost_usd = match budget.and_then(|b| b.get("max_cost_usd")) {
            Some(value) if !value.is_null() => Some(
                value
                    .as_f64()
                    .ok_or_else(|| invalid("agent.budget.max_cost_usd must be a number"))?,
            ),
            _ => optional_f64(map, "max_cost_usd")?,
        };
        let workspace_tools = match map.get("workspace_tools") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(invalid("agent.workspace_tools must be a boolean")),
        };
        let instructions = match (
            optional_str(map, "instructions")?,
            optional_str(map, "system_prompt")?,
        ) {
            (Some(_), Some(_)) => {
                return Err(invalid(
                    "agent.instructions and agent.system_prompt name the same thing; give one",
                ))
            }
            (a, b) => a.or(b),
        };
        let mut mock_responses = Vec::new();
        let mut mock_tools = Vec::new();
        let has_mock_members = map.contains_key("mock_responses") || map.contains_key("mock_tools");
        if has_mock_members && provider != "mock" {
            return Err(invalid(
                "agent.mock_responses and agent.mock_tools apply only to provider 'mock'",
            ));
        }
        match map.get("mock_responses") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    if !item.is_object() {
                        return Err(invalid(
                            "agent.mock_responses must be a list of {content, tool_calls} objects",
                        ));
                    }
                    mock_responses.push(item.clone());
                }
            }
            Some(_) => return Err(invalid("agent.mock_responses must be a list")),
        }
        match map.get("mock_tools") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    match item {
                        Value::String(name) => mock_tools.push(MockToolSpec {
                            name: name.clone(),
                            delay: Duration::ZERO,
                        }),
                        Value::Object(entry) => {
                            let name = optional_str(entry, "name")?
                                .ok_or_else(|| invalid("agent.mock_tools entries need a 'name'"))?;
                            let delay_ms = optional_u64(entry, "delay_ms")?.unwrap_or(0);
                            mock_tools.push(MockToolSpec {
                                name,
                                delay: Duration::from_millis(delay_ms),
                            });
                        }
                        _ => {
                            return Err(invalid(
                                "agent.mock_tools must be a list of names or {name, delay_ms}",
                            ))
                        }
                    }
                }
            }
            Some(_) => return Err(invalid("agent.mock_tools must be a list")),
        }
        Ok(Self {
            provider,
            model: optional_str(map, "model")?,
            base_url: optional_str(map, "base_url")?,
            temperature: optional_f64(map, "temperature")?,
            max_output_tokens: optional_u64(map, "max_output_tokens")?,
            instructions,
            max_turns: optional_u64(map, "max_turns")?.unwrap_or(4).clamp(1, 32) as usize,
            max_total_tokens: max_total_tokens.map(|n| n as usize),
            max_cost_usd,
            workspace_tools,
            mock_responses,
            mock_tools,
        })
    }
}

/// A model that answers from a list, then with a default reply (provider `mock`).
struct ScriptedModel {
    script: Mutex<Vec<Value>>,
}

fn scripted_response(item: Option<&Value>, ordinal: usize) -> ModelResponse {
    let content = match item {
        Some(item) => item
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string),
        None => Some("Default mock response".to_string()),
    };
    let tool_calls = item
        .and_then(|item| item.get("tool_calls"))
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .enumerate()
                .map(|(index, call)| ToolCall {
                    id: call
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call-{ordinal}-{index}")),
                    name: call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    arguments: call.get("arguments").cloned().unwrap_or_else(|| json!({})),
                })
                .collect()
        })
        .unwrap_or_default();
    ModelResponse {
        content,
        tool_calls,
        prompt_tokens: 10,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 15,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

#[async_trait]
impl ModelBackend for ScriptedModel {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        let next = {
            let mut script = self.script.lock();
            if script.is_empty() {
                None
            } else {
                Some(script.remove(0))
            }
        };
        Ok(scripted_response(next.as_ref(), 0))
    }
}

/// A tool of the `mock` provider: succeeds with `ok` after an optional delay.
struct MockTool {
    spec: MockToolSpec,
}

#[async_trait]
impl ToolBackend for MockTool {
    fn name(&self) -> &str {
        &self.spec.name
    }
    fn description(&self) -> &str {
        "Scripted tool of the mock provider"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        if !self.spec.delay.is_zero() {
            tokio::time::sleep(self.spec.delay).await;
        }
        Ok("ok".to_string())
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {"command": {"type": "string"}}}))
    }
}

/// Builds each turn of an ish-server session from the session's `agent` options and its config.
pub struct ServerSessionFactory {
    workspace: PathBuf,
    db_path: PathBuf,
    settings: ResolvedSettings,
    /// Scripted models of `mock` sessions, so a script continues across the session's turns.
    scripts: Mutex<HashMap<String, Arc<ScriptedModel>>>,
}

impl ServerSessionFactory {
    pub fn new(workspace: PathBuf, db_path: PathBuf, settings: ResolvedSettings) -> Self {
        Self {
            workspace,
            db_path,
            settings,
            scripts: Mutex::new(HashMap::new()),
        }
    }

    fn model_for(
        &self,
        build: &TurnBuild<'_>,
        options: &AgentOptions,
        model_name: &str,
    ) -> Result<Arc<dyn ModelBackend>, UiError> {
        if options.provider == "mock" {
            let mut scripts = self.scripts.lock();
            let model = scripts
                .entry(build.session_id.to_string())
                .or_insert_with(|| {
                    Arc::new(ScriptedModel {
                        script: Mutex::new(options.mock_responses.clone()),
                    })
                })
                .clone();
            return Ok(model);
        }
        // a session's agent carries no key member (`admit` refuses one): its key is the server's
        let key = match self.settings.model_key(
            &options.provider,
            None,
            options.base_url.as_deref(),
            true,
        ) {
            Ok(Some(key)) => key,
            Ok(None) => {
                return Err(UiError::new(
                    UiErrorCode::AuthRequired,
                    format!(
                        "no server-side API key is configured for provider '{}'",
                        options.provider
                    ),
                ))
            }
            Err(crate::KeyRefusal::BaseUrl(message)) => return Err(invalid(message)),
            Err(crate::KeyRefusal::ServerKeyNotAllowed) => {
                return Err(invalid(crate::KeyRefusal::SERVER_KEY_NOT_ALLOWED))
            }
        };
        let normalized = match options.provider.as_str() {
            "openai" | "openai-compatible" => "openai_chat",
            "anthropic" => "anthropic",
            _ => "gemini",
        };
        let mut config = Map::new();
        config.insert("provider".into(), json!(normalized));
        config.insert("model".into(), json!(model_name));
        config.insert("api_key".into(), json!(key));
        if let Some(url) = &options.base_url {
            config.insert("base_url".into(), json!(url));
        }
        // A sampling override is sent only when the session asked for one.
        if let Some(temperature) = options.temperature {
            config.insert("temperature".into(), json!(temperature));
        }
        if let Some(limit) = options.max_output_tokens {
            config.insert("max_output_tokens".into(), json!(limit));
        }
        ish_models::model_backend_from_config(&Value::Object(config), None)
            .map_err(|error| invalid(format!("model configuration: {error}")))
    }

    fn tools_for(
        &self,
        build: &TurnBuild<'_>,
        options: &AgentOptions,
    ) -> Result<Vec<Arc<dyn ToolBackend>>, UiError> {
        let mut tools: Vec<Arc<dyn ToolBackend>> = Vec::new();
        if options.workspace_tools {
            let root = match build.cwd {
                None => self.workspace.clone(),
                Some(cwd) => resolve_cwd(&self.workspace, cwd)?,
            };
            let sandbox = ish_caps::os_sandbox::LocalSandbox::new(&root.to_string_lossy());
            for name in ["read_file", "list_dir", "grep"] {
                tools.push(Arc::new(crate::WorkspaceTool {
                    name,
                    sandbox: sandbox.clone(),
                }));
            }
        }
        for spec in &options.mock_tools {
            tools.push(Arc::new(MockTool { spec: spec.clone() }));
        }
        Ok(tools)
    }
}

/// `cwd` as a directory inside the workspace (relative paths resolve against it).
fn resolve_cwd(workspace: &Path, cwd: &str) -> Result<PathBuf, UiError> {
    let joined = workspace.join(cwd);
    let resolved = dunce::canonicalize(&joined)
        .map_err(|_| invalid(format!("cwd '{cwd}' is not a directory of the workspace")))?;
    let root = dunce::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    if resolved.starts_with(&root) && resolved.is_dir() {
        Ok(resolved)
    } else {
        Err(invalid(format!(
            "cwd '{cwd}' is not a directory of the workspace"
        )))
    }
}

impl SessionFactory for ServerSessionFactory {
    /// The operator's policy, on the options the session API parsed: the `agent` member is
    /// checked (no key members; a `base_url` only from `ISH_ALLOWED_BASE_URLS` unless the
    /// provider is `mock`), and a `stdio` MCP server is refused unless `ISH_ALLOW_STDIO_MCP` is
    /// set.
    fn admit(&self, agent: Option<&Value>, mcp_servers: &[McpServerSpec]) -> Result<(), UiError> {
        if let Some(agent) = agent {
            let agent = AgentOptions::parse(Some(agent))?;
            if let (Some(url), false) = (&agent.base_url, agent.provider == "mock") {
                self.settings.check_base_url(url).map_err(invalid)?;
            }
        }
        if !self.settings.allow_stdio_mcp && mcp_servers.iter().any(|s| s.transport == "stdio") {
            return Err(invalid(
                "this server does not start MCP servers with the stdio transport (they run a \
                 command on the server's host); the operator enables them with ISH_ALLOW_STDIO_MCP",
            ));
        }
        Ok(())
    }

    fn config_options(&self) -> Vec<ConfigOption> {
        vec![ConfigOption {
            key: "model".into(),
            name: "Model".into(),
            description: format!(
                "Model name for the next turn. Empty uses the session's agent.model, then {DEFAULT_MODEL}."
            ),
            value_type: "string".into(),
            value: json!(""),
            allowed_values: Vec::new(),
        }]
    }

    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let options = AgentOptions::parse(build.agent)?;
        let model_name = build
            .config
            .get("model")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| options.model.clone())
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let model = self.model_for(build, &options, &model_name)?;
        let tools = self.tools_for(build, &options)?;
        let wal_logger = ish_storage::wal::SqliteWalLogger::new(&self.db_path).ok();
        let config = RunnerConfig {
            wal_logger,
            agent_name: "studio-chat".into(),
            max_turns: options.max_turns,
            max_total_tokens: options.max_total_tokens,
            max_cost_usd: options.max_cost_usd,
            context_max_output_tokens: options.max_output_tokens.map(|n| n as usize),
            ..RunnerConfig::default()
        };
        Ok(TurnAgent {
            model,
            tools,
            config,
            system_prompt: Some(
                options
                    .instructions
                    .unwrap_or_else(|| DEFAULT_INSTRUCTIONS.to_string()),
            ),
        })
    }

    fn auth_env_names(&self) -> Vec<String> {
        [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "TYPESAFE_API_KEY",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    fn agent_info(&self) -> (String, String) {
        (
            "ish-server".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        )
    }
}

type ResponseBody = BoxBody<Bytes, Infallible>;

/// An SSE reply: frames and keepalive comments from `stream`, ending with it. When the client
/// leaves, hyper drops the body and with it the stream (a running turn is not cancelled).
pub(crate) fn sse_response(stream: SseStream, keepalive: Duration) -> Response<ResponseBody> {
    let frames = futures::stream::unfold(Some(stream), move |state| async move {
        let mut stream = state?;
        match stream.next_frame_timeout(keepalive).await {
            SseNext::Frame(frame) => Some((
                Ok::<_, Infallible>(Frame::data(Bytes::from(frame.to_wire()))),
                Some(stream),
            )),
            SseNext::Keepalive => Some((
                Ok(Frame::data(Bytes::from_static(
                    KEEPALIVE_COMMENT.as_bytes(),
                ))),
                Some(stream),
            )),
            SseNext::End => None,
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(StreamBody::new(frames).boxed())
        .unwrap()
}

/// Answer one request under `/api/sessions`. The caller has authenticated it as a system admin.
pub(crate) async fn handle(
    state: &AppState,
    auth: &AuthIdentity,
    method: &Method,
    path: &str,
    query: &str,
    headers: &HeaderMap,
    body: Vec<u8>,
) -> Option<Response<ResponseBody>> {
    // A key in `agent`, a stdio MCP server or a base_url the operator did not allow never
    // reaches the store: `ServerSessionFactory::admit` checks the parsed options of every session
    // the session API creates or loads, whatever spelling of the route reached it.
    let request = ApiRequest {
        method: method.as_str().to_string(),
        path: path.to_string(),
        query: if query.is_empty() {
            None
        } else {
            Some(query.to_string())
        },
        headers: headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_ascii_lowercase(), v.to_string()))
            })
            .collect(),
        body,
    };
    match state.sessions.handle(request).await {
        ApiReply::NotMine => None,
        ApiReply::Sse(stream) => Some(sse_response(stream, SSE_KEEPALIVE)),
        ApiReply::Json {
            status,
            body: reply,
        } => {
            if status == 200 {
                audit(state, auth, method, path, &reply);
            }
            Some(json_response(
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                reply,
            ))
        }
    }
}

fn audit(state: &AppState, auth: &AuthIdentity, method: &Method, path: &str, reply: &Value) {
    let segments: Vec<&str> = path
        .trim_start_matches("/api/sessions")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let event = match (method.as_str(), segments.as_slice()) {
        ("POST", []) => Some((
            "SESSION_CREATED",
            json!({"session_id": reply.get("session_id")}),
        )),
        ("POST", [source, "fork"]) => Some((
            "SESSION_FORKED",
            json!({"source_session_id": source, "session_id": reply.get("session_id")}),
        )),
        ("DELETE", [id]) => Some(("SESSION_CLOSED", json!({"session_id": id}))),
        _ => None,
    };
    if let Some((name, mut details)) = event {
        details["tenant"] = json!(auth.tenant);
        append_persistent_audit_event(state, name, details);
    }
}

/// A session API over an in-memory store with the mock factory, for tests that build `AppState` by hand.
#[cfg(test)]
pub(crate) fn in_memory_api() -> ish_engine::http_api::SessionApi {
    let host = ish_engine::session::SessionHost::new(ish_engine::session::SessionHostConfig {
        store: Arc::new(ish_engine::session::SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(ServerSessionFactory::new(
            std::env::temp_dir(),
            std::env::temp_dir().join(format!("ish-session-unit-{}.sqlite3", uuid::Uuid::new_v4())),
            ResolvedSettings::default(),
        )),
        jobs: Arc::new(ish_engine::session::NoJobs),
    });
    ish_engine::http_api::SessionApi::new(
        host,
        ish_engine::http_api::ApiPolicy {
            allow_agent_options: true,
            legacy_session_routes: true,
        },
    )
}

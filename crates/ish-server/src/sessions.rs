//! The session routes of the control plane: `SessionApi` mounted under `/api/sessions`, the
//! factory that builds each turn from the session's `agent` options, and the SSE response body.
//!
//! Credentials come from the server's settings (`ControlPlaneSettings.provider_api_keys` and the
//! provider environment variables), never from a request body: an `agent` member that names a key
//! is rejected with `invalid_request`, at session creation and again when a turn is built.
//!
//! Three operator policies ([`ResolvedSettings`]) bound what the admin API may ask for: MCP servers
//! with the `stdio` transport (a command run on this host) are refused unless
//! `ISH_ALLOW_STDIO_MCP` enables them, an MCP server over HTTP at a non-public address is refused
//! unless `ISH_ALLOW_PRIVATE_MCP_URLS` allows it, and an `agent.base_url` is accepted only when it
//! is on `ISH_ALLOWED_BASE_URLS`, since the server's own provider key is sent there.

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
use ish_engine::session::commands::{NoWorkspace, SkillInfo, WorkspaceCommands};
use ish_engine::session::features::{
    load_folders_skills, planner_tool, workspace_children, Features, MAX_ACTIVE_SKILLS,
};
use ish_engine::session::{SessionContext, SessionFactory, TurnAgent, TurnBuild};
use ish_engine::sse::{SseNext, SseStream, KEEPALIVE_COMMENT};
use ish_engine::{skill_agent_tools, ModelBackend, PlanState, RunnerConfig};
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

/// The refusal of a member `name` of the object `path` that is not one of `options`.
fn unknown_option(name: &str, path: &str, options: &[&str]) -> UiError {
    UiError::new(
        UiErrorCode::InvalidArgument,
        crate::request_body::unknown_option(name, options),
    )
    .with_details(json!({"name": name, "path": path}))
}

fn declared(map: &Map<String, Value>, path: &str, options: &[&str]) -> Result<(), UiError> {
    match crate::request_body::undeclared(map, options) {
        Some(name) => Err(unknown_option(name, path, options)),
        None => Ok(()),
    }
}

/// The objects of the list `agent.<list>` of a session about to be created, each with its path.
fn entries<'a>(
    agent: &'a Value,
    list: &str,
) -> impl Iterator<Item = (String, &'a Map<String, Value>)> {
    let path = format!("agent.{list}");
    let items = agent
        .get(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    items
        .enumerate()
        .filter_map(move |(at, item)| Some((format!("{path}[{at}]"), item.as_object()?)))
}

/// What [`AgentOptions::parse`] does not read of a `mock` script: a member nothing declares and a value of
/// another type, at any depth. Only a new session is refused for them: a stored one ran without reading them.
fn check_script(agent: &Value) -> Result<(), UiError> {
    let text = |map: &Map<String, Value>, path: &str, name: &str| match map.get(name) {
        None | Some(Value::Null | Value::String(_)) => Ok(()),
        Some(_) => Err(invalid(format!("{path}.{name} must be a string"))),
    };
    for (path, response) in entries(agent, "mock_responses") {
        declared(response, &path, &["content", "tool_calls"])?;
        let calls = response.get("tool_calls").and_then(Value::as_array);
        for (at, call) in calls.into_iter().flatten().enumerate() {
            let path = format!("{path}.tool_calls[{at}]");
            let call = call
                .as_object()
                .ok_or_else(|| invalid(format!("{path} must be an object")))?;
            declared(call, &path, &["id", "name", "arguments"])?;
            text(call, &path, "id")?;
            text(call, &path, "name")?;
        }
    }
    for (path, tool) in entries(agent, "mock_tools") {
        declared(tool, &path, &["name", "delay_ms"])?;
    }
    Ok(())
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
    /// The model a turn calls whose option `model` is `chosen`.
    fn model_name(&self, chosen: &str) -> String {
        match (chosen, &self.model) {
            ("", Some(model)) => model.clone(),
            ("", None) => DEFAULT_MODEL.to_string(),
            _ => chosen.to_string(),
        }
    }

    /// What a session of this agent can switch on: each works on the workspace, so an agent without its tools has none.
    fn features(&self) -> Features {
        let served = self.workspace_tools.then_some(false);
        Features {
            planner: served,
            subagents: served,
            skills: served,
        }
    }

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
                return Err(unknown_option(name, "agent", AGENT_MEMBERS));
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
        if let Some(budget) = budget {
            declared(budget, "agent.budget", &["max_tokens", "max_cost_usd"])?;
        }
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
                    let content = item.get("content");
                    let calls = item.get("tool_calls");
                    if !item.is_object()
                        || content.is_some_and(|text| !text.is_null() && !text.is_string())
                        || calls.is_some_and(|calls| !calls.is_null() && !calls.is_array())
                    {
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
            // a blank base_url is absent, as a blank key is
            base_url: optional_str(map, "base_url")?.filter(|url| !url.trim().is_empty()),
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
    /// It stands in for the tool of ish that has its name.
    fn own_tool(&self) -> bool {
        true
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

    /// The skills of a session that works in `folder` and has `added` folders: of those, the ones
    /// that are still folders of the workspace.
    fn skills_of(
        &self,
        folder: PathBuf,
        added: &[String],
    ) -> (
        ish_context::SkillCatalog,
        Vec<ish_data_plane::types::Warning>,
    ) {
        let added = added.iter();
        let added = added.filter_map(|added| resolve_cwd(&self.workspace, added).ok());
        load_folders_skills(&std::iter::once(folder).chain(added).collect::<Vec<_>>())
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
        // a session's agent carries no key member (`admit` refuses one): its key is the server's,
        // for a turn whose message came from a caller that may use it
        let may_use_server_key = build
            .origin
            .and_then(crate::AuthIdentity::from_origin)
            .is_some_and(|sender| crate::may_use_server_key(&sender));
        let key = match self.settings.model_key(
            &options.provider,
            None,
            options.base_url.as_deref(),
            may_use_server_key,
        ) {
            Ok(Some(key)) => key,
            Ok(None) => {
                return Err(UiError::new(
                    UiErrorCode::AuthRequired,
                    format!(
                        "no server-side API key is configured for provider '{}'",
                        options.provider
                    ),
                )
                .with_details(json!({
                    "variables": ish_models::config::api_key_env_names(
                        crate::canonical_provider(&options.provider),
                    ),
                })))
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
        if let Some(effort) = build.config.get("effort").filter(|v| *v != "default") {
            config.insert("reasoning_effort".into(), effort.clone());
        }
        ish_models::model_backend_from_config(&Value::Object(config), None)
            .map_err(|error| invalid(format!("model configuration: {error}")))
    }

    /// Drop what the factory keeps for session `id` (its mock script) once it is closed.
    pub(crate) fn forget_session(&self, id: &str) {
        self.scripts.lock().remove(id);
    }

    /// How many sessions the factory keeps something for.
    #[cfg(test)]
    pub(crate) fn kept_sessions(&self) -> usize {
        self.scripts.lock().len()
    }

    /// The folder a session with this `cwd` works in.
    fn folder_of(&self, cwd: Option<&str>) -> Result<PathBuf, UiError> {
        cwd.map_or_else(
            || Ok(self.workspace.clone()),
            |cwd| resolve_cwd(&self.workspace, cwd),
        )
    }

    fn tools_for(
        &self,
        build: &TurnBuild<'_>,
        options: &AgentOptions,
    ) -> Result<Vec<Arc<dyn ToolBackend>>, UiError> {
        let mut tools: Vec<Arc<dyn ToolBackend>> = Vec::new();
        if options.workspace_tools {
            let root = self.folder_of(build.cwd)?;
            let sandbox = ish_caps::os_sandbox::LocalSandbox::new(&root.to_string_lossy());
            for name in WORKSPACE_TOOLS {
                tools.push(Arc::new(crate::WorkspaceTool {
                    name,
                    sandbox: sandbox.clone(),
                    workspace: self.workspace.clone(),
                }));
            }
        }
        for spec in &options.mock_tools {
            tools.push(Arc::new(MockTool { spec: spec.clone() }));
        }
        Ok(tools)
    }
}

/// The tools of `agent.workspace_tools`, all read-only.
const WORKSPACE_TOOLS: [&str; 3] = ["read_file", "list_dir", "grep"];

/// The most skills the system prompt lists.
const LISTED_SKILLS: usize = 40;

/// The skills of a session's folder, for its commands.
struct FolderSkills(ish_context::SkillCatalog);

impl WorkspaceCommands for FolderSkills {
    fn skills(&self) -> Vec<SkillInfo> {
        let skills = self.0.list().into_iter();
        skills
            .map(|(name, description)| SkillInfo { name, description })
            .collect()
    }
}

/// Whether `folder` (canonical) is a directory of the workspace now.
pub(crate) fn in_workspace(workspace: &Path, folder: &Path) -> bool {
    resolve_cwd(workspace, &folder.to_string_lossy()).is_ok_and(|resolved| resolved == folder)
}

/// `cwd` as a folder of the workspace (a relative path is relative to it).
fn resolve_cwd(workspace: &Path, cwd: &str) -> Result<PathBuf, UiError> {
    ish_caps::os_sandbox::working_dir_in(&[workspace], cwd)
        .map_err(|reason| UiError::new(UiErrorCode::InvalidArgument, reason))
}

/// How long a request to the user stays open on a server.
const ANSWER_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

impl SessionFactory for ServerSessionFactory {
    fn check_new_agent(&self, agent: Option<&Value>) -> Result<(), UiError> {
        AgentOptions::parse(agent)?;
        agent.map_or(Ok(()), check_script)
    }

    /// The server's own provider keys: a session's agent carries none.
    fn secrets(&self) -> Vec<String> {
        let keys = self.settings.provider_api_keys.values();
        keys.flat_map(|key| ish_models::transport::request_secrets("", key, &Default::default()))
            .collect()
    }

    /// The operator's policy, on the options the session API parsed: the `agent` member is
    /// checked (no key members; a `base_url` only from `ISH_ALLOWED_BASE_URLS` unless the
    /// provider is `mock`), a `stdio` MCP server is refused unless `ISH_ALLOW_STDIO_MCP` is set,
    /// and an HTTP MCP server at a non-public address unless `ISH_ALLOW_PRIVATE_MCP_URLS` is set.
    /// The working folder must lie in the workspace.
    fn admit(
        &self,
        agent: Option<&Value>,
        cwd: Option<&str>,
        mcp_servers: &[McpServerSpec],
    ) -> Result<Option<String>, UiError> {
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
        if !self.settings.allow_private_mcp_urls {
            for spec in mcp_servers.iter().filter(|s| s.transport != "stdio") {
                if let Some(url) = &spec.url {
                    crate::ssrf::check_public_url(url)
                        .map(drop)
                        .map_err(|reason| {
                            invalid(format!(
                                "MCP server '{}': {reason}; this server connects only to public \
                             addresses unless the operator sets ISH_ALLOW_PRIVATE_MCP_URLS",
                                spec.name
                            ))
                        })?;
                }
            }
        }
        cwd.map(|cwd| {
            resolve_cwd(&self.workspace, cwd).map(|folder| folder.to_string_lossy().into_owned())
        })
        .transpose()
    }

    /// Where the workspace tools of a session read.
    fn tools_root(&self, cwd: Option<&str>) -> Result<Option<PathBuf>, String> {
        let root = match cwd {
            None => self.workspace.clone(),
            Some(cwd) => resolve_cwd(&self.workspace, cwd).map_err(|error| error.message)?,
        };
        std::path::absolute(&root)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// Inside the workspace, like a session's working directory.
    fn admit_folder(&self, path: &str) -> Result<(), UiError> {
        resolve_cwd(&self.workspace, path).map(drop)
    }

    /// Nobody may be there to answer a request, and its turn holds a session slot meanwhile.
    fn longest_answer_wait(&self) -> Option<Duration> {
        Some(ANSWER_LIMIT)
    }

    fn session_deleted(&self, id: &str) {
        self.forget_session(id);
    }

    /// Every close, the idle one included, which passes no route of this server.
    fn session_closed(&self, id: &str) {
        self.forget_session(id);
    }

    // "Empty uses the session's agent.model", as the option says.
    fn takes_blank_model(&self) -> bool {
        true
    }

    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        let agent = AgentOptions::parse(context.agent.as_ref());
        let mut options = vec![
            ConfigOption::model(
                format!(
                    "Model name for the next turn. Empty uses the session's agent.model, then {DEFAULT_MODEL}."
                ),
                "",
                vec![],
            ),
            ConfigOption::effort("default"),
        ];
        options.extend(
            agent
                .map(|agent| agent.features().options())
                .unwrap_or_default(),
        );
        options
    }

    fn called_model(&self, context: &SessionContext, model: &str) -> Option<(String, String)> {
        let agent = AgentOptions::parse(context.agent.as_ref()).ok()?;
        let provider = match crate::canonical_provider(&agent.provider) {
            native @ ("anthropic" | "gemini") => native,
            _ => return None,
        };
        Some((provider.to_string(), agent.model_name(model)))
    }

    /// The skills of the session's folders.
    fn workspace(&self, context: &SessionContext) -> Arc<dyn WorkspaceCommands> {
        let agent = AgentOptions::parse(context.agent.as_ref());
        let folder = self.folder_of(context.cwd.as_deref());
        match (agent, folder) {
            (Ok(agent), Ok(folder)) if agent.workspace_tools => {
                Arc::new(FolderSkills(self.skills_of(folder, &context.folders).0))
            }
            _ => Arc::new(NoWorkspace),
        }
    }

    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let options = AgentOptions::parse(build.agent)?;
        let chosen = build.config.get("model").and_then(Value::as_str);
        let model_name = options.model_name(chosen.unwrap_or_default());
        let model = self.model_for(build, &options, &model_name)?;
        let mut tools = self.tools_for(build, &options)?;
        // Opening the log waits for the database, and a turn is built on an async worker.
        let opened = ish_engine::blocking::off_the_worker(|| {
            ish_storage::wal::SqliteWalLogger::new(&self.db_path)
        });
        // The turn runs without its log rather than not at all, and says so.
        let (wal_logger, startup_warnings) = match opened {
            Ok(logger) => (Some(logger), Vec::new()),
            Err(error) => {
                let message =
                    format!("this turn is not recorded: its run log could not be opened: {error}");
                let warning = ish_data_plane::types::Warning::new("run_log_unavailable", message);
                (None, vec![warning])
            }
        };
        let mut config = RunnerConfig {
            wal_logger,
            startup_warnings,
            agent_name: "studio-chat".into(),
            max_turns: options.max_turns,
            max_total_tokens: options.max_total_tokens,
            max_cost_usd: options.max_cost_usd,
            context_max_output_tokens: options.max_output_tokens.map(|n| n as usize),
            ..RunnerConfig::default()
        };
        let mut instructions = options
            .instructions
            .clone()
            .unwrap_or_else(|| DEFAULT_INSTRUCTIONS.to_string());
        let features = options.features().set_by(build.config);
        // Beside what reads the workspace, which is all a child gets.
        let children = (features.subagents == Some(true))
            .then(|| {
                let own = &tools[..WORKSPACE_TOOLS.len()];
                workspace_children(&model, own, &config)
            })
            .transpose()
            .map_err(UiError::invalid_request)?;
        tools.extend(children.flatten());
        if features.planner == Some(true) {
            tools.push(planner_tool(PlanState::new()));
        }
        if features.skills == Some(true) {
            let (catalog, left_out) = self.skills_of(self.folder_of(build.cwd)?, build.folders);
            config.startup_warnings.extend(left_out);
            let listed = catalog.get_catalog_prompt(LISTED_SKILLS);
            if !listed.is_empty() {
                instructions = format!("{instructions}\n\n{listed}");
            }
            tools.extend(skill_agent_tools(catalog, Some(MAX_ACTIVE_SKILLS)));
        }
        Ok(TurnAgent {
            model,
            tools,
            config,
            system_prompt: Some(instructions),
            host: None,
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
pub(crate) fn sse_response(
    stream: SseStream,
    keepalive: Duration,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Response<ResponseBody> {
    // The stream's slot is given back when the stream ends or its client goes.
    let frames = futures::stream::unfold(Some((stream, slot)), move |state| async move {
        let (mut stream, slot) = state?;
        match stream.next_frame_timeout(keepalive).await {
            SseNext::Frame(frame) => Some((
                Ok::<_, Infallible>(Frame::data(Bytes::from(frame.to_wire()))),
                Some((stream, slot)),
            )),
            SseNext::Keepalive => Some((
                Ok(Frame::data(Bytes::from_static(
                    KEEPALIVE_COMMENT.as_bytes(),
                ))),
                Some((stream, slot)),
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

const TOO_MANY_STREAMS: &str = "the server is serving its maximum number of event streams; requests that are not streams are still served";

/// Answer one request under `/api/sessions`. The caller has authenticated it as a system admin.
pub(crate) async fn handle(
    state: &Arc<AppState>,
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
        // A turn is built for who sent its message (the server's provider key).
        origin: Some(auth.origin()),
    };
    // An event stream takes a slot before its request runs (a prompt's turn is not run without
    // one): streams are long-lived, and some connections stay for the short requests that
    // control or close them.
    let stream_slot = if state.sessions.opens_stream(&request) {
        let Ok(slot) = Arc::clone(&state.event_streams).try_acquire_owned() else {
            return Some(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ok": false, "error": TOO_MANY_STREAMS, "max_streams": crate::MAX_EVENT_STREAMS}),
            ));
        };
        Some(slot)
    } else {
        None
    };
    let kept = kept_for_project(&request.body);
    let query = request.query.as_deref();
    let audited = audit_event(method, path, query, kept, &Value::Null).is_some();
    let call = SessionCall {
        state: Arc::clone(state),
        auth: auth.clone(),
        method: method.clone(),
        path: path.to_string(),
        request,
        kept,
        stream_slot,
    };
    if !audited {
        return call.carry_out().await;
    }
    // A route with an audit entry is carried out and recorded in a task of its own: the server
    // drops the request's future when its client leaves, and that must not cut a close short or
    // lose the entry. The server waits for these tasks before it closes its sessions.
    let running = state.in_flight.enter(SESSION_CALLS.to_string(), usize::MAX);
    let task = tokio::spawn(async move {
        let _running = running;
        call.carry_out().await
    });
    match task.await {
        Ok(response) => response,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Some(json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "The server is stopping"}),
        )),
    }
}

/// One request of the session API, with what answering it needs.
struct SessionCall {
    state: Arc<AppState>,
    auth: AuthIdentity,
    method: Method,
    path: String,
    request: ApiRequest,
    /// [`kept_for_project`] of the request's body.
    kept: Option<&'static str>,
    stream_slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl SessionCall {
    async fn carry_out(self) -> Option<Response<ResponseBody>> {
        let Self {
            state,
            auth,
            method,
            path,
            request,
            kept,
            stream_slot,
        } = self;
        let (state, auth, method, path) = (&state, &auth, &method, path.as_str());
        let query = request.query.clone();
        match state.sessions.handle(request).await {
            ApiReply::NotMine => None,
            ApiReply::Sse(stream) => Some(sse_response(stream, SSE_KEEPALIVE, stream_slot)),
            ApiReply::Json {
                status,
                body: reply,
            } => {
                if status == 200 {
                    if let ("DELETE", [id]) = (method.as_str(), session_segments(path).as_slice()) {
                        state.session_factory.forget_session(id);
                    }
                    // The session API has acted. An audit entry that cannot be written is never
                    // dropped silently: the caller is told, with the result of what was done.
                    if !audit(state, auth, method, path, (query.as_deref(), kept), &reply).await {
                        return Some(json_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({
                                "ok": false,
                                "error": "The request was carried out, but its audit entry could not be recorded",
                                "result": reply,
                            }),
                        ));
                    }
                }
                Some(json_response(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    reply,
                ))
            }
        }
    }
}

/// The key under which the session calls still running are counted.
pub(crate) const SESSION_CALLS: &str = "session-calls";

/// Whether a request carries a message for a session (a prompt, a queued message or a change of
/// one), in any spelling of the path the session API routes there.
pub(crate) fn is_prompt(
    api: &ish_engine::http_api::SessionApi,
    method: &Method,
    path: &str,
) -> bool {
    let request = ApiRequest {
        method: method.as_str().to_string(),
        path: path.to_string(),
        ..ApiRequest::default()
    };
    api.carries_message(&request)
}

/// The path segments after `/api/sessions`, percent-decoded as the session API reads them.
fn session_segments(path: &str) -> Vec<String> {
    path.strip_prefix("/api/sessions")
        .unwrap_or_default()
        .split('/')
        .filter(|s| !s.is_empty())
        .map(crate::decode_path_segment)
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Request bodies this thread has parsed for [`kept_for_project`].
    pub(crate) static BODIES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The option a request answers a permission request with, when it keeps a rule for the project.
fn kept_for_project(body: &[u8]) -> Option<&'static str> {
    #[cfg(test)]
    BODIES_READ.with(|count| count.set(count.get() + 1));
    const KEEPS: &str = ish_data_plane::events::PermissionOption::ALLOW_PROJECT;
    let body: Value = serde_json::from_slice(body).ok()?;
    (body["option_id"] == KEEPS).then_some(KEEPS)
}

/// The audit event of a session route and its details, for a route that has one. `kept`: see
/// [`kept_for_project`].
fn audit_event(
    method: &Method,
    path: &str,
    query: Option<&str>,
    kept: Option<&str>,
    reply: &Value,
) -> Option<(&'static str, Value)> {
    let segments = session_segments(path);
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    match (method.as_str(), segments.as_slice()) {
        ("POST", []) => Some((
            "SESSION_CREATED",
            json!({"session_id": reply.get("session_id")}),
        )),
        ("POST", [source, "fork"]) => Some((
            "SESSION_FORKED",
            json!({"source_session_id": source, "session_id": reply.get("session_id")}),
        )),
        ("DELETE", [id]) => {
            let event = if ish_engine::http_api::deletes_stored(query) {
                "SESSION_DELETED"
            } else {
                "SESSION_CLOSED"
            };
            Some((event, json!({"session_id": id})))
        }
        ("PUT", [id, "trust"]) => Some((
            "SESSION_TRUST_CHANGED",
            json!({"session_id": id, "path": reply.get("path"), "state": reply.get("state")}),
        )),
        ("POST", [id, "folders"] | [id, "folders", "remove"]) => Some((
            "SESSION_FOLDER_CHANGED",
            json!({"session_id": id, "folders": reply.get("folders")}),
        )),
        ("DELETE", [id, "rules", rule]) => Some((
            "SESSION_RULE_REMOVED",
            json!({"session_id": id, "rule_id": rule}),
        )),
        // A rule for the project counts in every session of the folder.
        ("POST", [id, "permissions", request]) if kept.is_some() => Some((
            "SESSION_RULE_KEPT",
            json!({"session_id": id, "request_id": request, "option_id": kept}),
        )),
        ("POST", [id, "checkpoints", checkpoint, "restore"]) => Some((
            "SESSION_RESTORED",
            json!({"session_id": id, "checkpoint_id": checkpoint}),
        )),
        _ => None,
    }
}

/// Record a session route's audit entry on the database write thread. False when the route has
/// one and it could not be written.
async fn audit(
    state: &Arc<AppState>,
    auth: &AuthIdentity,
    method: &Method,
    path: &str,
    (query, kept): (Option<&str>, Option<&str>),
    reply: &Value,
) -> bool {
    let Some((name, mut details)) = audit_event(method, path, query, kept, reply) else {
        return true;
    };
    details["tenant"] = json!(auth.tenant);
    let recorded = crate::db_write(state, move |state| {
        append_persistent_audit_event(state, name, details)
    });
    recorded.await == Ok(true)
}

/// A session API over an in-memory store with the mock factory, and the factory, for tests that
/// build `AppState` by hand.
#[cfg(test)]
pub(crate) fn in_memory_api() -> (ish_engine::http_api::SessionApi, Arc<ServerSessionFactory>) {
    let factory = Arc::new(ServerSessionFactory::new(
        std::env::temp_dir(),
        std::env::temp_dir().join(format!("ish-session-unit-{}.sqlite3", uuid::Uuid::new_v4())),
        ResolvedSettings::default(),
    ));
    let host = ish_engine::session::SessionHost::new(ish_engine::session::SessionHostConfig {
        store: Arc::new(ish_engine::session::SessionStore::open_in_memory().unwrap()),
        factory: factory.clone(),
        jobs: Arc::new(ish_engine::session::NoJobs),
    });
    let api = ish_engine::http_api::SessionApi::new(
        host,
        ish_engine::http_api::ApiPolicy {
            allow_agent_options: true,
        },
        ish_engine::http_api::ClientLimits::trusted_clients(),
    );
    (api, factory)
}

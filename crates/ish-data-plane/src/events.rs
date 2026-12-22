//! The protocol-neutral UI event and control model (0.2.1, section F / Appendix C).
//!
//! One event shape for every adapter: ACP, the HTTP/SSE servers and the SDK streaming API all carry
//! [`CoreEvent`]s. An event belongs to a session, has a session-scoped gapless `sequence`, a kind
//! (the SSE `event:` name) and a JSON payload whose fields are fixed per kind (see [`kind`]).
//!
//! The engine's own [`crate::types::StreamEvent`] stays the loop's raw callback shape; the session
//! runtime in `ish-engine` turns it into `CoreEvent`s (adds kind, locations, diff, session sequence).

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Event kind names (the SSE `event:` field and the `kind` of a stored event).
pub mod kind {
    pub const TURN_START: &str = "turn_start";
    pub const TOKEN: &str = "token";
    pub const THOUGHT: &str = "thought";
    pub const TOOL_START: &str = "tool_start";
    pub const TOOL_UPDATE: &str = "tool_update";
    pub const TOOL_END: &str = "tool_end";
    pub const PLAN: &str = "plan";
    pub const USAGE: &str = "usage";
    pub const PERMISSION_REQUESTED: &str = "permission_requested";
    pub const PERMISSION_RESOLVED: &str = "permission_resolved";
    pub const MODE_CHANGED: &str = "mode_changed";
    pub const CONFIG_CHANGED: &str = "config_changed";
    pub const AVAILABLE_COMMANDS: &str = "available_commands";
    pub const BACKGROUND_JOB_STARTED: &str = "background_job_started";
    pub const BACKGROUND_JOB_ENDED: &str = "background_job_ended";
    pub const COMPACTION: &str = "compaction";
    pub const STREAM_RETRY: &str = "stream_retry";
    pub const WARNING: &str = "warning";
    pub const ERROR: &str = "error";
    pub const TURN_END: &str = "turn_end";
    pub const SESSION_CLOSED: &str = "session_closed";

    /// Every kind a session can emit, in documentation order.
    pub const ALL: &[&str] = &[
        TURN_START,
        TOKEN,
        THOUGHT,
        TOOL_START,
        TOOL_UPDATE,
        TOOL_END,
        PLAN,
        USAGE,
        PERMISSION_REQUESTED,
        PERMISSION_RESOLVED,
        MODE_CHANGED,
        CONFIG_CHANGED,
        AVAILABLE_COMMANDS,
        BACKGROUND_JOB_STARTED,
        BACKGROUND_JOB_ENDED,
        COMPACTION,
        STREAM_RETRY,
        WARNING,
        ERROR,
        TURN_END,
        SESSION_CLOSED,
    ];
}

/// One event of a session, as stored, replayed, streamed over SSE and handed to SDKs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreEvent {
    /// Stable id: `<session_id>:<sequence as 16 hex digits>`.
    pub event_id: String,
    pub session_id: String,
    /// Session-scoped, gapless, starts at 1 and continues across turns and process restarts.
    pub sequence: u64,
    pub kind: String,
    pub payload: Value,
    /// Unix milliseconds when the event was recorded.
    pub time_ms: i64,
    /// Set on events a subagent produced: the parent's tool call that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    /// The subagent's own event number (gapless per subagent) for a forwarded event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_sequence: Option<u64>,
}

impl CoreEvent {
    pub fn event_id_for(session_id: &str, sequence: u64) -> String {
        format!("{session_id}:{sequence:016x}")
    }

    /// The JSON shape every adapter serializes (SSE `data:`, SDK event, stored row view).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn payload_str(&self, key: &str) -> Option<&str> {
        self.payload.get(key).and_then(Value::as_str)
    }
}

/// Why a turn ended. The exact string travels in every adapter (ACP: `_meta.ish.stop_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    LengthError,
    MaxTurns,
    Cancelled,
    Refusal,
    EmptyFinal,
    ContextOverflow,
    Interrupted,
    Error,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::EndTurn => "end_turn",
            StopReason::LengthError => "length_error",
            StopReason::MaxTurns => "max_turns",
            StopReason::Cancelled => "cancelled",
            StopReason::Refusal => "refusal",
            StopReason::EmptyFinal => "empty_final",
            StopReason::ContextOverflow => "context_overflow",
            StopReason::Interrupted => "interrupted",
            StopReason::Error => "error",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "end_turn" => StopReason::EndTurn,
            "length_error" => StopReason::LengthError,
            "max_turns" => StopReason::MaxTurns,
            "cancelled" => StopReason::Cancelled,
            "refusal" => StopReason::Refusal,
            "empty_final" => StopReason::EmptyFinal,
            "context_overflow" => StopReason::ContextOverflow,
            "interrupted" => StopReason::Interrupted,
            "error" => StopReason::Error,
            _ => return None,
        })
    }

    /// ACP `stopReason` for this reason, or the error code a `session/prompt` fails with.
    pub fn acp(self) -> Result<&'static str, UiErrorCode> {
        match self {
            StopReason::EndTurn | StopReason::EmptyFinal => Ok("end_turn"),
            StopReason::LengthError => Ok("max_tokens"),
            StopReason::MaxTurns => Ok("max_turn_requests"),
            StopReason::Cancelled => Ok("cancelled"),
            StopReason::Refusal => Ok("refusal"),
            StopReason::ContextOverflow => Err(UiErrorCode::ContextOverflow),
            StopReason::Interrupted => Err(UiErrorCode::Interrupted),
            StopReason::Error => Err(UiErrorCode::ModelFailure),
        }
    }
}

/// The stable control and turn error codes of F's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiErrorCode {
    SessionNotFound,
    JobNotFound,
    /// A known job whose processes could not be ended (not permitted, or still running after the
    /// last signal). The job stays listed.
    JobNotEnded,
    UnknownOption,
    InvalidOptionValue,
    UnknownPermissionOption,
    InvalidRequest,
    AuthRequired,
    ContextOverflow,
    Interrupted,
    ModelFailure,
}

impl UiErrorCode {
    pub const ALL: [UiErrorCode; 11] = [
        UiErrorCode::SessionNotFound,
        UiErrorCode::JobNotFound,
        UiErrorCode::JobNotEnded,
        UiErrorCode::UnknownOption,
        UiErrorCode::InvalidOptionValue,
        UiErrorCode::UnknownPermissionOption,
        UiErrorCode::InvalidRequest,
        UiErrorCode::AuthRequired,
        UiErrorCode::ContextOverflow,
        UiErrorCode::Interrupted,
        UiErrorCode::ModelFailure,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiErrorCode::SessionNotFound => "session_not_found",
            UiErrorCode::JobNotFound => "job_not_found",
            UiErrorCode::JobNotEnded => "job_not_ended",
            UiErrorCode::UnknownOption => "unknown_option",
            UiErrorCode::InvalidOptionValue => "invalid_option_value",
            UiErrorCode::UnknownPermissionOption => "unknown_permission_option",
            UiErrorCode::InvalidRequest => "invalid_request",
            UiErrorCode::AuthRequired => "auth_required",
            UiErrorCode::ContextOverflow => "context_overflow",
            UiErrorCode::Interrupted => "interrupted",
            UiErrorCode::ModelFailure => "model_failure",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|code| code.as_str() == text)
    }

    /// JSON-RPC error code (F's table).
    pub fn jsonrpc(self) -> i64 {
        match self {
            UiErrorCode::SessionNotFound
            | UiErrorCode::JobNotFound
            | UiErrorCode::UnknownOption
            | UiErrorCode::InvalidOptionValue
            | UiErrorCode::UnknownPermissionOption => -32602,
            UiErrorCode::InvalidRequest => -32600,
            UiErrorCode::AuthRequired => -32000,
            UiErrorCode::JobNotEnded
            | UiErrorCode::ContextOverflow
            | UiErrorCode::Interrupted
            | UiErrorCode::ModelFailure => -32603,
        }
    }

    /// HTTP status (F's table).
    pub fn http_status(self) -> u16 {
        match self {
            UiErrorCode::SessionNotFound | UiErrorCode::JobNotFound => 404,
            UiErrorCode::UnknownOption
            | UiErrorCode::InvalidOptionValue
            | UiErrorCode::UnknownPermissionOption
            | UiErrorCode::InvalidRequest => 400,
            UiErrorCode::AuthRequired => 401,
            UiErrorCode::ContextOverflow => 422,
            UiErrorCode::JobNotEnded | UiErrorCode::Interrupted => 409,
            UiErrorCode::ModelFailure => 502,
        }
    }
}

/// A control or turn failure: stable code plus Rust's message.
#[derive(Debug, Clone, PartialEq, thiserror::Error, Serialize, Deserialize)]
#[error("{code:?}: {message}")]
pub struct UiError {
    pub code: UiErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

impl UiError {
    pub fn new(code: UiErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Value::Null,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn session_not_found(id: &str) -> Self {
        Self::new(
            UiErrorCode::SessionNotFound,
            format!("unknown session '{id}'"),
        )
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(UiErrorCode::InvalidRequest, message)
    }

    /// `{"code": "...", "error": "...", "details": ...}` — the HTTP / SSE error body.
    pub fn to_body(&self) -> Value {
        let mut body = Map::new();
        body.insert("code".into(), json!(self.code.as_str()));
        body.insert("error".into(), json!(self.message));
        if !self.details.is_null() {
            body.insert("details".into(), self.details.clone());
        }
        Value::Object(body)
    }
}

/// Session modes. `auto` runs every tool, `ask` pauses for permission before mutating tools,
/// `readonly` mounts only read-only tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Ask,
    Readonly,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Auto, Mode::Ask, Mode::Readonly];

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Ask => "ask",
            Mode::Readonly => "readonly",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|mode| mode.as_str() == text)
    }
}

/// ACP-style tool kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

impl ToolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolKind::Read => "read",
            ToolKind::Edit => "edit",
            ToolKind::Delete => "delete",
            ToolKind::Move => "move",
            ToolKind::Search => "search",
            ToolKind::Execute => "execute",
            ToolKind::Think => "think",
            ToolKind::Fetch => "fetch",
            ToolKind::SwitchMode => "switch_mode",
            ToolKind::Other => "other",
        }
    }

    /// Kind of a tool by its published name (ish's sandbox tools, with the common aliases).
    pub fn of_tool(name: &str) -> Self {
        match name {
            "read" | "read_file" | "view" | "cat" | "read_skill" | "read_context" => ToolKind::Read,
            "write" | "write_file" | "edit" | "edit_file" | "patch" | "apply_patch"
            | "str_replace" | "create_file" => ToolKind::Edit,
            "delete" | "delete_file" | "remove" | "rm" => ToolKind::Delete,
            "move" | "rename" | "mv" => ToolKind::Move,
            "grep" | "glob" | "find" | "search" | "list" | "ls" | "list_dir" | "search_skills"
            | "grep_context" => ToolKind::Search,
            "bash" | "shell" | "exec" | "run" | "eval_code" | "terminal" => ToolKind::Execute,
            "update_plan" | "think" => ToolKind::Think,
            "fetch" | "web_fetch" | "http" | "web_search" => ToolKind::Fetch,
            _ => ToolKind::Other,
        }
    }

    /// Whether a tool of this kind never changes files or processes.
    pub fn is_read_only(self) -> bool {
        matches!(
            self,
            ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch
        )
    }
}

/// File locations a tool call touches: `[{path, line?}]`, from its arguments.
pub fn tool_locations(arguments: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(map) = arguments.as_object() else {
        return out;
    };
    for key in [
        "path",
        "file_path",
        "filepath",
        "file",
        "filename",
        "target",
        "directory",
        "dir",
    ] {
        if let Some(path) = map.get(key).and_then(Value::as_str) {
            if path.is_empty() {
                continue;
            }
            let mut location = Map::new();
            location.insert("path".into(), json!(path));
            let line = ["line", "start_line", "offset"]
                .iter()
                .find_map(|k| map.get(*k).and_then(Value::as_u64));
            if let Some(line) = line {
                location.insert("line".into(), json!(line));
            }
            out.push(Value::Object(location));
            break;
        }
    }
    if let Some(paths) = map.get("paths").and_then(Value::as_array) {
        for path in paths.iter().filter_map(Value::as_str) {
            out.push(json!({"path": path}));
        }
    }
    out
}

/// One piece of prompt content. Two `AgentSession` methods carry it (`prompt`, `prompt_parts`). On the
/// wire `text` and `image {media_type, data}` are the schema's `ContentPart` variants; `resource_link`
/// and `resource` arrive only from ACP clients. On the
/// wire `text` and `image {media_type, data}` are the schema's `ContentPart` variants; `resource_link`
/// and `resource` arrive only from ACP clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        /// Base64 image bytes.
        data: String,
        #[serde(rename = "media_type")]
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

impl ContentPart {
    /// The text the model receives for a non-image part; a link names its target, an embedded
    /// resource holds its text.
    pub fn model_text(&self) -> Option<String> {
        match self {
            ContentPart::Text { text } => Some(text.clone()),
            ContentPart::Image { .. } => None,
            ContentPart::ResourceLink {
                uri,
                name,
                description,
                ..
            } => Some(match description {
                Some(description) if !description.is_empty() => {
                    format!("[Resource: {name}]({uri}) — {description}")
                }
                _ => format!("[Resource: {name}]({uri})"),
            }),
            ContentPart::Resource {
                uri, text, blob, ..
            } => Some(match (text, blob) {
                (Some(text), _) => format!("[Resource: {uri}]\n{text}"),
                (None, Some(_)) => format!("[Resource: {uri}] (binary content not shown)"),
                (None, None) => format!("[Resource: {uri}]"),
            }),
        }
    }
}

/// The prompt text the model receives for `parts`, text-like parts joined by a blank line.
pub fn prompt_text(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .filter_map(ContentPart::model_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The four permission options a request carries, in this order.
pub fn permission_options() -> Value {
    json!([
        {"option_id": "allow_once", "name": "Allow once", "kind": "allow_once"},
        {"option_id": "allow_always", "name": "Allow always", "kind": "allow_always"},
        {"option_id": "reject_once", "name": "Reject once", "kind": "reject_once"},
        {"option_id": "reject_always", "name": "Reject always", "kind": "reject_always"},
    ])
}

/// A name/value pair (environment variable or HTTP header) of an MCP server definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameValue {
    pub name: String,
    pub value: String,
}

/// An MCP server a session starts and owns: the same members ACP's `session/new` carries.
/// `transport` is `stdio` (`command`, `args`, `env`) or `http` (Streamable HTTP: `url`,
/// `headers`); the legacy `sse` transport is refused by [`McpServerSpec::validate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerSpec {
    pub name: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<NameValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<NameValue>,
}

/// Why an MCP server spec with transport `sse` is refused, wherever a spec is accepted.
pub const MCP_SSE_TRANSPORT_UNSUPPORTED: &str = "the legacy MCP `sse` transport (HTTP+SSE, protocol 2024-11-05) is not supported; use `http` (Streamable HTTP)";

impl McpServerSpec {
    pub fn validate(&self) -> Result<(), UiError> {
        match self.transport.as_str() {
            "sse" => Err(UiError::invalid_request(format!(
                "MCP server '{}': {MCP_SSE_TRANSPORT_UNSUPPORTED}",
                self.name
            ))),
            "stdio" if self.command.as_deref().is_some_and(|c| !c.is_empty()) => Ok(()),
            "http" if self.url.as_deref().is_some_and(|u| !u.is_empty()) => Ok(()),
            "stdio" | "http" => Err(UiError::invalid_request(format!(
                "MCP server '{}' lacks its {}",
                self.name,
                if self.transport == "stdio" {
                    "command"
                } else {
                    "url"
                }
            ))),
            other => Err(UiError::invalid_request(format!(
                "MCP server '{}' has unknown transport '{other}'",
                self.name
            ))),
        }
    }
}

/// What a session starts with (`AgentSessionOptions`, `POST /api/sessions {options}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionOptions {
    /// `auto` (default), `ask` or `readonly`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Working directory tools resolve relative paths against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<McpServerSpec>,
    /// ish-server only: the model, provider settings and workspace tools of a session that has no
    /// `Agent` (read from the server's configured credentials, never from a key in the body).
    /// `serve_http` rejects it with `invalid_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Value>,
}

/// A session config option as `config()` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigOption {
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `enum`, `string` or `bool`.
    pub value_type: String,
    pub value: Value,
    /// Allowed values for an `enum` option.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_values: Vec<Value>,
}

impl ConfigOption {
    /// Check `value` against this option's type and allowed values.
    pub fn validate(&self, value: &Value) -> Result<(), UiError> {
        let ok = match self.value_type.as_str() {
            "bool" => value.is_boolean(),
            "string" => value.is_string(),
            "enum" => self.allowed_values.iter().any(|allowed| allowed == value),
            _ => true,
        };
        if ok {
            Ok(())
        } else {
            Err(UiError::new(
                UiErrorCode::InvalidOptionValue,
                format!("invalid value for option '{}'", self.key),
            )
            .with_details(json!({"key": self.key, "allowed_values": self.allowed_values})))
        }
    }
}

/// A background job as `jobs()` and the job events report it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobInfo {
    pub job_id: String,
    pub pid: i64,
    pub command: String,
    /// Unix milliseconds.
    pub started_at: i64,
    /// `running`, `orphaned` (alive, from an earlier process) or `exited`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// How the job's processes are followed: `subreaper` (Linux supervisor), `session` (macOS supervisor),
    /// `job_object` (Windows supervisor) or `process_group` (no supervisor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracking: Option<String>,
    /// The job's background log, where its output written after its call returned goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

/// The **history view** of a raw event log: the log without the chunks a later `stream_retry`
/// superseded. A `stream_retry {attempt: n}` supersedes the run of `token` / `thought` chunks
/// right before it whose `attempt` is below `n` (chunks of the retried model call). The raw log
/// itself (the **event replay**) keeps them, so its `sequence` has no gaps.
pub fn history_view(events: &[CoreEvent]) -> Vec<CoreEvent> {
    let mut keep = vec![true; events.len()];
    for (index, event) in events.iter().enumerate() {
        if event.kind != kind::STREAM_RETRY {
            continue;
        }
        let attempt = event
            .payload
            .get("attempt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut back = index;
        while back > 0 {
            back -= 1;
            let earlier = &events[back];
            match earlier.kind.as_str() {
                kind::TOKEN | kind::THOUGHT => {
                    let chunk_attempt = earlier
                        .payload
                        .get("attempt")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if chunk_attempt < attempt {
                        keep[back] = false;
                    } else {
                        break;
                    }
                }
                kind::STREAM_RETRY | kind::WARNING | kind::USAGE => continue,
                _ => break,
            }
        }
    }
    events
        .iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(event, _)| event.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reasons_map_to_acp() {
        assert_eq!(StopReason::EndTurn.acp(), Ok("end_turn"));
        assert_eq!(StopReason::EmptyFinal.acp(), Ok("end_turn"));
        assert_eq!(StopReason::LengthError.acp(), Ok("max_tokens"));
        assert_eq!(StopReason::MaxTurns.acp(), Ok("max_turn_requests"));
        assert_eq!(StopReason::Cancelled.acp(), Ok("cancelled"));
        assert_eq!(StopReason::Refusal.acp(), Ok("refusal"));
        assert_eq!(
            StopReason::ContextOverflow.acp(),
            Err(UiErrorCode::ContextOverflow)
        );
        assert_eq!(StopReason::Interrupted.acp(), Err(UiErrorCode::Interrupted));
        for code in UiErrorCode::ALL {
            assert_eq!(UiErrorCode::parse(code.as_str()), Some(code));
        }
    }

    #[test]
    fn error_table_matches_the_plan() {
        let table = [
            (UiErrorCode::SessionNotFound, -32602, 404),
            (UiErrorCode::JobNotFound, -32602, 404),
            (UiErrorCode::JobNotEnded, -32603, 409),
            (UiErrorCode::UnknownOption, -32602, 400),
            (UiErrorCode::InvalidOptionValue, -32602, 400),
            (UiErrorCode::UnknownPermissionOption, -32602, 400),
            (UiErrorCode::InvalidRequest, -32600, 400),
            (UiErrorCode::AuthRequired, -32000, 401),
            (UiErrorCode::ContextOverflow, -32603, 422),
            (UiErrorCode::Interrupted, -32603, 409),
            (UiErrorCode::ModelFailure, -32603, 502),
        ];
        for (code, rpc, http) in table {
            assert_eq!(
                (code.jsonrpc(), code.http_status()),
                (rpc, http),
                "{code:?}"
            );
        }
    }

    #[test]
    fn tool_kinds_and_locations() {
        assert_eq!(ToolKind::of_tool("edit"), ToolKind::Edit);
        assert!(ToolKind::of_tool("grep").is_read_only());
        assert!(!ToolKind::of_tool("bash").is_read_only());
        let locations = tool_locations(&json!({"path": "src/a.rs", "line": 7}));
        assert_eq!(locations, vec![json!({"path": "src/a.rs", "line": 7})]);
    }

    #[test]
    fn resource_parts_reach_the_model_as_text() {
        let parts = vec![
            ContentPart::Text {
                text: "look".into(),
            },
            ContentPart::ResourceLink {
                uri: "file:///a.txt".into(),
                name: "a.txt".into(),
                mime_type: None,
                description: None,
            },
            ContentPart::Resource {
                uri: "file:///b.txt".into(),
                text: Some("body".into()),
                blob: None,
                mime_type: None,
            },
        ];
        let text = prompt_text(&parts);
        assert!(text.contains("file:///a.txt") && text.contains("body"));
    }

    #[test]
    fn history_view_drops_superseded_attempt_chunks_only() {
        let chunk = |seq: u64, attempt: u64, text: &str| CoreEvent {
            event_id: CoreEvent::event_id_for("s", seq),
            session_id: "s".into(),
            sequence: seq,
            kind: kind::TOKEN.into(),
            payload: json!({"text": text, "attempt": attempt}),
            time_ms: 0,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        let retry = |seq: u64, attempt: u64| CoreEvent {
            kind: kind::STREAM_RETRY.into(),
            payload: json!({"attempt": attempt}),
            ..chunk(seq, 0, "")
        };
        let log = vec![
            chunk(1, 1, "a"),
            chunk(2, 1, "b"),
            retry(3, 2),
            chunk(4, 2, "ab!"),
        ];
        let view: Vec<u64> = history_view(&log).iter().map(|e| e.sequence).collect();
        assert_eq!(view, vec![3, 4]);
        // an earlier model call's chunks (a tool call in between) are not superseded
        let tool = CoreEvent {
            kind: kind::TOOL_END.into(),
            ..chunk(3, 0, "")
        };
        let log = vec![
            chunk(1, 1, "x"),
            tool,
            chunk(4, 1, "y"),
            retry(5, 2),
            chunk(6, 2, "y!"),
        ];
        let view: Vec<u64> = history_view(&log).iter().map(|e| e.sequence).collect();
        assert_eq!(view, vec![1, 3, 5, 6]);
    }

    #[test]
    fn config_option_validation() {
        let option = ConfigOption {
            key: "effort".into(),
            name: "Effort".into(),
            description: String::new(),
            value_type: "enum".into(),
            value: json!("low"),
            allowed_values: vec![json!("low"), json!("high")],
        };
        assert!(option.validate(&json!("high")).is_ok());
        assert_eq!(
            option.validate(&json!("max")).unwrap_err().code,
            UiErrorCode::InvalidOptionValue
        );
    }
}

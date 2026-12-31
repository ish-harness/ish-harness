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

mod ops;
mod payloads;
pub use ops::*;
pub use payloads::*;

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
    pub const QUEUE_CHANGED: &str = "queue_changed";
    pub const QUESTION_REQUESTED: &str = "question_requested";
    pub const QUESTION_RESOLVED: &str = "question_resolved";
    pub const PLAN_PRESENTED: &str = "plan_presented";
    pub const PLAN_RESOLVED: &str = "plan_resolved";
    pub const RULES_CHANGED: &str = "rules_changed";
    pub const TRUST_CHANGED: &str = "trust_changed";
    pub const FOLDERS_CHANGED: &str = "folders_changed";
    pub const HOOK_RUN: &str = "hook_run";
    pub const SANDBOX_STATE: &str = "sandbox_state";
    pub const COMPACTION_STARTED: &str = "compaction_started";
    pub const CHECKPOINT_CREATED: &str = "checkpoint_created";
    pub const CHECKPOINT_RESTORED: &str = "checkpoint_restored";
    pub const CHECKPOINTS_CHANGED: &str = "checkpoints_changed";
    pub const FILES_CHANGED: &str = "files_changed";
    pub const SESSION_INFO_CHANGED: &str = "session_info_changed";
    pub const SESSION_FORKED: &str = "session_forked";
    /// A subagent's run ended.
    pub const SUBAGENT: &str = "subagent";

    /// Kinds that can come at any moment, also between two chunks of a reply.
    pub const ASIDE: &[&str] = &[
        USAGE,
        WARNING,
        MODE_CHANGED,
        CONFIG_CHANGED,
        AVAILABLE_COMMANDS,
        BACKGROUND_JOB_STARTED,
        BACKGROUND_JOB_ENDED,
        QUEUE_CHANGED,
        RULES_CHANGED,
        TRUST_CHANGED,
        FOLDERS_CHANGED,
        SANDBOX_STATE,
        SESSION_INFO_CHANGED,
    ];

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
        QUEUE_CHANGED,
        QUESTION_REQUESTED,
        QUESTION_RESOLVED,
        PLAN_PRESENTED,
        PLAN_RESOLVED,
        RULES_CHANGED,
        TRUST_CHANGED,
        FOLDERS_CHANGED,
        HOOK_RUN,
        SANDBOX_STATE,
        COMPACTION_STARTED,
        CHECKPOINT_CREATED,
        CHECKPOINT_RESTORED,
        CHECKPOINTS_CHANGED,
        FILES_CHANGED,
        SESSION_INFO_CHANGED,
        SESSION_FORKED,
        SUBAGENT,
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

/// The stable control and turn error codes: the one table of them.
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
    /// A value in a request that cannot be used, such as an image of a prompt.
    InvalidArgument,
    InvalidRequest,
    AuthRequired,
    ContextOverflow,
    Interrupted,
    ModelFailure,
    /// The operation needs a session with no running turn.
    TurnRunning,
    /// `details.kind` ([`ItemKind`]) names what does not exist, or no longer waits.
    ItemNotFound,
    /// The caller's view is old, or another live host owns the session.
    Conflict,
    /// The feature cannot work here; `details.reason` says why.
    Unavailable,
    /// The server does not allow this to its clients; `details.option` names the option that would.
    Forbidden,
}

impl UiErrorCode {
    pub const ALL: [UiErrorCode; 17] = [
        UiErrorCode::SessionNotFound,
        UiErrorCode::JobNotFound,
        UiErrorCode::JobNotEnded,
        UiErrorCode::UnknownOption,
        UiErrorCode::InvalidOptionValue,
        UiErrorCode::UnknownPermissionOption,
        UiErrorCode::InvalidArgument,
        UiErrorCode::InvalidRequest,
        UiErrorCode::AuthRequired,
        UiErrorCode::ContextOverflow,
        UiErrorCode::Interrupted,
        UiErrorCode::ModelFailure,
        UiErrorCode::TurnRunning,
        UiErrorCode::ItemNotFound,
        UiErrorCode::Conflict,
        UiErrorCode::Unavailable,
        UiErrorCode::Forbidden,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UiErrorCode::SessionNotFound => "session_not_found",
            UiErrorCode::JobNotFound => "job_not_found",
            UiErrorCode::JobNotEnded => "job_not_ended",
            UiErrorCode::UnknownOption => "unknown_option",
            UiErrorCode::InvalidOptionValue => "invalid_option_value",
            UiErrorCode::UnknownPermissionOption => "unknown_permission_option",
            UiErrorCode::InvalidArgument => "invalid_argument",
            UiErrorCode::InvalidRequest => "invalid_request",
            UiErrorCode::AuthRequired => "auth_required",
            UiErrorCode::ContextOverflow => "context_overflow",
            UiErrorCode::Interrupted => "interrupted",
            UiErrorCode::ModelFailure => "model_failure",
            UiErrorCode::TurnRunning => "turn_running",
            UiErrorCode::ItemNotFound => "item_not_found",
            UiErrorCode::Conflict => "conflict",
            UiErrorCode::Unavailable => "unavailable",
            UiErrorCode::Forbidden => "forbidden",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|code| code.as_str() == text)
    }

    /// JSON-RPC error code.
    pub fn jsonrpc(self) -> i64 {
        match self {
            // ACP's "resource not found"
            UiErrorCode::SessionNotFound => -32002,
            UiErrorCode::JobNotFound
            | UiErrorCode::UnknownOption
            | UiErrorCode::InvalidOptionValue
            | UiErrorCode::UnknownPermissionOption
            | UiErrorCode::InvalidArgument
            | UiErrorCode::ItemNotFound => -32602,
            UiErrorCode::InvalidRequest | UiErrorCode::TurnRunning => -32600,
            // of the range for server errors: a client shows -32603 as a crash
            UiErrorCode::Conflict => -32010,
            UiErrorCode::Unavailable => -32011,
            UiErrorCode::Forbidden => -32012,
            UiErrorCode::AuthRequired => -32000,
            UiErrorCode::JobNotEnded
            | UiErrorCode::ContextOverflow
            | UiErrorCode::Interrupted
            | UiErrorCode::ModelFailure => -32603,
        }
    }

    /// HTTP status.
    pub fn http_status(self) -> u16 {
        match self {
            UiErrorCode::SessionNotFound | UiErrorCode::JobNotFound | UiErrorCode::ItemNotFound => {
                404
            }
            UiErrorCode::UnknownOption
            | UiErrorCode::InvalidOptionValue
            | UiErrorCode::UnknownPermissionOption
            | UiErrorCode::InvalidArgument
            | UiErrorCode::InvalidRequest => 400,
            UiErrorCode::AuthRequired => 401,
            UiErrorCode::Forbidden => 403,
            UiErrorCode::ContextOverflow => 422,
            UiErrorCode::JobNotEnded
            | UiErrorCode::Interrupted
            | UiErrorCode::TurnRunning
            | UiErrorCode::Conflict
            | UiErrorCode::Unavailable => 409,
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
/// `readonly` mounts only read-only tools, `plan` those and the tool that presents a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Ask,
    Readonly,
    Plan,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Auto, Mode::Ask, Mode::Readonly, Mode::Plan];

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Ask => "ask",
            Mode::Readonly => "readonly",
            Mode::Plan => "plan",
        }
    }

    /// Whether only tools that change nothing run in this mode.
    pub fn is_read_only(self) -> bool {
        matches!(self, Mode::Readonly | Mode::Plan)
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

/// One piece of prompt content. On the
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

/// A name/value pair (environment variable or HTTP header) of an MCP server definition.
/// `Debug` shows the name alone, as the value is where credentials are; so does every type that
/// holds one ([`McpServerSpec`], [`SessionOptions`]).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameValue {
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for NameValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NameValue")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// An MCP server a session starts and owns: the same members ACP's `session/new` carries.
/// `transport` is `stdio` (`command`, `args`, `env`) or `http` (Streamable HTTP: `url`,
/// `headers`); the legacy `sse` transport is refused by [`McpServerSpec::validate`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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
    /// Seconds each request to the server may take: starting it, listing its tools and every
    /// tool call; at most [`MCP_MAX_TIMEOUT_SECS`]. When absent, starting and listing get 30
    /// seconds and a tool call 300.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
}

/// What stands for a part of a server's definition that is not saved.
pub const MCP_NOT_SAVED: &str = "ish-not-saved";

/// The query that stands for the parts cut from a saved URL.
pub const MCP_URL_CUT: &str = "?ish-not-saved";

/// Where the parts of `url` are: the end of its scheme, the `@` of its user information, the start of its
/// host and the start of its query or fragment.
fn url_parts(url: &str) -> (usize, Option<usize>, usize, usize) {
    let start = url.find("://").map_or(0, |at| at + 3);
    let authority_end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| start + at);
    let user = url[start..authority_end].rfind('@').map(|at| start + at);
    let rest = user.map_or(start, |at| at + 1);
    let tail = url[rest..]
        .find(['?', '#'])
        .map_or(url.len(), |at| rest + at);
    (start, user, rest, tail)
}

/// `url` without its user information, query and fragment: what says which server it is.
pub fn mcp_url_bare(url: &str) -> String {
    let (start, _, rest, tail) = url_parts(url);
    format!("{}{}", &url[..start], &url[rest..tail])
}

/// `url` without its user information, query, fragment and the segments of its path that look like a key,
/// marked with [`MCP_URL_CUT`]: how a server's URL is saved and shown, as each can hold a credential.
/// `None` when it has none of them (an empty query or fragment is none) or is cut already.
pub fn mcp_url_cut(url: &str) -> Option<String> {
    let (start, user, rest, tail) = url_parts(url);
    let behind = url.len() > tail + 1 && url[tail..] != *MCP_URL_CUT;
    let mut keyed = false;
    let path: Vec<&str> = url[rest..tail]
        .split('/')
        .enumerate()
        .map(|(at, segment)| {
            let key = at > 0 && start > 0 && crate::http_wire::looks_like_a_credential(segment);
            keyed |= key;
            if key {
                MCP_NOT_SAVED
            } else {
                segment
            }
        })
        .collect();
    (user.is_some() || behind || keyed)
        .then(|| format!("{}{}{MCP_URL_CUT}", &url[..start], path.join("/")))
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(hex.unwrap_or(bytes[at]));
        at += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The credentials a server's URL holds: its password (a user name only without one), the values of its
/// query and fragment that are named as one or look like one, and the keys in its path.
pub fn mcp_url_secrets(url: &str) -> Vec<String> {
    let (start, user, _, tail) = url_parts(url);
    let mut found = crate::http_wire::url_path_credentials(url);
    if let Some(user) = user {
        let user = &url[start..user];
        found.push(
            user.split_once(':')
                .map_or(user, |(_, password)| password)
                .to_string(),
        );
    }
    for pair in url[tail..].split(['?', '#', '&']) {
        let (name, value) = pair.split_once('=').unwrap_or(("", pair));
        let name = percent_decoded(name).to_ascii_lowercase();
        // a signature or a session's proof goes by these names in a URL
        let named = crate::http_wire::holds_a_credential(&name)
            || matches!(name.as_str(), "key" | "sig" | "signature" | "auth" | "jwt");
        if named || crate::http_wire::looks_like_a_credential(&percent_decoded(value)) {
            found.push(value.to_string());
        }
    }
    let decoded: Vec<String> = found.iter().map(|one| percent_decoded(one)).collect();
    found.extend(decoded);
    found.retain(|one| !one.is_empty() && one != MCP_NOT_SAVED);
    found.sort();
    found.dedup();
    found
}

/// The arguments of a server's command as they are saved and shown, each credential in them as
/// [`MCP_NOT_SAVED`], and those credentials. One is the value of a flag or of a `name=value` or
/// `name: value` that is named as one, a part of a URL, or what looks like a key. The value behind
/// any other name is read as an argument of its own: `--header=Authorization: Bearer <token>`.
pub fn mcp_args_cut(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut shown = Vec::with_capacity(args.len());
    let mut secrets: Vec<String> = Vec::new();
    let mut flagged = false;
    for arg in args {
        let was_flagged = std::mem::replace(
            &mut flagged,
            arg.starts_with('-') && !arg.contains('=') && names_a_credential(arg),
        );
        let part = if was_flagged && !arg.starts_with('-') && named_credential(arg).is_none() {
            cut_value(String::new(), arg, &mut secrets)
        } else {
            cut_argument(arg, MCP_ARG_DEPTH, &mut secrets)
        };
        shown.push(part);
    }
    (shown, secrets)
}

/// How many names in front of a value are read: `--env=NAME=value` has two.
const MCP_ARG_DEPTH: usize = 4;

fn names_a_credential(name: &str) -> bool {
    let name = name.trim_start_matches('-');
    name.eq_ignore_ascii_case("key") || crate::http_wire::holds_a_credential(name)
}

/// `name=` or `name: ` and the value, of an argument whose name says it holds a credential.
fn named_credential(arg: &str) -> Option<(String, &str)> {
    arg.split_once('=')
        .filter(|(name, _)| !name.contains("://") && names_a_credential(name))
        .map(|(name, value)| (format!("{name}="), value))
        .or_else(|| {
            let (name, value) = arg.split_once(':')?;
            (!value.starts_with("//") && names_a_credential(name))
                .then(|| (format!("{name}: "), value.trim_start()))
        })
}

/// `kept` and [`MCP_NOT_SAVED`] in place of `value`, which is added to `secrets`.
fn cut_value(kept: String, value: &str, secrets: &mut Vec<String>) -> String {
    if value.is_empty() || value == MCP_NOT_SAVED {
        return format!("{kept}{value}");
    }
    secrets.push(value.to_string());
    // `Bearer <token>`: the token by itself too.
    if let Some((_, last)) = value.rsplit_once(' ') {
        secrets.push(last.to_string());
    }
    format!("{kept}{MCP_NOT_SAVED}")
}

/// Whether `value`, with no name that says so, is a key by its look. In a path only a known form of key counts.
fn is_a_key(value: &str) -> bool {
    let value = value.trim_end_matches('=');
    if value.contains(['/', '\\']) {
        crate::masking::secret_forms(value).next().is_some()
    } else {
        crate::http_wire::looks_like_a_credential(value)
    }
}

/// `name` and `value` of `name=value`, or of `name: value` as in a header, whatever the name says, and
/// the separator. Of the two forms, the one whose name ends first.
fn name_and_value(arg: &str) -> Option<(&str, char, &str)> {
    let header = |name: &str| {
        let name = name.trim_start_matches('-');
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    let equals = arg
        .split_once('=')
        .filter(|(name, value)| !name.contains("://") && !value.is_empty())
        .map(|(name, value)| (name, '=', value));
    let colon = arg
        .split_once(':')
        .filter(|(name, value)| header(name) && !value.starts_with("//"))
        .map(|(name, value)| (name, ':', value));
    [equals, colon]
        .into_iter()
        .flatten()
        .min_by_key(|(name, _, _)| name.len())
}

/// One argument, or the value behind a name in one, as it is saved and shown.
fn cut_argument(arg: &str, depth: usize, secrets: &mut Vec<String>) -> String {
    if let Some((kept, value)) = named_credential(arg) {
        return cut_value(kept, value, secrets);
    }
    if let (Some(at), Some(cut)) = (arg.find("://"), mcp_url_cut(arg)) {
        // also behind a flag: `--url=https://…`
        let from = arg[..at].rfind('=').map_or(0, |at| at + 1);
        secrets.extend(mcp_url_secrets(&arg[from..]));
        return format!(
            "{}{}",
            &arg[..from],
            mcp_url_cut(&arg[from..]).unwrap_or(cut)
        );
    }
    // The name says nothing: the value is read as an argument of its own, then judged by its look.
    if let (Some((name, separator, rest)), true) = (name_and_value(arg), depth > 0) {
        let value = rest.trim_start();
        let kept = format!("{name}{separator}{}", &rest[..rest.len() - value.len()]);
        let known = secrets.len();
        let read = cut_argument(value, depth - 1, secrets);
        if secrets.len() > known {
            return format!("{kept}{read}");
        }
        // `name: Bearer <token>`: the token says what the value is.
        let token = separator == ':'
            && value
                .rsplit_once(' ')
                .is_some_and(|(_, last)| is_a_key(last));
        if token || (!value.contains("://") && is_a_key(value)) {
            return cut_value(kept, value, secrets);
        }
    }
    // An argument that is a key as a whole; `=` may only pad it.
    if !arg.trim_end_matches('=').contains(['/', '\\', '=']) && is_a_key(arg) {
        return cut_value(String::new(), arg, secrets);
    }
    arg.to_string()
}

impl std::fmt::Debug for McpServerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let url = self
            .url
            .as_deref()
            .map(|url| mcp_url_cut(url).unwrap_or_else(|| url.to_string()));
        f.debug_struct("McpServerSpec")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &mcp_args_cut(&self.args).0)
            .field("env", &self.env)
            .field("url", &url)
            .field("headers", &self.headers)
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// The longest request timeout an MCP server spec may give, in seconds (one day).
pub const MCP_MAX_TIMEOUT_SECS: f64 = 86_400.0;

/// Why an MCP server spec with transport `sse` is refused, wherever a spec is accepted.
pub const MCP_SSE_TRANSPORT_UNSUPPORTED: &str = "the legacy MCP `sse` transport (HTTP+SSE, protocol 2024-11-05) is not supported; use `http` (Streamable HTTP)";

impl McpServerSpec {
    pub fn validate(&self) -> Result<(), UiError> {
        if let Some(timeout) = self.timeout {
            if !(timeout.is_finite() && timeout > 0.0 && timeout <= MCP_MAX_TIMEOUT_SECS) {
                return Err(UiError::invalid_request(format!(
                    "MCP server '{}': timeout must be a number of seconds above 0 and at most \
                     {MCP_MAX_TIMEOUT_SECS}",
                    self.name
                )));
            }
        }
        let marked = self.url.as_deref().is_some_and(|url| {
            url.split('#')
                .next()
                .is_some_and(|url| url.ends_with(MCP_URL_CUT))
        });
        if marked {
            return Err(UiError::invalid_request(format!(
                "MCP server '{}': the url's query stands for parts that were not saved; give the \
                 whole url",
                self.name
            )));
        }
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
    /// `auto` (default), `ask`, `readonly` or `plan`.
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
    #[serde(flatten)]
    pub settings: SettingsChange,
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
    /// What the option is about, for a client that places it: `model` or `thought_level`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// The values of the `effort` option where it is not known which of them the model takes; a session offers only those of
/// its model. The model layer maps a level a model does not take to its nearest.
const EFFORTS: [&str; 9] = [
    "default", "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
];

impl ConfigOption {
    /// The `model` option: one of `models`, or with none given any text.
    pub fn model(description: impl Into<String>, current: &str, models: Vec<Value>) -> Self {
        Self {
            key: "model".into(),
            name: "Model".into(),
            description: description.into(),
            value_type: if models.is_empty() { "string" } else { "enum" }.into(),
            value: json!(current),
            allowed_values: models,
            category: Some("model".into()),
        }
    }

    /// The `effort` option. `default` leaves the model's own. Some APIs take any word, so a
    /// configured `current` that is not among the values is added to them.
    pub fn effort(current: &str) -> Self {
        let mut allowed_values: Vec<Value> = EFFORTS.iter().map(|value| json!(value)).collect();
        if !EFFORTS.contains(&current) {
            allowed_values.push(json!(current));
        }
        Self {
            key: "effort".into(),
            name: "Reasoning effort".into(),
            description: "How much the model reasons before it answers.".into(),
            value_type: "enum".into(),
            value: json!(current),
            allowed_values,
            category: Some("thought_level".into()),
        }
    }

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
            Err(self.refused())
        }
    }

    /// The error of a value this option does not take.
    pub fn refused(&self) -> UiError {
        UiError::new(
            UiErrorCode::InvalidOptionValue,
            format!("invalid value for option '{}'", self.key),
        )
        .with_details(json!({"key": self.key, "allowed_values": self.allowed_values}))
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
/// right before it whose `attempt` is below `n` (chunks of the retried model call), looking only
/// at the events of the same agent: subagents and their parent stream at the same time. The raw log
/// itself (the **event replay**) keeps them, so its `sequence` has no gaps.
pub fn history_view(events: &[CoreEvent]) -> Vec<CoreEvent> {
    let mut view = HistoryView::default();
    for event in events {
        view.push(event.clone());
    }
    view.finish()
}

/// [`history_view`] without the events of the ranges a restore hid: `undone` holds their
/// sequences, as `(first, last)`.
pub fn history_view_visible(events: &[CoreEvent], undone: &[(u64, u64)]) -> Vec<CoreEvent> {
    let mut view = history_view(events);
    view.retain(|event| {
        let hides = |(first, last): &(u64, u64)| (*first..=*last).contains(&event.sequence);
        !undone.iter().any(hides)
    });
    view
}

/// Builds the [`history_view`] of a log from its events in order, a part at a time, so the raw log
/// need not be held whole: beside the view built so far it keeps only the chunks a `stream_retry`
/// could still supersede.
///
/// Each agent (the session's own, and each subagent by the tool call that runs it) streams on its
/// own: a retry supersedes only the chunks of the agent that retried.
#[derive(Default)]
pub struct HistoryView {
    view: Vec<CoreEvent>,
    /// The events since the oldest run still open began, and whether each is kept.
    run: Vec<(CoreEvent, bool)>,
    /// Where in `run` each agent's open run begins: the events since its last one a
    /// `stream_retry` does not look past.
    open: std::collections::HashMap<Option<String>, usize>,
}

impl HistoryView {
    pub fn push(&mut self, event: CoreEvent) {
        let agent = event.parent_tool_call_id.clone();
        match event.kind.as_str() {
            kind::TOKEN | kind::THOUGHT | kind::WARNING | kind::USAGE => {
                self.open.entry(agent).or_insert(self.run.len());
            }
            kind::STREAM_RETRY => {
                let attempt = Self::attempt(&event);
                let from = *self.open.entry(agent).or_insert(self.run.len());
                for (earlier, keep) in self.run[from..].iter_mut().rev() {
                    if earlier.parent_tool_call_id != event.parent_tool_call_id {
                        continue;
                    }
                    if matches!(earlier.kind.as_str(), kind::TOKEN | kind::THOUGHT) {
                        if Self::attempt(earlier) < attempt {
                            *keep = false;
                        } else {
                            break;
                        }
                    }
                }
            }
            aside if kind::ASIDE.contains(&aside) => {}
            other => {
                self.open.remove(&agent);
                // a subagent says nothing more once its call ended, and nobody after the turn did
                if other == kind::TOOL_END {
                    let ran = event.payload.get("id").and_then(Value::as_str);
                    if let Some(ran) = ran {
                        self.open.remove(&Some(ran.to_string()));
                    }
                } else if other == kind::TURN_END {
                    self.open.clear();
                }
            }
        }
        self.run.push((event, true));
        self.flush();
    }

    fn attempt(event: &CoreEvent) -> u64 {
        event
            .payload
            .get("attempt")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    /// Move to the view what lies before every open run: no retry can change it.
    fn flush(&mut self) {
        let settled = self.open.values().copied().min().unwrap_or(self.run.len());
        self.view.extend(
            self.run
                .drain(..settled)
                .filter(|(_, keep)| *keep)
                .map(|(event, _)| event),
        );
        for start in self.open.values_mut() {
            *start -= settled;
        }
    }

    /// The part of the view that no later event can change, taken out: the caller holds it from
    /// now on and the builder keeps only what a `stream_retry` could still supersede.
    pub fn take_settled(&mut self) -> Vec<CoreEvent> {
        std::mem::take(&mut self.view)
    }

    /// The sequence of the oldest event a later `stream_retry` could still supersede chunks from.
    pub fn oldest_open(&self) -> Option<u64> {
        self.run.first().map(|(event, _)| event.sequence)
    }

    /// The view of everything pushed (and not yet taken).
    pub fn finish(mut self) -> Vec<CoreEvent> {
        self.open.clear();
        self.flush();
        self.view
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_credential_behind_a_name_in_an_argument_is_cut_and_masked() {
        // Made up: none has the whole form of a real key.
        const TOKEN: &str = "made-up-token";
        const KEY: &str = "EXAMPLEONLY0000000000";
        const GITHUB: &str = "ghp_EXAMPLEONLY0000000000";
        const AWS: &str = "AKIAIOSFODNN7EXAMPLE";
        let cut = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            mcp_args_cut(&args)
        };
        for (arg, shown, secret) in [
            (
                format!("--header=Authorization: Bearer {TOKEN}"),
                "--header=Authorization: ish-not-saved",
                TOKEN,
            ),
            (
                format!("--header=Authorization=Bearer {TOKEN}"),
                "--header=Authorization=ish-not-saved",
                TOKEN,
            ),
            (
                format!("-H=Authorization: Bearer {TOKEN}"),
                "-H=Authorization: ish-not-saved",
                TOKEN,
            ),
            (
                format!("--header=X-Custom-Auth: {KEY}"),
                "--header=X-Custom-Auth: ish-not-saved",
                KEY,
            ),
            (
                format!("X-Custom-Auth: Bearer {KEY}"),
                "X-Custom-Auth: ish-not-saved",
                KEY,
            ),
            (
                format!("--env=API_TOKEN={TOKEN}"),
                "--env=API_TOKEN=ish-not-saved",
                TOKEN,
            ),
            (
                format!("--env=GH_PAT={GITHUB}"),
                "--env=GH_PAT=ish-not-saved",
                GITHUB,
            ),
            (format!("GH_PAT={GITHUB}"), "GH_PAT=ish-not-saved", GITHUB),
            (
                format!("--github-pat={GITHUB}"),
                "--github-pat=ish-not-saved",
                GITHUB,
            ),
            (
                format!("--access-key={AWS}"),
                "--access-key=ish-not-saved",
                AWS,
            ),
            (format!("{KEY}=="), "ish-not-saved", KEY),
            (
                format!("--url=https://host.example/mcp?token={TOKEN}"),
                "--url=https://host.example/mcp?ish-not-saved",
                TOKEN,
            ),
            (
                format!("--header=Referer: https://host.example/?token={TOKEN}"),
                "--header=Referer: https://host.example/?ish-not-saved",
                TOKEN,
            ),
        ] {
            let (saved, secrets) = cut(&[&arg]);
            assert_eq!(saved, [shown], "{arg}");
            assert!(
                secrets.iter().any(|one| one.starts_with(secret)),
                "{arg}: {secrets:?}"
            );
            // What was saved is read again as it is.
            assert_eq!(cut(&[shown]).0, [shown]);
        }
        let (saved, secrets) = cut(&["--header", &format!("X-Custom-Auth: {KEY}")]);
        assert_eq!(saved, ["--header", "X-Custom-Auth: ish-not-saved"]);
        assert_eq!(secrets, [KEY]);
        let (saved, secrets) = cut(&["--header", &format!("Authorization: Bearer {TOKEN}")]);
        assert_eq!(saved, ["--header", "Authorization: ish-not-saved"]);
        assert!(secrets.iter().any(|one| one == TOKEN), "{secrets:?}");

        let harmless = [
            "--port=8080",
            "--header=Accept: application/json",
            "-H=Content-Type: text/plain",
            "--env=LOG_LEVEL=debug",
            "--dir=/home/someone/checkpoint-0123456789abcdef01",
            "--url=https://host.example/mcp",
            "--token-file=/run/secrets/token",
            "--name=my server",
            "localhost:8080",
            "node:20-alpine",
            "ghcr.io/owner/image@sha256:0123456789abcdef0123456789abcdef",
            r"C:\work\data",
        ];
        let (saved, secrets) = cut(&harmless);
        assert_eq!(saved, harmless);
        assert!(secrets.is_empty(), "{secrets:?}");
    }

    #[test]
    fn a_value_of_a_url_is_a_secret_by_its_name_or_its_look() {
        for plain in [
            "https://host/mcp?api-version=2025-03-26",
            "https://host/mcp?project=frontend#section=overview",
        ] {
            assert_eq!(
                super::mcp_url_secrets(plain),
                Vec::<String>::new(),
                "{plain}"
            );
        }
        let keyed = "https://host/mcp?key=k1&sig=s%2Fg2&access_token=t3&v=9f8a7b6c5d4e3f2a1b0c9d8e";
        let found = super::mcp_url_secrets(keyed);
        for one in ["k1", "s%2Fg2", "s/g2", "t3", "9f8a7b6c5d4e3f2a1b0c9d8e"] {
            assert!(found.iter().any(|held| held == one), "{one}: {found:?}");
        }
    }

    use super::*;

    #[test]
    fn every_part_of_a_server_url_that_can_hold_a_credential_is_cut_from_what_is_saved() {
        let cut = mcp_url_cut("https://host.example/mcp#tok-93ab").unwrap();
        assert!(!cut.contains("tok-93ab"), "{cut}");
        let cut = mcp_url_cut("https://host.example/s/9f8a7b6c5d4e3f2a1b0c9d8e/mcp").unwrap();
        assert!(!cut.contains("9f8a7b6c"), "{cut}");
        assert!(cut.starts_with("https://host.example/s/"), "{cut}");
        for plain in [
            "https://host.example/mcp",
            "https://host.example/my-server-v2-production/sse",
        ] {
            assert_eq!(mcp_url_cut(plain), None, "{plain}");
        }
    }

    #[test]
    fn debug_output_of_a_server_definition_shows_the_names_of_env_and_headers_alone() {
        let spec = McpServerSpec {
            name: "docs".into(),
            transport: "stdio".into(),
            command: Some("docs-server".into()),
            args: Vec::new(),
            env: vec![NameValue {
                name: "DOCS_TOKEN".into(),
                value: "env-4f9a61c07d2e".into(),
            }],
            url: None,
            headers: vec![NameValue {
                name: "Authorization".into(),
                value: "Bearer 9c2e77aa01".into(),
            }],
            timeout: None,
        };
        let options = SessionOptions {
            mcp_servers: vec![spec.clone()],
            ..Default::default()
        };
        for shown in [
            format!("{spec:?}"),
            format!("{spec:#?}"),
            format!("{options:?}"),
        ] {
            assert!(shown.contains("DOCS_TOKEN"), "{shown}");
            assert!(shown.contains("Authorization"), "{shown}");
            assert!(!shown.contains("4f9a61c07d2e"), "{shown}");
            assert!(!shown.contains("9c2e77aa01"), "{shown}");
        }
    }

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
            (UiErrorCode::SessionNotFound, -32002, 404),
            (UiErrorCode::JobNotFound, -32602, 404),
            (UiErrorCode::JobNotEnded, -32603, 409),
            (UiErrorCode::UnknownOption, -32602, 400),
            (UiErrorCode::InvalidOptionValue, -32602, 400),
            (UiErrorCode::UnknownPermissionOption, -32602, 400),
            (UiErrorCode::InvalidArgument, -32602, 400),
            (UiErrorCode::InvalidRequest, -32600, 400),
            (UiErrorCode::AuthRequired, -32000, 401),
            (UiErrorCode::ContextOverflow, -32603, 422),
            (UiErrorCode::Interrupted, -32603, 409),
            (UiErrorCode::ModelFailure, -32603, 502),
            (UiErrorCode::TurnRunning, -32600, 409),
            (UiErrorCode::ItemNotFound, -32602, 404),
            (UiErrorCode::Conflict, -32010, 409),
            (UiErrorCode::Unavailable, -32011, 409),
            (UiErrorCode::Forbidden, -32012, 403),
        ];
        assert_eq!(table.len(), UiErrorCode::ALL.len());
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
    fn a_retry_supersedes_only_the_chunks_of_the_agent_that_retried() {
        let event = |sequence: u64, kind: &str, parent: Option<&str>, attempt: u64| CoreEvent {
            event_id: CoreEvent::event_id_for("s", sequence),
            session_id: "s".into(),
            sequence,
            kind: kind.into(),
            payload: json!({"text": "x", "attempt": attempt}),
            time_ms: 0,
            parent_tool_call_id: parent.map(str::to_string),
            child_sequence: None,
        };
        // the parent and two subagents stream at once; subagent "a" retries, then the parent
        let log = vec![
            event(1, kind::TOKEN, None, 1),
            event(2, kind::TOKEN, Some("a"), 1),
            event(3, kind::TOKEN, Some("b"), 1),
            event(4, kind::STREAM_RETRY, Some("a"), 2),
            event(5, kind::TOKEN, Some("a"), 2),
            event(6, kind::STREAM_RETRY, None, 2),
        ];
        let view: Vec<u64> = history_view(&log).iter().map(|e| e.sequence).collect();
        assert_eq!(view, vec![3, 4, 5, 6]);
        // the same read a page at a time, and with the parent running a tool while "a" streams
        let tool = |sequence: u64, kind: &str| CoreEvent {
            payload: json!({"id": "c1"}),
            ..event(sequence, kind, None, 1)
        };
        let interleaved = vec![
            event(1, kind::TOKEN, Some("a"), 1),
            tool(2, kind::TOOL_START),
            event(3, kind::STREAM_RETRY, Some("a"), 2),
            event(4, kind::TOKEN, Some("a"), 2),
            tool(5, kind::TOOL_END),
        ];
        for (log, expected) in [(log, vec![3, 4, 5, 6]), (interleaved, vec![2, 3, 4, 5])] {
            let mut view = HistoryView::default();
            let mut paged = Vec::new();
            for event in &log {
                view.push(event.clone());
                paged.extend(view.take_settled());
            }
            paged.extend(view.finish());
            let paged: Vec<u64> = paged.iter().map(|e| e.sequence).collect();
            assert_eq!(paged, expected);
        }
    }

    /// A message queued or a job ended while a reply streams does not keep the chunks of a retried
    /// call in the view.
    #[test]
    fn an_event_from_elsewhere_between_two_chunks_does_not_end_the_run() {
        let event = |sequence: u64, kind: &str, attempt: u64| CoreEvent {
            event_id: CoreEvent::event_id_for("s", sequence),
            session_id: "s".into(),
            sequence,
            kind: kind.into(),
            payload: json!({"text": "x", "attempt": attempt}),
            time_ms: 0,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        for aside in kind::ASIDE {
            let log = [
                event(1, kind::TOKEN, 1),
                event(2, aside, 0),
                event(3, kind::TOKEN, 1),
                event(4, kind::STREAM_RETRY, 2),
            ];
            let view: Vec<u64> = history_view(&log).iter().map(|e| e.sequence).collect();
            assert_eq!(view, vec![2, 4], "{aside}");
        }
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
            category: None,
        };
        assert!(option.validate(&json!("high")).is_ok());
        assert_eq!(
            option.validate(&json!("max")).unwrap_err().code,
            UiErrorCode::InvalidOptionValue
        );
    }

    /// A URL that carries the mark of a cut one would be saved as it is and refused at every
    /// load, so it is refused at once; `Debug` shows a URL without what saving would cut.
    #[test]
    fn a_spec_refuses_the_mark_of_a_cut_url_and_debug_shows_no_credential_of_one() {
        let spec = |url: &str| McpServerSpec {
            name: "s".into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some(url.into()),
            headers: Vec::new(),
            timeout: None,
        };
        let refused = spec("https://host.example/mcp?ish-not-saved").validate();
        assert!(refused.is_err());
        let shown = format!(
            "{:?}",
            spec("https://me:pw-7d1e@host.example/mcp?key=q-93ab")
        );
        assert!(shown.contains("host.example/mcp"), "{shown}");
        assert!(
            !shown.contains("pw-7d1e") && !shown.contains("q-93ab"),
            "{shown}"
        );
    }
}

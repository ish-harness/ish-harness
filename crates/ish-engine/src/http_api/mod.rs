//! The session API over HTTP, transport-neutral: F's routes as a function from a parsed request to
//! a JSON reply or an SSE stream. No sockets and no HTTP library here; `serve_http` (ish-core) and
//! ish-server each put their own listener in front of [`SessionApi::handle`].
//!
//! Errors use F's table: a failure before a stream opens is JSON `{code, error, details?}` with the
//! status of [`UiErrorCode::http_status`]; a failure after the stream opened (a model failure, a
//! context overflow, an interrupted turn) is already an `error` core event followed by `turn_end`
//! inside the stream, never an HTTP status.
//!
//! [`guard_request`] is the browser guard a listener runs on each request head before reading the
//! body (Host on a loopback bind, Origin, and a JSON `Content-Type` on a body).

use crate::session::SessionHost;
use crate::sse::SseStream;
use ish_data_plane::events::{history_view, ContentPart, McpServerSpec, SessionOptions, UiError};
use serde_json::{json, Map, Value};

mod guard;
#[cfg(test)]
mod tests;

pub use guard::{guard_request, GuardRefusal};

/// A parsed HTTP request.
#[derive(Debug, Clone, Default)]
pub struct ApiRequest {
    pub method: String,
    /// The path without the query string.
    pub path: String,
    pub query: Option<String>,
    /// Header names lowercased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ApiRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// What the API answers.
pub enum ApiReply {
    Json {
        status: u16,
        body: Value,
    },
    Sse(SseStream),
    /// The path is not a session route: the caller keeps routing.
    NotMine,
}

impl std::fmt::Debug for ApiReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiReply::Json { status, body } => f
                .debug_struct("Json")
                .field("status", status)
                .field("body", body)
                .finish(),
            ApiReply::Sse(_) => f.write_str("Sse(..)"),
            ApiReply::NotMine => f.write_str("NotMine"),
        }
    }
}

/// What differs between the two servers that mount the API.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiPolicy {
    /// ish-server: session options may carry `agent` (model, provider, workspace tools).
    /// `serve_http`: the member is rejected with `invalid_request`.
    pub allow_agent_options: bool,
    /// ish-server only: `GET /api/sessions`, `GET /api/sessions/{id}`,
    /// `POST /api/sessions/{id}/fork`, on the same store.
    pub legacy_session_routes: bool,
}

#[derive(Clone)]
pub struct SessionApi {
    host: SessionHost,
    policy: ApiPolicy,
}

fn json_reply(status: u16, body: Value) -> ApiReply {
    ApiReply::Json { status, body }
}

fn ok(body: Value) -> ApiReply {
    json_reply(200, body)
}

fn error_reply(error: UiError) -> ApiReply {
    json_reply(error.code.http_status(), error.to_body())
}

fn bad(message: impl Into<String>) -> UiError {
    UiError::invalid_request(message)
}

fn not_found_route(message: impl Into<String>) -> ApiReply {
    json_reply(404, bad(message).to_body())
}

fn wrong_method(method: &str, path: &str) -> ApiReply {
    json_reply(
        405,
        bad(format!("method {method} is not allowed on {path}")).to_body(),
    )
}

/// Percent-decode one path segment or query component (`plus_is_space` for query values).
fn percent_decode(text: &str, plus_is_space: bool) -> Result<String, UiError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = bytes
                    .get(index + 1..index + 3)
                    .and_then(|pair| std::str::from_utf8(pair).ok())
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or_else(|| bad("malformed percent-encoding"))?;
                out.push(hex);
                index += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| bad("percent-encoding is not valid UTF-8"))
}

fn query_param(query: Option<&str>, name: &str) -> Result<Option<String>, UiError> {
    let Some(query) = query else { return Ok(None) };
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key, true)? == name {
            return Ok(Some(percent_decode(value, true)?));
        }
    }
    Ok(None)
}

/// A JSON object body with only `allowed` members. An empty body is `{}` when `optional`.
fn object_body(
    request: &ApiRequest,
    allowed: &[&str],
    optional: bool,
) -> Result<Map<String, Value>, UiError> {
    if request.body.iter().all(u8::is_ascii_whitespace) {
        return if optional {
            Ok(Map::new())
        } else {
            Err(bad("a JSON object body is required"))
        };
    }
    let value: Value = serde_json::from_slice(&request.body)
        .map_err(|error| bad(format!("request body is not valid JSON: {error}")))?;
    let Value::Object(map) = value else {
        return Err(bad("request body must be a JSON object"));
    };
    if let Some(unknown) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(bad(format!("unknown member '{unknown}'")));
    }
    Ok(map)
}

fn string_member(map: &Map<String, Value>, key: &str) -> Result<String, UiError> {
    match map.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(bad(format!("'{key}' must be a string"))),
        None => Err(bad(format!("'{key}' is required"))),
    }
}

fn mcp_servers_member(map: &Map<String, Value>) -> Result<Option<Vec<McpServerSpec>>, UiError> {
    match map.get("mcp_servers") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| {
                bad(format!(
                    "'mcp_servers' is not a list of server specs: {error}"
                ))
            }),
    }
}

/// The percent-decoded segments after `/api/sessions`; `None` for an empty segment (no route).
fn route_segments(rest: &str) -> Result<Option<Vec<String>>, UiError> {
    let mut segments = Vec::new();
    if !rest.is_empty() {
        if !rest.starts_with('/') {
            return Ok(None);
        }
        for raw in rest[1..].split('/') {
            if raw.is_empty() {
                return Ok(None);
            }
            segments.push(percent_decode(raw, false)?);
        }
    }
    Ok(Some(segments))
}

impl SessionApi {
    pub fn new(host: SessionHost, policy: ApiPolicy) -> Self {
        Self { host, policy }
    }

    pub fn host(&self) -> &SessionHost {
        &self.host
    }

    pub fn policy(&self) -> ApiPolicy {
        self.policy
    }

    /// Answer one request. A path outside `/api/sessions` is [`ApiReply::NotMine`].
    pub async fn handle(&self, request: ApiRequest) -> ApiReply {
        let Some(rest) = request.path.strip_prefix("/api/sessions") else {
            return ApiReply::NotMine;
        };
        if !rest.is_empty() && !rest.starts_with('/') {
            return ApiReply::NotMine;
        }
        match self.route(&request, rest).await {
            Ok(reply) => reply,
            Err(error) => error_reply(error),
        }
    }

    /// Whether `request` would open an event stream (`GET …/events`, `POST …/prompt`): decided
    /// with the same path decoding as routing, so a listener can reserve a stream slot before the
    /// request runs, whatever spelling of the path reached it.
    pub fn opens_stream(&self, request: &ApiRequest) -> bool {
        let Some(rest) = request.path.strip_prefix("/api/sessions") else {
            return false;
        };
        let Ok(Some(segments)) = route_segments(rest) else {
            return false;
        };
        let parts: Vec<&str> = segments.iter().map(String::as_str).collect();
        matches!(
            (parts.as_slice(), request.method.as_str()),
            ([_, "events"], "GET") | ([_, "prompt"], "POST")
        )
    }

    async fn route(&self, request: &ApiRequest, rest: &str) -> Result<ApiReply, UiError> {
        let Some(segments) = route_segments(rest)? else {
            return Ok(not_found_route(format!("no route {}", request.path)));
        };
        let method = request.method.as_str();
        let legacy = self.policy.legacy_session_routes;
        let parts: Vec<&str> = segments.iter().map(String::as_str).collect();
        match (parts.as_slice(), method) {
            ([], "POST") => self.create(request).await,
            ([], "GET") if legacy => self.list(),
            ([], _) => Ok(wrong_method(method, &request.path)),

            ([id], "DELETE") => self.close(id).await,
            ([id], "GET") if legacy => self.show(id),
            ([_], _) => Ok(wrong_method(method, &request.path)),

            ([id, "prompt"], "POST") => self.prompt(id, request).await,
            ([id, "load"], "POST") => self.load(id, request).await,
            ([id, "events"], "GET") => self.events(id, request),
            ([id, "cancel"], "POST") => {
                self.host.session(id)?.cancel();
                Ok(ok(json!({})))
            }
            ([id, "permissions", request_id], "POST") => self.permission(id, request_id, request),
            ([id, "mode"], "PUT") => self.set_mode(id, request),
            ([id, "config"], "GET") => {
                let options = self.host.session(id)?.config();
                Ok(ok(json!({ "options": options })))
            }
            ([id, "config"], "PATCH") => self.set_config(id, request),
            ([id, "jobs"], "GET") => {
                let jobs = self.host.session(id)?.jobs();
                Ok(ok(json!({ "jobs": jobs })))
            }
            ([id, "jobs", job_id], "DELETE") => {
                let end = self.host.session(id)?.end_job(job_id)?;
                Ok(ok(json!({
                    "job_id": end.job_id,
                    "exit_code": end.exit_code,
                    "signal": end.signal,
                })))
            }
            ([id, "fork"], "POST") if legacy => {
                let new_id = self.host.fork_session(id)?;
                Ok(ok(json!({ "session_id": new_id })))
            }

            ([_, "prompt" | "load" | "cancel" | "mode" | "config" | "jobs"], _)
            | ([_, "events"], _)
            | ([_, "permissions", _], _)
            | ([_, "jobs", _], _) => Ok(wrong_method(method, &request.path)),
            ([_, "fork"], _) if legacy => Ok(wrong_method(method, &request.path)),
            _ => Ok(not_found_route(format!("no route {}", request.path))),
        }
    }

    async fn create(&self, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let body = object_body(request, &["options"], true)?;
        let options = match body.get("options") {
            None | Some(Value::Null) => SessionOptions::default(),
            Some(Value::Object(map)) => {
                const MEMBERS: [&str; 4] = ["mode", "cwd", "mcp_servers", "agent"];
                if let Some(unknown) = map.keys().find(|key| !MEMBERS.contains(&key.as_str())) {
                    return Err(bad(format!("unknown session option '{unknown}'")));
                }
                if !self.policy.allow_agent_options
                    && map.get("agent").is_some_and(|agent| !agent.is_null())
                {
                    return Err(bad(
                        "the 'agent' option is not accepted by this server (it is ish-server's \
                         model, provider and workspace-tool configuration)",
                    ));
                }
                serde_json::from_value(Value::Object(map.clone()))
                    .map_err(|error| bad(format!("invalid session options: {error}")))?
            }
            Some(_) => return Err(bad("'options' must be an object")),
        };
        let session = self.host.start_session(options).await?;
        Ok(ok(json!({ "session_id": session.id() })))
    }

    async fn prompt(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, &["text", "parts"], false)?;
        let parts: Vec<ContentPart> = match (body.get("text"), body.get("parts")) {
            (Some(Value::String(text)), None) => vec![ContentPart::Text { text: text.clone() }],
            (None, Some(parts)) => serde_json::from_value(parts.clone())
                .map_err(|error| bad(format!("'parts' is not a list of content parts: {error}")))?,
            (Some(_), Some(_)) => return Err(bad("send 'text' or 'parts', not both")),
            (Some(_), None) => return Err(bad("'text' must be a string")),
            (None, None) => return Err(bad("send 'text' or 'parts'")),
        };
        let turn = session.prompt(parts).await?;
        Ok(ApiReply::Sse(SseStream::from_turn(turn)))
    }

    async fn load(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let body = object_body(request, &["mcp_servers"], true)?;
        let servers = mcp_servers_member(&body)?;
        let loaded = self.host.load_session(id, servers).await?;
        Ok(ok(json!({
            "session_id": loaded.session.id(),
            "last_sequence": loaded.last_sequence,
        })))
    }

    fn events(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let after = match request.header("last-event-id") {
            Some(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
            _ => query_param(request.query.as_deref(), "after")?,
        };
        let after = match after {
            None => None,
            Some(text) => Some(text.parse::<u64>().map_err(|_| {
                bad(format!(
                    "'{text}' is not an event sequence (Last-Event-ID or after=)"
                ))
            })?),
        };
        match self.host.session(id) {
            Ok(session) => Ok(ApiReply::Sse(SseStream::from_cursor(session.events(after)))),
            Err(_) => {
                // not live in this process: the stored log, then the end of the stream
                let events = self.host.stored_events(id, after.unwrap_or(0))?;
                Ok(ApiReply::Sse(SseStream::from_events(events)))
            }
        }
    }

    fn permission(
        &self,
        id: &str,
        request_id: &str,
        request: &ApiRequest,
    ) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, &["option_id"], false)?;
        let option_id = string_member(&body, "option_id")?;
        session.answer_permission(request_id, &option_id)?;
        Ok(ok(json!({})))
    }

    fn set_mode(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, &["mode"], false)?;
        let mode = string_member(&body, "mode")?;
        session.set_mode(&mode)?;
        Ok(ok(json!({ "mode": session.mode().as_str() })))
    }

    fn set_config(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, &["key", "value"], false)?;
        let key = string_member(&body, "key")?;
        let value = body
            .get("value")
            .cloned()
            .ok_or_else(|| bad("'value' is required"))?;
        let option = session.set_config(&key, value)?;
        Ok(ok(json!({ "option": option })))
    }

    async fn close(&self, id: &str) -> Result<ApiReply, UiError> {
        self.host.close_session(id).await?;
        Ok(ok(json!({})))
    }

    fn list(&self) -> Result<ApiReply, UiError> {
        let sessions = self.host.list_sessions()?;
        Ok(ok(json!({ "sessions": sessions })))
    }

    fn show(&self, id: &str) -> Result<ApiReply, UiError> {
        let summary = self.host.summary(id)?;
        let events = history_view(&self.host.stored_events(id, 0)?);
        let mut body = serde_json::to_value(&summary).unwrap_or(Value::Null);
        body["events"] = json!(events);
        Ok(ok(body))
    }
}

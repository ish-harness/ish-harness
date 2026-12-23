use parking_lot::RwLock;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use uuid::Uuid;

mod artifact_io;
pub use artifact_io::{
    context_check_storage_path, context_check_storage_path_optional, context_create_storage_dir,
    context_read_file, context_write_file, offload_large_output,
};

mod async_jobs;
pub use async_jobs::{AsyncJobStore, AsyncJobStoreError};

mod evaluation;
pub use evaluation::{
    aggregate_eval_results, evaluate_case_assertions, evaluate_case_execution_failure,
    evaluate_case_result, evaluate_case_suite, evaluate_expected_tool_calls,
    normalize_integral_numbers, validate_eval_cases, ExpectedToolCall,
};

/// Generate an opaque identifier in the shared format used by all language bindings.
pub fn new_id(prefix: &str, hex_chars: usize) -> String {
    let value = Uuid::new_v4().simple().to_string();
    format!("{}{}", prefix, &value[..hex_chars.min(value.len())])
}

/// Stable evaluation case identifier for cases without an explicit ID.
pub fn evaluation_case_id(input: &str) -> String {
    format!(
        "case_{}",
        &crate::crypto::hash_sha256(input.as_bytes())[..8]
    )
}

/// Default maximum number of A2A messages retained by an in-memory log.
pub const DEFAULT_A2A_MESSAGE_LOG_CAPACITY: usize = 4096;
/// Default serialized-byte budget for an in-memory A2A message log.
pub const DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES: usize = 64 * 1024 * 1024;

struct LoggedA2AMessage {
    value: Value,
    serialized_bytes: usize,
}

#[derive(Default)]
struct A2AMessageState {
    messages: VecDeque<LoggedA2AMessage>,
    retained_bytes: usize,
    endpoints: HashSet<String>,
}

#[derive(Clone)]
pub struct A2AMessageLog {
    state: Arc<RwLock<A2AMessageState>>,
    max_messages: usize,
    max_bytes: usize,
}

impl A2AMessageLog {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_A2A_MESSAGE_LOG_CAPACITY,
            DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES,
        )
    }

    /// Construct an in-memory log with explicit count and serialized-byte
    /// retention limits. A zero limit disables retention for that dimension.
    pub fn with_limits(max_messages: usize, max_bytes: usize) -> Self {
        Self {
            state: Arc::new(RwLock::new(A2AMessageState::default())),
            max_messages,
            max_bytes,
        }
    }

    pub fn max_messages(&self) -> usize {
        self.max_messages
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn retained_bytes(&self) -> usize {
        self.state.read().retained_bytes
    }

    /// Register a host callback name with the Rust router. The callback itself
    /// remains in the SDK; Rust owns endpoint validation and routing metadata.
    pub fn register_endpoint(&self, name: &str) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("A2A endpoint name must not be blank".to_string());
        }
        self.state.write().endpoints.insert(name.to_string());
        Ok(())
    }

    /// Remove endpoint metadata while leaving already-retained history intact.
    pub fn unregister_endpoint(&self, name: &str) -> bool {
        self.state.write().endpoints.remove(name)
    }

    /// Decide whether a message may be dispatched and retain it atomically.
    /// Stable status/error text comes from Rust; host SDKs only invoke the
    /// callback associated with the returned recipient.
    pub fn prepare_route(&self, message: Value) -> Value {
        let recipient = message
            .get("recipient")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut state = self.state.write();
        if !state.endpoints.contains(recipient) {
            return json!({
                "status": "unknown_recipient",
                "error": format!("A2A Router: Recipient agent '{recipient}' not found."),
            });
        }
        if !self.try_append_locked(&mut state, message) {
            return json!({
                "status": "history_full",
                "error": "A2A message history is full; increase the configured message/byte limits.",
            });
        }
        json!({"status": "dispatched"})
    }

    pub fn create_message(
        &self,
        sender: &str,
        recipient: &str,
        action: &str,
        payload: Value,
        correlation_id: Option<&str>,
    ) -> Value {
        let correlation_id = correlation_id.map(|id| {
            if id.is_empty() {
                format!("corr_{}", Uuid::new_v4().simple())
            } else {
                id.to_string()
            }
        });
        json!({
            "sender": sender,
            "recipient": recipient,
            "action": action,
            "payload": payload,
            "message_id": format!("msg_{}", &Uuid::new_v4().simple().to_string()[..8]),
            "correlation_id": correlation_id,
            "timestamp": now_seconds(),
        })
    }

    pub fn append(&self, message: Value) {
        let _ = self.try_append(message);
    }

    /// Append a message, evicting oldest entries to stay within both limits.
    /// Returns `false` when retention is disabled or one message exceeds the
    /// configured byte budget; oversized messages are not retained.
    pub fn try_append(&self, message: Value) -> bool {
        if self.max_messages == 0 || self.max_bytes == 0 {
            return false;
        }
        let Ok(serialized) = serde_json::to_vec(&message) else {
            return false;
        };
        let serialized_bytes = serialized.len();
        if serialized_bytes > self.max_bytes {
            return false;
        }

        let mut state = self.state.write();
        self.append_locked(&mut state, message, serialized_bytes);
        true
    }

    fn try_append_locked(&self, state: &mut A2AMessageState, message: Value) -> bool {
        let Ok(serialized) = serde_json::to_vec(&message) else {
            return false;
        };
        let serialized_bytes = serialized.len();
        if self.max_messages == 0 || self.max_bytes == 0 || serialized_bytes > self.max_bytes {
            return false;
        }
        self.append_locked(state, message, serialized_bytes);
        true
    }

    fn append_locked(&self, state: &mut A2AMessageState, message: Value, serialized_bytes: usize) {
        while state.messages.len() >= self.max_messages
            || state.retained_bytes > self.max_bytes.saturating_sub(serialized_bytes)
        {
            let Some(evicted) = state.messages.pop_front() else {
                break;
            };
            state.retained_bytes = state
                .retained_bytes
                .saturating_sub(evicted.serialized_bytes);
        }
        state.retained_bytes = state.retained_bytes.saturating_add(serialized_bytes);
        state.messages.push_back(LoggedA2AMessage {
            value: message,
            serialized_bytes,
        });
    }

    pub fn history(&self, correlation_id: Option<&str>) -> Vec<Value> {
        self.history_limited(correlation_id, self.max_messages)
    }

    /// Return at most the newest `limit` matching messages, in the same
    /// oldest-to-newest order as `history`. Only selected messages are cloned.
    pub fn history_limited(&self, correlation_id: Option<&str>, limit: usize) -> Vec<Value> {
        if limit == 0 {
            return Vec::new();
        }
        let state = self.state.read();
        let mut messages: Vec<_> = state
            .messages
            .iter()
            .rev()
            .filter(|entry| {
                correlation_id.is_none_or(|id| {
                    entry.value.get("correlation_id").and_then(Value::as_str) == Some(id)
                })
            })
            .take(limit)
            .map(|entry| entry.value.clone())
            .collect();
        messages.reverse();
        messages
    }

    pub fn clear(&self) {
        *self.state.write() = A2AMessageState::default();
    }
}

impl Default for A2AMessageLog {
    fn default() -> Self {
        Self::new()
    }
}

/// The A2A message a host hands back to the router, as the history will hold it. A message names its sender, recipient,
/// action and `message_id` as strings and its `timestamp` as a number (a message from `a2a.message.create` has all of
/// them); a message without one is refused, so the history always decodes the same in every SDK. A missing `payload` and
/// `correlation_id` are stored as null.
pub fn validate_a2a_message(message: &Value) -> Result<Value, String> {
    let Some(object) = message.as_object() else {
        return Err("A2A message must be an object".into());
    };
    for member in ["sender", "recipient", "action", "message_id"] {
        if !object.get(member).is_some_and(Value::is_string) {
            return Err(format!("A2A message needs a string {member}"));
        }
    }
    if object["message_id"].as_str() == Some("") {
        return Err("A2A message needs a non-empty message_id".into());
    }
    if !object.get("timestamp").is_some_and(Value::is_number) {
        return Err("A2A message needs a numeric timestamp".into());
    }
    match object.get("correlation_id") {
        None | Some(Value::Null) | Some(Value::String(_)) => {}
        Some(_) => return Err("A2A message correlation_id must be a string or null".into()),
    }
    if let Some(extra) = object.keys().find(|key| {
        !matches!(
            key.as_str(),
            "sender"
                | "recipient"
                | "action"
                | "payload"
                | "message_id"
                | "correlation_id"
                | "timestamp"
        )
    }) {
        return Err(format!("A2A message has an unknown member {extra}"));
    }
    let mut stored = object.clone();
    for member in ["payload", "correlation_id"] {
        stored.entry(member).or_insert(Value::Null);
    }
    Ok(Value::Object(stored))
}

/// The A2A message a caller describes, completed and checked: `sender` and `recipient` are required,
/// `action` defaults to "query", `payload` and `correlation_id` to null (an empty `correlation_id` becomes a
/// generated `corr_` id, as `create_message` does), and Rust fills `message_id` (`msg_` plus eight hex digits)
/// and `timestamp` (now) when the caller gives none. The result passes `validate_a2a_message`.
pub fn build_a2a_message(message: &Value) -> Result<Value, String> {
    let Some(object) = message.as_object() else {
        return Err("A2A message must be an object".into());
    };
    let mut built = object.clone();
    for member in ["sender", "recipient"] {
        if !built.get(member).is_some_and(Value::is_string) {
            return Err(format!("A2A message needs a string {member}"));
        }
    }
    if matches!(built.get("action"), None | Some(Value::Null)) {
        built.insert("action".into(), Value::String("query".into()));
    }
    if matches!(built.get("message_id"), None | Some(Value::Null)) {
        built.insert(
            "message_id".into(),
            Value::String(format!("msg_{}", &Uuid::new_v4().simple().to_string()[..8])),
        );
    }
    if matches!(built.get("timestamp"), None | Some(Value::Null)) {
        built.insert("timestamp".into(), serde_json::json!(now_seconds()));
    }
    if built.get("correlation_id").and_then(Value::as_str) == Some("") {
        built.insert(
            "correlation_id".into(),
            Value::String(format!("corr_{}", Uuid::new_v4().simple())),
        );
    }
    validate_a2a_message(&Value::Object(built))
}

pub(super) fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn validate_http_server_bind(host: &str, has_auth_token: bool) -> Result<(), String> {
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
    if !loopback && !has_auth_token {
        return Err("Binding the agent server beyond loopback requires auth_token".to_string());
    }
    Ok(())
}

/// Whether `token` can be a bearer token of a local HTTP server: one or more visible ASCII
/// characters (no space, no control character). A token with surrounding whitespace could never
/// match a header value, whose spaces are trimmed; both servers refuse one at start.
pub fn check_http_auth_token(token: &str) -> Result<(), String> {
    if token.trim().is_empty() {
        return Err("must not be empty (leave it unset to serve without a token)".to_string());
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(
            "must be visible ASCII characters only (no spaces or control characters)".to_string(),
        );
    }
    Ok(())
}

/// Whether the Authorization header values of a request carry `token`: exactly one header, the
/// `Bearer` scheme (any case), one space and the token, compared in constant time. A blank token
/// matches nothing. Both local servers decide authorization here.
pub fn http_bearer_matches(authorizations: &[&str], token: &str) -> bool {
    let [value] = authorizations else {
        return false;
    };
    let given = value
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("bearer "))
        .and(value.get(7..));
    let matches = constant_time_eq(given.unwrap_or("").as_bytes(), token.as_bytes());
    given.is_some() && !token.trim().is_empty() && matches
}

pub fn validate_http_request(
    authorization_header: &str,
    auth_token: Option<&str>,
    content_length: i64,
    max_body_bytes: usize,
) -> Result<(), (u16, String)> {
    if let Some(token) = auth_token {
        // a blank token admits nobody: it is never "no token"
        if !http_bearer_matches(&[authorization_header], token) {
            return Err((401, "Unauthorized".to_string()));
        }
    }
    if content_length < 0 || content_length as u128 > max_body_bytes as u128 {
        return Err((413, "Request body too large".to_string()));
    }
    Ok(())
}

/// How a request body is framed, from its Transfer-Encoding and Content-Length headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpRequestBody {
    /// Neither header: no body.
    None,
    /// The declared Content-Length.
    Length(u64),
    /// `Transfer-Encoding: chunked`.
    Chunked,
}

fn framing_refusal(message: &str) -> (u16, String) {
    (400, message.to_string())
}

/// Optional whitespace (RFC 9110 5.6.3): spaces and horizontal tabs only. `str::trim` would also
/// remove other Unicode whitespace (U+00A0, U+0085, ...), which a proxy keeps.
pub fn trim_ows(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

/// A token (RFC 9110 5.6.2): a header name or a method.
pub fn is_http_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// A control character other than HTAB, or DEL: never part of a field value or a chunk line.
fn is_http_ctl(byte: u8) -> bool {
    (byte < 0x20 && byte != b'\t') || byte == 0x7f
}

/// One header line of a request head, without its CRLF: the lowercased name and the value without
/// its optional whitespace. The name must be a token (so whitespace before the colon and a folded
/// line are refused) and the value must hold no control character but HTAB. Both local servers
/// parse every header line here, so the two cannot read a head differently.
pub fn http_field_line(line: &str) -> Result<(String, String), (u16, String)> {
    let Some((name, value)) = line.split_once(':') else {
        return Err(framing_refusal("malformed header line"));
    };
    if !is_http_token(name) {
        return Err(framing_refusal("malformed header name"));
    }
    if value.bytes().any(is_http_ctl) {
        return Err(framing_refusal("malformed header value"));
    }
    Ok((name.to_ascii_lowercase(), trim_ows(value).to_string()))
}

/// Why a chunk-size line was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkSizeError {
    /// Not `1*HEXDIG [OWS] [";" extension]`, or a control character in it (400).
    Malformed,
    /// More than a 64-bit size (over any body limit: 413).
    TooLarge,
}

/// The size of a chunk from its size line (RFC 9112 7.1), without the CRLF: one or more hex digits
/// (no sign, no whitespace before them), optional spaces or tabs, and an optional `;` extension
/// with no control character, which is ignored. Both local servers read chunked bodies with it.
pub fn http_chunk_size(line: &[u8]) -> Result<u64, ChunkSizeError> {
    let digits = line
        .iter()
        .take_while(|byte| byte.is_ascii_hexdigit())
        .count();
    let rest = &line[digits..];
    let rest = &rest[rest
        .iter()
        .take_while(|&&byte| byte == b' ' || byte == b'\t')
        .count()..];
    if digits == 0 || (!rest.is_empty() && rest[0] != b';') || line.iter().copied().any(is_http_ctl)
    {
        return Err(ChunkSizeError::Malformed);
    }
    let significant = line[..digits]
        .iter()
        .skip_while(|&&byte| byte == b'0')
        .copied()
        .collect::<Vec<u8>>();
    if significant.len() > 16 {
        return Err(ChunkSizeError::TooLarge);
    }
    Ok(significant.iter().fold(0_u64, |size, &byte| {
        size * 16 + u64::from((byte as char).to_digit(16).unwrap_or(0))
    }))
}

/// Whether a request asked for `100 Continue`, from every Expect header value: none is `false`;
/// exactly one `100-continue` is `true`; anything else is 417, as RFC 9110 10.1.1 allows.
pub fn http_expects_continue(expectations: &[&str]) -> Result<bool, (u16, String)> {
    match expectations {
        [] => Ok(false),
        [one] if trim_ows(one).eq_ignore_ascii_case("100-continue") => Ok(true),
        _ => Err((417, "only Expect: 100-continue is supported".to_string())),
    }
}

/// The transfer codings the agent endpoints accept: exactly one `chunked` and no Content-Length.
fn check_transfer_codings(
    transfer_encodings: &[&str],
    has_content_length: bool,
) -> Result<bool, (u16, String)> {
    match transfer_encodings {
        [] => Ok(false),
        [only] if trim_ows(only).eq_ignore_ascii_case("chunked") => {
            if has_content_length {
                Err(framing_refusal("Invalid request body framing"))
            } else {
                Ok(true)
            }
        }
        // a repeated header, a list ("chunked, identity", "chunked,"), another coding or an
        // empty value: two parsers could disagree on where the body ends, so none is accepted
        _ => Err(framing_refusal("Unsupported Transfer-Encoding")),
    }
}

/// The body framing of a request, from its HTTP version and every Transfer-Encoding and every
/// Content-Length header value (one entry per header line). Both local HTTP servers decide framing
/// here, so a request one refuses the other refuses too: a Content-Length must be digits only and
/// every copy the same; a Transfer-Encoding must be a single header whose value is `chunked`, and
/// only on HTTP/1.1; the two together are refused. Only spaces and tabs around a value are
/// ignored. Every refusal is 400.
pub fn http_request_body_framing(
    http11: bool,
    transfer_encodings: &[&str],
    content_lengths: &[&str],
) -> Result<HttpRequestBody, (u16, String)> {
    if !http11 && !transfer_encodings.is_empty() {
        // HTTP/1.0 has no transfer codings (RFC 9112 6.1): a proxy reads such a body differently
        return Err(framing_refusal(
            "Transfer-Encoding is not accepted on an HTTP/1.0 request",
        ));
    }
    let mut declared: Option<&str> = None;
    for value in content_lengths {
        let value = trim_ows(value);
        let digits = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
        if !digits || declared.is_some_and(|first| first != value) {
            return Err(framing_refusal("Invalid Content-Length"));
        }
        declared = Some(value);
    }
    if check_transfer_codings(transfer_encodings, declared.is_some())? {
        return Ok(HttpRequestBody::Chunked);
    }
    match declared {
        None => Ok(HttpRequestBody::None),
        // more digits than a u64 holds: over any body limit
        Some(value) => Ok(HttpRequestBody::Length(value.parse().unwrap_or(u64::MAX))),
    }
}

/// Validate the request framing metadata that must agree across host transports, given as one
/// Transfer-Encoding value (empty when absent) and whether a Content-Length was sent. The local
/// servers, which see every header, use [`http_request_body_framing`].
pub fn validate_http_request_framing(
    transfer_encoding: &str,
    has_content_length: bool,
) -> Result<(), (u16, String)> {
    let codings: &[&str] = if trim_ows(transfer_encoding).is_empty() {
        &[]
    } else {
        &[transfer_encoding]
    };
    check_transfer_codings(codings, has_content_length).map(|_| ())
}

/// Build the language-neutral action plan for the built-in agent HTTP routes.
/// Socket parsing, authorization checks, callbacks, and response streaming stay
/// in the host runtime; route matching and request-field interpretation live here.
pub fn plan_http_route(
    method: &str,
    request_target: &str,
    body_bytes: &[u8],
    accept: &str,
) -> Result<Value, String> {
    let method = method.to_ascii_uppercase();
    let (path, query) = split_http_target(request_target);
    match (method.as_str(), path.as_str()) {
        ("GET", "/health") => Ok(json!({"action":"health"})),
        ("POST", "/run") => {
            let body = parse_http_json_body(body_bytes)?;
            Ok(
                json!({"action":"run", "prompt": body.get("prompt").and_then(Value::as_str).unwrap_or("")}),
            )
        }
        // HEAD runs no agent: its answer could not carry the stream
        (_, "/stream") if method != "HEAD" => {
            let prompt = if method == "POST" {
                parse_http_json_body(body_bytes)?
                    .get("prompt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else {
                first_query_value(&query, "prompt").unwrap_or_default()
            };
            let format = first_query_value(&query, "format").unwrap_or_default();
            Ok(json!({
                "action":"stream", "prompt":prompt,
                "ndjson":accept.to_ascii_lowercase().contains("ndjson") || format.eq_ignore_ascii_case("ndjson")
            }))
        }
        ("GET", "/events") => {
            let topic = first_query_value(&query, "topic")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "*".to_string());
            Ok(json!({"action":"events", "topic":topic}))
        }
        (_, _) if path.starts_with("/v1/approvals/") || path.starts_with("/resume/") => {
            let snapshot_id = if let Some(id) = path.strip_prefix("/v1/approvals/") {
                id.trim().to_string()
            } else {
                path.strip_prefix("/resume/")
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            match method.as_str() {
                "GET" => Ok(json!({"action":"approval_lookup", "snapshot_id":snapshot_id})),
                "POST" => {
                    let body = parse_http_json_body(body_bytes)?;
                    Ok(json!({
                        "action":"approval_resume", "snapshot_id":snapshot_id,
                        "approved":body.get("approved").and_then(Value::as_bool).unwrap_or(true),
                        "feedback":body.get("feedback").cloned().unwrap_or(Value::Null)
                    }))
                }
                _ => Ok(json!({"action":"not_found", "path":path})),
            }
        }
        _ => Ok(json!({"action":"not_found", "path":path})),
    }
}

fn parse_http_json_body(body_bytes: &[u8]) -> Result<Value, String> {
    if body_bytes.is_empty() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_slice(body_bytes).map_err(|error| error.to_string())?;
    if !value.is_object() {
        return Err("HTTP route request body must be a JSON object".into());
    }
    Ok(value)
}

fn split_http_target(target: &str) -> (String, String) {
    // a `://` inside a path or query is not an absolute target
    let absolute = (!target.starts_with('/'))
        .then(|| target.split_once("://"))
        .flatten();
    let target = if let Some((_, rest)) = absolute {
        rest.find(['/', '?'])
            .map(|index| &rest[index..])
            .unwrap_or("/")
    } else {
        target
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    (
        if path.is_empty() { "/" } else { path }.to_string(),
        query.to_string(),
    )
}

fn first_query_value(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .find_map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (decode_form_component(key) == name).then(|| decode_form_component(value))
        })
}

fn decode_form_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_nibble(bytes[index + 1]), hex_nibble(bytes[index + 2]))
                {
                    decoded.push((high << 4) | low);
                    index += 3;
                } else {
                    decoded.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod http_route_tests {
    use super::plan_http_route;
    use serde_json::json;

    #[test]
    fn plans_builtin_http_routes() {
        assert_eq!(
            plan_http_route("GET", "/health", b"", "").unwrap(),
            json!({"action":"health"})
        );
        assert_eq!(
            plan_http_route("POST", "/run", br#"{"prompt":"hello"}"#, "").unwrap(),
            json!({"action":"run","prompt":"hello"})
        );
        assert_eq!(
            plan_http_route("GET", "/stream?prompt=hello+world&format=ndjson", b"", "").unwrap(),
            json!({"action":"stream","prompt":"hello world","ndjson":true})
        );
        assert_eq!(
            plan_http_route(
                "POST",
                "/stream",
                br#"{"prompt":"from body"}"#,
                "text/x-ndjson"
            )
            .unwrap(),
            json!({"action":"stream","prompt":"from body","ndjson":true})
        );
        assert_eq!(
            plan_http_route("GET", "/events?topic=agent%2Fdone", b"", "").unwrap(),
            json!({"action":"events","topic":"agent/done"})
        );
        assert_eq!(
            plan_http_route("GET", "/events?topic=", b"", "").unwrap(),
            json!({"action":"events","topic":"*"})
        );
        // a URL inside a query does not make the target absolute
        assert_eq!(
            plan_http_route("GET", "/events?topic=http://a/b", b"", "").unwrap(),
            json!({"action":"events", "topic":"http://a/b"})
        );
        assert_eq!(
            plan_http_route("GET", "http://localhost?topic=events", b"", "").unwrap(),
            json!({"action":"not_found","path":"/"})
        );
        assert_eq!(
            plan_http_route("GET", "/v1/approvals/snap-1", b"", "").unwrap(),
            json!({"action":"approval_lookup","snapshot_id":"snap-1"})
        );
        assert_eq!(
            plan_http_route(
                "POST",
                "/resume/snap-2",
                br#"{"approved":false,"feedback":"retry"}"#,
                ""
            )
            .unwrap(),
            json!({"action":"approval_resume","snapshot_id":"snap-2","approved":false,"feedback":"retry"})
        );
        assert_eq!(
            plan_http_route("GET", "/missing", b"", "").unwrap(),
            json!({"action":"not_found","path":"/missing"})
        );
    }

    #[test]
    fn rejects_non_object_or_invalid_json_for_body_routes() {
        assert!(plan_http_route("POST", "/run", b"not-json", "").is_err());
        assert!(plan_http_route("POST", "/run", b"[]", "").is_err());
        assert!(plan_http_route("POST", "/stream", b"{}", "").is_ok());
        assert_eq!(
            plan_http_route("HEAD", "/stream?prompt=p", b"", "").unwrap(),
            json!({"action":"not_found","path":"/stream"})
        );
        assert!(plan_http_route("GET", "/health", b"not-json", "").is_ok());
    }
}

#[cfg(test)]
mod http_framing_tests {
    use super::validate_http_request_framing;

    #[test]
    fn validates_supported_and_conflicting_transfer_framing() {
        assert!(validate_http_request_framing("", false).is_ok());
        assert!(validate_http_request_framing("chunked", false).is_ok());
        assert!(validate_http_request_framing("Chunked", false).is_ok());
        assert_eq!(
            validate_http_request_framing("gzip, chunked", false).unwrap_err(),
            (400, "Unsupported Transfer-Encoding".to_string())
        );
        assert_eq!(
            validate_http_request_framing("chunked", true).unwrap_err(),
            (400, "Invalid request body framing".to_string())
        );
    }

    #[test]
    fn every_transfer_encoding_and_content_length_header_is_judged() {
        use super::{http_request_body_framing as framing, HttpRequestBody};
        let framing = |te: &[&str], cl: &[&str]| framing(true, te, cl);
        let refused = |te: &[&str], cl: &[&str]| framing(te, cl).unwrap_err().1;
        assert_eq!(framing(&[], &[]), Ok(HttpRequestBody::None));
        assert_eq!(framing(&[" Chunked "], &[]), Ok(HttpRequestBody::Chunked));
        assert_eq!(framing(&[], &["5", " 5"]), Ok(HttpRequestBody::Length(5)));
        assert_eq!(
            framing(&[], &["99999999999999999999999"]),
            Ok(HttpRequestBody::Length(u64::MAX))
        );
        for te in [
            &["chunked", "chunked"][..],
            &["chunked", "identity"],
            &["gzip", "chunked"],
            &["chunked, identity"],
            &["chunked,"],
            &["identity"],
            &[""],
            // only spaces and tabs are optional whitespace: a proxy reads these as another coding
            &["\u{b}chunked"],
            &["\u{a0}chunked"],
            &["\u{85}chunked"],
            &["chunked\u{2028}"],
        ] {
            assert_eq!(refused(te, &[]), "Unsupported Transfer-Encoding", "{te:?}");
        }
        assert_eq!(framing(&["\tchunked "], &[]), Ok(HttpRequestBody::Chunked));
        assert_eq!(
            super::http_request_body_framing(false, &["chunked"], &[])
                .unwrap_err()
                .0,
            400,
            "HTTP/1.0 has no transfer codings"
        );
        assert_eq!(
            super::http_request_body_framing(false, &[], &["2"]),
            Ok(HttpRequestBody::Length(2))
        );
        assert_eq!(
            refused(&["chunked"], &["2"]),
            "Invalid request body framing"
        );
        for cl in [
            &["5", "6"][..],
            &["5", "05"],
            &["5, 5"],
            &["+5"],
            &["-1"],
            &[""],
            &["5 5"],
            &["\u{c}5"],
            &["\u{85}5"],
            &["\u{a0}5"],
        ] {
            assert_eq!(refused(&[], cl), "Invalid Content-Length", "{cl:?}");
        }
    }

    #[test]
    fn a_chunk_size_line_is_hex_digits_and_an_optional_extension() {
        use super::{http_chunk_size as size, ChunkSizeError::*};
        assert_eq!(size(b"0"), Ok(0));
        assert_eq!(size(b"1a"), Ok(26));
        assert_eq!(size(b"1A ; name=value"), Ok(26));
        assert_eq!(size(b"5\t;x"), Ok(5));
        assert_eq!(size(b"5 "), Ok(5));
        assert_eq!(size(b"0000000000000000000010"), Ok(16));
        assert_eq!(size(b"ffffffffffffffff"), Ok(u64::MAX));
        assert_eq!(size(b"10000000000000000"), Err(TooLarge));
        for line in [
            &b""[..],
            b"+2",
            b"-2",
            b" 2",
            b"\x0b2",
            b"2\x0b",
            b"0x2",
            b"2 3",
            b"5;x\nA",
            b"5;x\r",
            b"5;\x7f",
            b"g",
            "\u{a0}2".as_bytes(),
        ] {
            assert_eq!(
                size(line),
                Err(Malformed),
                "{:?}",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn a_header_line_has_a_token_name_and_a_value_without_controls() {
        use super::http_field_line as line;
        assert_eq!(
            line("Content-Length: \t5 \t"),
            Ok(("content-length".into(), "5".into()))
        );
        assert_eq!(line("X:"), Ok(("x".into(), String::new())));
        assert_eq!(
            line("X: caf\u{e9}\u{a0}"),
            Ok(("x".into(), "caf\u{e9}\u{a0}".into())),
            "obs-text is kept, and only SP and HTAB are trimmed"
        );
        for bad in [
            "Content-Length\u{a0}: 5",
            "Content-Length : 5",
            " X: a",
            "\tX: a",
            ": a",
            "X a",
            "X: a\nTransfer-Encoding: chunked",
            "X: a\rb",
            "X: a\0b",
            "X: a\u{7f}",
            "X\u{1}: a",
        ] {
            assert_eq!(line(bad).unwrap_err().0, 400, "{bad:?}");
        }
    }

    #[test]
    fn only_one_expect_100_continue_is_met() {
        use super::http_expects_continue as expects;
        assert_eq!(expects(&[]), Ok(false));
        assert_eq!(expects(&["100-Continue"]), Ok(true));
        for bad in [&["100-continue", "100-continue"][..], &["gzip"], &[""]] {
            assert_eq!(expects(bad).unwrap_err().0, 417, "{bad:?}");
        }
    }

    #[test]
    fn constant_time_comparison_agrees_with_equality() {
        use super::constant_time_eq;
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"ab", b"ab\0"), "a NUL is not the end");
    }

    #[test]
    fn a_bearer_token_matches_one_exact_header() {
        use super::{check_http_auth_token as check, http_bearer_matches as matches};
        assert!(matches(&["Bearer s3cret"], "s3cret"));
        assert!(matches(&["bearer s3cret"], "s3cret"));
        for given in [
            &["Bearer s3cre"][..],
            &["Bearer s3cret "],
            &["Bearer  s3cret"],
            &["Basic s3cret"],
            &["s3cret"],
            &[],
            &["Bearer s3cret", "Bearer s3cret"],
        ] {
            assert!(!matches(given, "s3cret"), "{given:?}");
        }
        assert!(!matches(&["Bearer "], ""), "a blank token admits nobody");
        assert!(!matches(&["Bearer  "], " "));
        assert_eq!(
            super::validate_http_request("Bearer ", Some(""), 0, 10)
                .unwrap_err()
                .0,
            401
        );
        assert!(check("s3cret").is_ok());
        for bad in [
            "",
            "  ",
            " s3cret",
            "s3cret ",
            "s3\tcret",
            "s3\u{1}cret",
            "s3cr\u{e9}t",
        ] {
            assert!(check(bad).is_err(), "{bad:?}");
        }
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Constant-time comparison: the longer value is always walked, so the time does not tell where
/// the values differ, nor (by an early return) whether their lengths do.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = (left.len() ^ right.len()) as u64;
    for index in 0..left.len().max(right.len()) {
        let (a, b) = (
            left.get(index).copied().unwrap_or(0),
            right.get(index).copied().unwrap_or(0),
        );
        diff |= u64::from(a ^ b);
    }
    diff == 0
}

#[derive(Clone, Default)]
pub struct AcpSessionManager {
    sessions: Arc<RwLock<HashMap<String, String>>>,
}

impl AcpSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn get_session_status(&self, sid: &str) -> Option<String> {
        self.sessions.read().get(sid).cloned()
    }

    /// Returns `(needs_agent_prompt, response_or_prompt_tuple)`
    /// If `needs_agent_prompt` is false, `response_json` is ready to return.
    /// If `needs_agent_prompt` is true, returns `(true, req_id_json, session_id, prompt)`.
    pub fn handle_rpc(&self, line: &str) -> (bool, String, Option<String>, String) {
        let parsed: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": -32700, "message": "Parse error"}});
                return (false, err.to_string(), None, String::new());
            }
        };
        // JSON-RPC envelopes are protocol data, so reject malformed requests
        // before dispatching methods or mutating session state.
        if !parsed.is_object()
            || parsed.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || parsed.get("method").and_then(Value::as_str).is_none()
        {
            let id = parsed.get("id").cloned().unwrap_or(Value::Null);
            let err = jsonrpc_error(id, -32600, "Invalid Request");
            return (false, err.to_string(), None, String::new());
        }
        let req_id = parsed.get("id").cloned().unwrap_or(Value::Null);
        if parsed.get("id").is_some_and(|id| {
            !(id.is_null() || id.is_string() || id.as_i64().is_some() || id.as_u64().is_some())
        }) {
            let err = jsonrpc_error(Value::Null, -32600, "Invalid Request");
            return (false, err.to_string(), None, String::new());
        }
        let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));
        if !(params.is_object() || params.is_array()) {
            let err = jsonrpc_error(req_id, -32600, "Invalid Request");
            return (false, err.to_string(), None, String::new());
        }

        match method {
            "initialize" => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": "0.1.0",
                        "serverInfo": {"name": "ish-acp", "version": "0.1.0"},
                        "capabilities": {"sessions": true, "streaming": true}
                    }
                });
                (false, resp.to_string(), None, String::new())
            }
            "session/create" => {
                let sid = format!("sess_{}", &Uuid::new_v4().simple().to_string()[..8]);
                self.sessions
                    .write()
                    .insert(sid.clone(), "ready".to_string());
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"sessionId": sid}
                });
                (false, resp.to_string(), Some(sid), String::new())
            }
            "session/cancel" => {
                let sid_opt = params
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let Some(ref sid) = sid_opt else {
                    return (
                        false,
                        jsonrpc_error(req_id, -32602, "sessionId is required").to_string(),
                        None,
                        String::new(),
                    );
                };
                let mut sessions = self.sessions.write();
                let Some(status) = sessions.get_mut(sid) else {
                    return (
                        false,
                        jsonrpc_error(req_id, -32001, "Unknown session").to_string(),
                        Some(sid.clone()),
                        String::new(),
                    );
                };
                *status = "cancelled".to_string();
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"cancelled": true}
                });
                (false, resp.to_string(), sid_opt, String::new())
            }
            "session/prompt" => {
                let prompt = params
                    .get("prompt")
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_string();
                let sid = params
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let Some(ref sid) = sid else {
                    return (
                        false,
                        jsonrpc_error(req_id, -32602, "sessionId is required").to_string(),
                        None,
                        String::new(),
                    );
                };
                match self.sessions.read().get(sid).map(String::as_str) {
                    None => {
                        return (
                            false,
                            jsonrpc_error(req_id, -32001, "Unknown session").to_string(),
                            Some(sid.clone()),
                            String::new(),
                        );
                    }
                    Some("cancelled") => {
                        return (
                            false,
                            jsonrpc_error(req_id, -32002, "Session is cancelled").to_string(),
                            Some(sid.clone()),
                            String::new(),
                        );
                    }
                    Some(_) => {}
                }
                (true, req_id.to_string(), Some(sid.clone()), prompt)
            }
            _ => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": format!("Method '{}' not found", method)}
                });
                (false, resp.to_string(), None, String::new())
            }
        }
    }
}

#[cfg(test)]
mod a2a_message_log_tests {
    use super::{
        A2AMessageLog, DEFAULT_A2A_MESSAGE_LOG_CAPACITY, DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES,
    };
    use serde_json::json;

    #[test]
    fn default_log_has_finite_count_and_byte_budgets() {
        let log = A2AMessageLog::new();
        assert_eq!(log.max_messages(), DEFAULT_A2A_MESSAGE_LOG_CAPACITY);
        assert_eq!(log.max_bytes(), DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES);
    }

    #[test]
    fn endpoint_registration_and_routing_decisions_are_rust_owned() {
        let log = A2AMessageLog::with_limits(2, 1024);
        assert_eq!(
            log.register_endpoint("  ").unwrap_err(),
            "A2A endpoint name must not be blank"
        );
        log.register_endpoint("worker").unwrap();

        let unknown = log.prepare_route(json!({"recipient":"missing","payload":1}));
        assert_eq!(unknown["status"], "unknown_recipient");
        assert_eq!(
            unknown["error"],
            "A2A Router: Recipient agent 'missing' not found."
        );
        assert!(log.history(None).is_empty());

        let routed = log.prepare_route(json!({"recipient":"worker","payload":1}));
        assert_eq!(routed["status"], "dispatched");
        assert_eq!(log.history(None).len(), 1);

        let full_log = A2AMessageLog::with_limits(0, 1024);
        full_log.register_endpoint("worker").unwrap();
        let full = full_log.prepare_route(json!({"recipient":"worker","payload":2}));
        assert_eq!(full["status"], "history_full");
        assert_eq!(
            full["error"],
            "A2A message history is full; increase the configured message/byte limits."
        );
        assert_eq!(log.history(None).len(), 1);
        assert!(full_log.history(None).is_empty());

        assert!(log.unregister_endpoint("worker"));
        assert!(!log.unregister_endpoint("worker"));
        assert_eq!(
            log.prepare_route(json!({"recipient":"worker"}))["status"],
            "unknown_recipient"
        );
    }

    #[test]
    fn count_retention_keeps_newest_messages_in_insertion_order() {
        let log = A2AMessageLog::with_limits(2, 1024);
        for number in 1..=3 {
            assert!(log.try_append(json!({"number": number})));
        }

        let history = log.history(None);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["number"], 2);
        assert_eq!(history[1]["number"], 3);
    }

    #[test]
    fn byte_retention_evicts_oldest_and_rejects_single_oversize_messages() {
        let first = json!({"payload": "one"});
        let second = json!({"payload": "two"});
        let third = json!({"payload": "six"});
        let first_size = serde_json::to_vec(&first).unwrap().len();
        let second_size = serde_json::to_vec(&second).unwrap().len();
        let budget = first_size + second_size;
        let log = A2AMessageLog::with_limits(10, budget);

        assert!(log.try_append(first));
        assert!(log.try_append(second));
        assert_eq!(log.retained_bytes(), budget);
        assert!(log.try_append(third));
        assert!(log.retained_bytes() <= budget);
        let history = log.history(None);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["payload"], "two");
        assert_eq!(history[1]["payload"], "six");

        let too_large = json!({"payload": "x".repeat(budget)});
        assert!(!log.try_append(too_large));
        assert_eq!(log.history(None), history);
    }

    #[test]
    fn limited_history_returns_newest_matches_in_original_order() {
        let log = A2AMessageLog::with_limits(8, 1024);
        for (number, correlation_id) in [(1, "a"), (2, "b"), (3, "a"), (4, "b"), (5, "a")] {
            log.append(json!({"number": number, "correlation_id": correlation_id}));
        }

        let limited = log.history_limited(Some("a"), 2);
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0]["number"], 3);
        assert_eq!(limited[1]["number"], 5);
        assert!(log.history_limited(None, 0).is_empty());
        assert_eq!(log.history(Some("b")).len(), 2);
    }

    #[test]
    fn clear_resets_retention_accounting_for_all_clones() {
        let log = A2AMessageLog::with_limits(3, 1024);
        let clone = log.clone();
        log.append(json!({"message": "retained"}));
        assert!(log.retained_bytes() > 0);

        clone.clear();

        assert_eq!(log.retained_bytes(), 0);
        assert!(log.history(None).is_empty());
    }
}

#[cfg(test)]
mod protocol_envelope_tests {
    use super::AcpSessionManager;
    use serde_json::Value;

    #[test]
    fn acp_rejects_invalid_jsonrpc_envelopes_before_session_mutation() {
        let manager = AcpSessionManager::new();
        for request in [
            r#"{"id":1,"method":"session/create"}"#,
            r#"{"jsonrpc":"1.0","id":2,"method":"session/create"}"#,
            r#"{"jsonrpc":"2.0","id":[],"method":"session/create"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"session/create","params":"bad"}"#,
            r#"[1,2,3]"#,
        ] {
            let (needs_prompt, response, session_id, prompt) = manager.handle_rpc(request);
            assert!(!needs_prompt);
            assert!(session_id.is_none());
            assert!(prompt.is_empty());
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"]["code"], -32600);
        }
        assert!(manager.sessions.read().is_empty());
    }

    #[test]
    fn acp_accepts_valid_object_and_array_params() {
        let manager = AcpSessionManager::new();
        let (_, response, _, _) = manager
            .handle_rpc(r#"{"jsonrpc":"2.0","id":"init","method":"initialize","params":{}}"#);
        assert!(response.contains("ish-acp"));
        let (_, response, session, _) =
            manager.handle_rpc(r#"{"jsonrpc":"2.0","id":2,"method":"session/create","params":[]}"#);
        assert!(response.contains("sessionId"));
        assert!(session.is_some());
    }
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

#[cfg(test)]
mod build_a2a_message_tests {
    use super::build_a2a_message;
    use serde_json::json;

    #[test]
    fn rust_fills_what_the_caller_leaves_out() {
        let built =
            build_a2a_message(&json!({"sender": "a", "recipient": "b", "payload": {"x": 1}}))
                .unwrap();
        assert_eq!(built["action"], "query");
        assert!(built["message_id"].as_str().unwrap().starts_with("msg_"));
        assert!(built["timestamp"].as_f64().unwrap() > 0.0);
        assert_eq!(built["payload"], json!({"x": 1}));
    }

    #[test]
    fn given_values_are_kept_and_an_empty_correlation_id_is_generated() {
        let built = build_a2a_message(&json!({
            "sender": "a", "recipient": "b", "action": "ask", "payload": null,
            "message_id": "m1", "timestamp": 5.0, "correlation_id": ""
        }))
        .unwrap();
        assert_eq!(
            (built["action"].as_str(), built["message_id"].as_str()),
            (Some("ask"), Some("m1"))
        );
        assert_eq!(built["timestamp"], 5.0);
        assert!(built["correlation_id"]
            .as_str()
            .unwrap()
            .starts_with("corr_"));
    }

    #[test]
    fn a_message_without_sender_or_recipient_is_refused() {
        assert!(build_a2a_message(&json!({"recipient": "b"})).is_err());
        assert!(build_a2a_message(&json!({"sender": "a"})).is_err());
        assert!(build_a2a_message(&json!("text")).is_err());
    }
}

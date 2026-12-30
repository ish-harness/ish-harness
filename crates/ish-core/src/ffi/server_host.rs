//! The request path of the Rust agent HTTP server: admission, routing, handler calls, response
//! and stream framing and the approval webhook for one request. The socket around it (bind,
//! accept, reading, keep-alive, timeouts, disconnect detection) is `http_listener`; SDKs keep no
//! HTTP code of their own and only serve the handlers below (`ish_ffi_http_server_open`).
//!
//! Handlers the host supplies, through the [`HostCall`] trait (every call carries `request_id`):
//!
//! * `run` `{prompt}` returns the agent result (any JSON). It may fail with an approval request:
//!   a failure the host reports with code `approval_required` and details
//!   `{"snapshot_id","reason","action"}` (the SDK's `ApprovalRequired` error raised by its run), or
//!   the result `{"approval_required": {"snapshot_id","reason","action"}}`; one with a missing,
//!   null or empty `snapshot_id` is answered 500.
//! * `stream` `{prompt, ndjson}` and `events` `{topic}` open a producer; then `stream_next`
//!   `{max_events: 1}` answers with one Rust stream pull, `{"events": [item], "done": bool}`
//!   (Rust's one pull contract), only after the previous frame was written, and `stream_close` `{}` is called once after an opened producer ended,
//!   failed or its client left. A producer error ends the stream with an error frame.
//! * `approval_lookup` `{snapshot_id}` and `approval_resume` `{snapshot_id, approved, feedback}`
//!   return the JSON to send with status 200.
//! * `on_approval_required` `{snapshot_id, reason, action, message, details}` (`details`: the details object of the
//!   ApprovalRequired error the host raises, `{kind: "approval_required", snapshot_id, reason, action}`) is an optional notification, called
//!   only when it is listed in `registered_handlers`.
//! * `__ish_http_write` is the listener's own response sink for streams: Rust writes the head
//!   once, then each frame as it is produced.
//!
//! Socket failures reach this module as facts: `transport_error.kind` (`body_exceeded_limit`,
//! `body_read_timeout`, `body_read_error`, `body_not_utf8`, `handler_failed`,
//! `handler_cancelled`, `handler_timeout`) selects Rust's canonical response. The order is
//! authentication, declared length and framing, then the body fact, so an unauthenticated client
//! always gets 401. A `run` handler error is answered as the 500 `server_error` response with the
//! handler's own message, except a cancellation, which is the 503 `cancelled` response.
//!
//! A handler that is not listed in `registered_handlers` is answered with the 501
//! `not_configured` response and never called, except `events`: without it `GET /events` is an
//! empty event stream (200, the SSE head and no frame). Approval webhooks are delivered by the Rust
//! `server.notify_webhook` operation, not by a host handler.
//! Once a run has paused for approval the answer is the 202: a failing `on_approval_required` or
//! webhook is logged and never turns it into an error.

use super::host_ops::HostCall;
use crate::http_server::{
    format_stream_record, response_plan, response_plan_for_status, stream_plan,
};
use crate::protocols::{
    check_http_auth_token, http_bearer_matches, http_expects_continue, http_request_body_framing,
    plan_http_route, validate_http_request, validate_http_server_bind, HttpRequestBody,
};
use crate::session_http::{MAX_CONNECTIONS_LIMIT, MAX_TIMEOUT_SECONDS};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

/// Reserved handler name of the incremental response sink.
pub(crate) const RESPONSE_SINK: &str = "__ish_http_write";
/// Handler that returns the next item of the producer the `stream` or `events` handler opened.
pub(crate) const STREAM_NEXT: &str = "stream_next";
/// Handler that releases the producer the `stream` or `events` handler opened.
pub(crate) const STREAM_CLOSE: &str = "stream_close";
/// Rust-internal prefix of a handler failure that reported code `approval_required`: the details
/// JSON follows. It never leaves this module.
const APPROVAL_PREFIX: &str = "\u{0}ish-approval-required:";
pub(super) const CANCELLED: &str = "operation cancelled";
/// The error of a handler that Rust's default deadline (`handler_deadline_ms`) cut off, or that
/// failed once it had passed.
pub(crate) const DEADLINE_EXCEEDED: &str = "context deadline exceeded";

type Notify<'a> = &'a dyn Fn(&str, Value) -> Result<Value, String>;

/// Runs a catalog operation through the same entry point every host uses. The approval webhook
/// of a request is not waited for: its name is looked up after the request was answered.
pub(super) fn notify(op: &str, payload: Value) -> Result<Value, String> {
    match op {
        "server.notify_webhook" => super::webhook::notify_in_background(&payload),
        _ => invoke_operation(op, payload),
    }
}

fn invoke_operation(op: &str, payload: Value) -> Result<Value, String> {
    let envelope: Value = serde_json::from_str(&super::ish_invoke_json(op, &payload.to_string()))
        .map_err(|error| format!("{op} returned invalid JSON: {error}"))?;
    if envelope.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(envelope.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(envelope
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("operation failed")
            .to_owned())
    }
}

/// The `max_connections` option of both local HTTP servers.
pub(super) fn max_connections(value: &Value) -> Result<usize, String> {
    let count = value.as_u64().filter(|count| *count >= 2).ok_or_else(|| {
        super::invalid_argument("max_connections must be an integer of at least 2")
    })?;
    usize::try_from(count)
        .ok()
        .filter(|count| *count <= MAX_CONNECTIONS_LIMIT)
        .ok_or_else(|| {
            super::invalid_argument(format!(
                "max_connections must be at most {MAX_CONNECTIONS_LIMIT}"
            ))
        })
}

/// The resolved bind settings of a server's `options` (defaults applied, every field checked,
/// the bind policy enforced).
pub(super) fn resolve_options(options: &Value) -> Result<Value, String> {
    Ok(Options::parse(&json!({ "options": options }))?
        .bind
        .to_json())
}

/// `server.admit_request`: the headers-only phase of `server.handle_request`, run before the host
/// reads any body byte. Given the method, target, headers and the same `options`, Rust answers
/// what `server.handle_request` would answer without the body: 401 for a missing or wrong bearer
/// token, 400 for an invalid Content-Length or framing, 413 for a declared length over the limit
/// (in that order, so an unauthenticated client never learns the limit), and 404 for a path no
/// route serves. `admitted: false` carries that response; the host writes it, reads no body and
/// closes the connection. `admitted: true` means read the body as `body` says (`{"framing":
/// "none"}`, `{"framing": "length", "length": n}` or `{"framing": "chunked"}`), at most
/// `max_body_bytes` bytes (one more to observe an oversize chunked body), and call
/// `server.handle_request`. A 417 answers an `Expect` other than `100-continue`.
pub(super) fn admit_request(args: &Value) -> Result<Value, String> {
    if args.get("body").is_some() || args.get("body_base64").is_some() {
        return Err("server.admit_request takes the request head only, not a body".into());
    }
    let method = args
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| crate::ffi::invalid_argument("server.admit_request requires method"))?;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| crate::ffi::invalid_argument("server.admit_request requires target"))?;
    let options = Options::parse(args)?;
    let resolved = options.bind.to_json();
    let max_body_bytes = options.bind.max_body_bytes;
    let wire = options.wire;
    let request = Request::with_parts(method, target, args)?;
    let server = Server {
        host: &super::host_ops::NoHost,
        options,
        registered: None,
        notify: &invoke_operation,
        started: Instant::now(),
    };
    let (response, framing) = match server.precheck(&request) {
        Err(rejected) => (Some(rejected?), None),
        // Routing does not depend on the body for an unknown path.
        Ok(framing) => match plan_http_route(method, target, b"", "") {
            Ok(route) if route.get("action").and_then(Value::as_str) == Some("not_found") => {
                let path = route.get("path").cloned().unwrap_or(Value::Null);
                (
                    Some(outcome_response("not_found", json!({"path": path}))?),
                    None,
                )
            }
            Ok(route)
                if route.get("action").and_then(Value::as_str) == Some("method_not_allowed") =>
            {
                (Some(outcome_response("method_not_allowed", route)?), None)
            }
            _ => (None, Some(framing)),
        },
    };
    // the framing the host reads the body by: decided here once, never again from the headers
    let body = framing.map(|framing| match framing {
        HttpRequestBody::None => json!({"framing": "none"}),
        HttpRequestBody::Length(length) => json!({"framing": "length", "length": length}),
        HttpRequestBody::Chunked => json!({"framing": "chunked"}),
    });
    Ok(json!({
        "admitted": response.is_none(),
        "response": response.map(|response| with_wire(response, wire)),
        "body": body,
        "max_body_bytes": max_body_bytes,
        "resolved": resolved,
    }))
}

/// The bind settings Rust resolves for the agent HTTP server: defaults applied, empty URLs
/// treated as absent and every numeric bound checked. `server.validate_bind` and
/// `server.handle_request` resolve them identically, so a host binds to what Rust returns.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct BindSettings {
    pub host: String,
    pub port: u64,
    /// `0` is literal: every non-empty body is refused. Omitted or null selects the default.
    pub max_body_bytes: usize,
    pub public_base_url: Option<String>,
    pub webhook_url: Option<String>,
    pub webhook_timeout_seconds: Option<f64>,
    /// Redirects the approval webhook may follow (`server.notify_webhook` `max_redirects`); None:
    /// Rust's default.
    pub webhook_max_redirects: Option<u64>,
    /// Per-request handler timeout in milliseconds (a hard bound, answered 504); `0` means none.
    /// Rust arms the timer and cancels the request's token; Rust answers the timed-out request,
    /// bounds every handler call it makes and stops a stream once the time is spent.
    pub handler_timeout_ms: u64,
    /// The default handler deadline in milliseconds, in force when no `handler_timeout_ms` was
    /// given: the request timeout. Rust times it alone: once it passes, Rust cancels the `run`,
    /// `approval_lookup` or `approval_resume` handler call (the host's token, context or signal
    /// for that call is cancelled) and answers 500 `context deadline exceeded`; a handler that
    /// fails on its own once it has passed is answered the same. Hosts arm no timer of their own
    /// (no `deadline_ms` is passed). `0` means none.
    pub handler_deadline_ms: u64,
    /// How long the host may take to receive one request (seconds; default 15, at least 0.1, at
    /// most 86400).
    pub request_timeout_seconds: f64,
    /// SSE keepalive interval of the event stream in milliseconds (default 15 s): the longest a
    /// pull of the `events` handler waits (`wait_ms`), and the idle time after which Rust writes a
    /// `: keepalive` comment frame.
    pub keepalive_ms: u64,
}

/// Default request timeout in seconds (`server.validate_bind`, `server.handle_request`). It is
/// also the default handler deadline (`handler_deadline_ms`, which bounds `run`,
/// `approval_lookup` and `approval_resume`) of every SDK's agent HTTP server: this constant is the
/// only place that default lives; no SDK repeats it.
pub(super) const DEFAULT_REQUEST_TIMEOUT_SECONDS: f64 = 15.0;
/// Default SSE keepalive interval of the event stream, in seconds.
pub(super) const DEFAULT_KEEPALIVE_SECONDS: f64 = 15.0;

/// Longest handler timeout Rust accepts: 24 hours.
pub(super) const MAX_HANDLER_TIMEOUT_MS: u64 = 86_400_000;

impl BindSettings {
    /// Resolve the settings from an object of optional fields. `prefix` is the text that starts
    /// each validation message (`options.` or `server.validate_bind `).
    pub(super) fn parse(source: &Value, prefix: &str) -> Result<Self, String> {
        let text = |field: &str| -> Result<Option<String>, String> {
            match source.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) => Ok(Some(value.clone())),
                Some(_) => Err(crate::ffi::invalid_type(format!(
                    "{prefix}{field} must be a string"
                ))),
            }
        };
        let max_body_bytes =
            match source.get("max_body_bytes") {
                None | Some(Value::Null) => super::DEFAULT_HTTP_MAX_BODY_BYTES,
                Some(value) => usize::try_from(value.as_u64().ok_or_else(|| {
                    format!("{prefix}max_body_bytes must be a non-negative integer")
                })?)
                .map_err(|_| format!("{prefix}max_body_bytes exceeds the platform limit"))?,
            };
        let webhook_timeout_seconds = match source.get("webhook_timeout_seconds") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_f64().ok_or_else(|| {
                crate::ffi::invalid_argument(format!(
                    "{prefix}webhook_timeout_seconds must be a number"
                ))
            })?),
        };
        let webhook_max_redirects = match source.get("webhook_max_redirects") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64().ok_or_else(|| {
                format!("{prefix}webhook_max_redirects must be a non-negative integer")
            })?),
        };
        let port = match source.get("port") {
            None | Some(Value::Null) => 8000,
            Some(value) => value
                .as_u64()
                .filter(|port| *port <= u64::from(u16::MAX))
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(format!(
                        "{prefix}port must be an integer between 0 and 65535"
                    ))
                })?,
        };
        let request_timeout_seconds = match source.get("request_timeout_seconds") {
            None | Some(Value::Null) => DEFAULT_REQUEST_TIMEOUT_SECONDS,
            Some(value) => value
                .as_f64()
                .filter(|seconds| seconds.is_finite())
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(format!(
                        "{prefix}request_timeout_seconds must be a finite number"
                    ))
                })?
                .max(0.1),
        };
        if request_timeout_seconds > MAX_TIMEOUT_SECONDS {
            return Err(crate::ffi::invalid_argument(format!(
                "{prefix}request_timeout_seconds must be at most {}",
                MAX_TIMEOUT_SECONDS
            )));
        }
        // Omitted: the default deadline (the request timeout). Given: a hard bound, 0 for none.
        let (handler_timeout_ms, handler_deadline_ms) = match source.get("handler_timeout_ms") {
            None | Some(Value::Null) => (0, (request_timeout_seconds * 1000.0).ceil() as u64),
            Some(value) => (
                value
                    .as_u64()
                    .filter(|ms| *ms <= MAX_HANDLER_TIMEOUT_MS)
                    .ok_or_else(|| {
                        format!(
                            "{prefix}handler_timeout_ms must be an integer between 0 and {MAX_HANDLER_TIMEOUT_MS} (0 disables the handler timeout)"
                        )
                    })?,
                0,
            ),
        };
        let keepalive_seconds = match source.get("keepalive_seconds") {
            None | Some(Value::Null) => DEFAULT_KEEPALIVE_SECONDS,
            Some(value) => match value.as_f64() {
                Some(0.0) => DEFAULT_KEEPALIVE_SECONDS,
                Some(seconds) if seconds.is_finite() && seconds > 0.0 && seconds <= 86_400.0 => {
                    seconds
                }
                _ => {
                    return Err(crate::ffi::invalid_argument(format!(
                        "{prefix}keepalive_seconds must be a number above 0 and at most 86400 (0 or omitted selects 15)"
                    )))
                }
            },
        };
        Ok(Self {
            handler_deadline_ms,
            request_timeout_seconds,
            keepalive_ms: ((keepalive_seconds * 1000.0).ceil() as u64).max(1),
            max_body_bytes,
            public_base_url: text("public_base_url")?.filter(|url| !url.is_empty()),
            webhook_url: text("webhook_url")?.filter(|url| !url.is_empty()),
            webhook_timeout_seconds,
            webhook_max_redirects,
            host: text("host")?.unwrap_or_else(|| "127.0.0.1".into()),
            port,
            handler_timeout_ms,
        })
    }

    /// The resolved values a host needs to bind and to arm its timers.
    pub(super) fn to_json(&self) -> Value {
        json!({
            "host": self.host,
            "port": self.port,
            "max_body_bytes": self.max_body_bytes,
            "public_base_url": self.public_base_url,
            "webhook_url": self.webhook_url,
            "handler_timeout_ms": self.handler_timeout_ms,
            "handler_deadline_ms": self.handler_deadline_ms,
            "request_timeout_seconds": self.request_timeout_seconds,
            "keepalive_seconds": self.keepalive_ms as f64 / 1000.0,
        })
    }
}

struct Options {
    auth_token: Option<String>,
    bind: BindSettings,
    /// The `stream` handler yields agent `StreamEvent`s: Rust frames SSE items in the
    /// `StreamEvent` shape (`server.stream_record` source `stream_event`) instead of `agent`.
    stream_events: bool,
    /// Test-only: let the approval webhook reach loopback and private addresses.
    allow_private_webhooks: bool,
    /// The host writes raw HTTP/1.1 bytes to its socket: Rust adds the serialised `wire` text to
    /// the response and to every sink call (status line and headers, chunked NDJSON frames).
    wire: bool,
}

impl Options {
    /// The options of a request; a refused option or bind is an `invalid_argument` error.
    fn parse(args: &Value) -> Result<Self, String> {
        Self::parse_fields(args).map_err(super::invalid_argument)
    }

    fn parse_fields(args: &Value) -> Result<Self, String> {
        let options = match args.get("options") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(value @ Value::Object(_)) => value.clone(),
            Some(_) => return Err(crate::ffi::invalid_type("options must be an object")),
        };
        let auth_token = match options.get("auth_token") {
            None | Some(Value::Null) => None,
            // an empty token, or one no header could carry, is a configuration error
            Some(Value::String(value)) => {
                check_http_auth_token(value)
                    .map_err(|problem| format!("options.auth_token {problem}"))?;
                Some(value.clone())
            }
            Some(_) => {
                return Err(crate::ffi::invalid_type(
                    "options.auth_token must be a string",
                ))
            }
        };
        let flag = |field: &str| match options.get(field) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(crate::ffi::invalid_type(format!(
                "options.{field} must be a boolean"
            ))),
        };
        let stream_events = flag("stream_events")?;
        let allow_private_webhooks = flag("allow_private_webhooks")?;
        let wire = flag("wire")?;
        let bind = BindSettings::parse(&options, "options.")?;
        // The bind policy of `server.validate_bind`: serving beyond loopback needs a token.
        validate_http_server_bind(&bind.host, auth_token.is_some())?;
        Ok(Self {
            auth_token,
            bind,
            stream_events,
            allow_private_webhooks,
            wire,
        })
    }
}

struct Request<'a> {
    method: &'a str,
    target: &'a str,
    /// HTTP/1.1 (`http_version` absent or `HTTP/1.1`) rather than HTTP/1.0.
    http11: bool,
    headers: Vec<(String, String)>,
    /// The body bytes, from `body` (text) or `body_base64`.
    body: Vec<u8>,
}

/// One header value: a string, or an array of strings for a repeated header.
fn push_header_values(
    headers: &mut Vec<(String, String)>,
    name: &str,
    value: &Value,
) -> Result<(), String> {
    match value {
        Value::String(text) => headers.push((name.to_ascii_lowercase(), text.clone())),
        Value::Array(items) => {
            for item in items {
                let text = item.as_str().ok_or_else(|| {
                    crate::ffi::invalid_type("header values must be strings or arrays of strings")
                })?;
                headers.push((name.to_ascii_lowercase(), text.to_owned()));
            }
        }
        _ => {
            return Err(crate::ffi::invalid_type(
                "header values must be strings or arrays of strings",
            ))
        }
    }
    Ok(())
}

/// Parse `headers`: an object of name to string or string array, or a list of `{name, value}`
/// objects or `[name, value]` pairs in wire order (the shape of a raw header list).
fn parse_headers(value: Option<&Value>) -> Result<Vec<(String, String)>, String> {
    let mut headers = Vec::new();
    match value {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (name, value) in map {
                push_header_values(&mut headers, name, value)?;
            }
        }
        Some(Value::Array(entries)) => {
            for entry in entries {
                let (name, value) = match entry {
                    Value::Object(object) => (
                        object.get("name").and_then(Value::as_str),
                        object.get("value"),
                    ),
                    Value::Array(pair) if pair.len() == 2 => (pair[0].as_str(), pair.get(1)),
                    _ => (None, None),
                };
                let (Some(name), Some(value)) = (name, value) else {
                    return Err(crate::ffi::invalid_argument(
                        "header list entries must be {name, value} objects or [name, value] pairs",
                    ));
                };
                push_header_values(&mut headers, name, value)?;
            }
        }
        Some(_) => {
            return Err(crate::ffi::invalid_type(
                "headers must be an object or a list of headers",
            ))
        }
    }
    Ok(headers)
}

impl<'a> Request<'a> {
    fn parse(args: &'a Value) -> Result<Self, String> {
        let method = args
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_argument("server.handle_request requires method"))?;
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_argument("server.handle_request requires target"))?;
        Self::with_parts(method, target, args)
    }

    /// The headers and body of a request whose method and target are not needed (a failure the
    /// host reports before any request is routed).
    fn from_transport(args: &'a Value) -> Result<Self, String> {
        Self::with_parts("", "", args)
    }

    fn with_parts(method: &'a str, target: &'a str, args: &'a Value) -> Result<Self, String> {
        let text_body = match args.get("body") {
            None | Some(Value::Null) => None,
            Some(Value::String(body)) => Some(body),
            Some(_) => return Err(crate::ffi::invalid_type("body must be a string")),
        };
        let base64_body = match args.get("body_base64") {
            None | Some(Value::Null) => None,
            Some(Value::String(body)) => Some(body),
            Some(_) => return Err(crate::ffi::invalid_type("body_base64 must be a string")),
        };
        let body = match (text_body, base64_body) {
            (Some(_), Some(_)) => {
                return Err(crate::ffi::invalid_argument(
                    "provide body or body_base64, not both",
                ))
            }
            (Some(text), None) => text.as_bytes().to_vec(),
            (None, Some(encoded)) => {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|error| format!("body_base64 is not valid base64: {error}"))?
            }
            (None, None) => Vec::new(),
        };
        let http11 = match args.get("http_version") {
            None | Some(Value::Null) => true,
            Some(Value::String(version)) if version == "HTTP/1.1" => true,
            Some(Value::String(version)) if version == "HTTP/1.0" => false,
            Some(_) => {
                return Err(crate::ffi::invalid_argument(
                    "http_version must be \"HTTP/1.1\" or \"HTTP/1.0\"",
                ))
            }
        };
        Ok(Self {
            method,
            target,
            http11,
            headers: parse_headers(args.get("headers"))?,
            body,
        })
    }

    /// The first value of a header, matched case-insensitively. A repeated header uses its first
    /// value; the one exception is `Content-Length` (see [`Request::content_length`]).
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every value of a header, one per header line.
    fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

struct Server<'a> {
    host: &'a dyn HostCall,
    options: Options,
    registered: Option<HashSet<String>>,
    notify: Notify<'a>,
    /// When Rust took the request: the start of `handler_timeout_ms`.
    started: Instant,
}

fn registered_handlers(args: &Value) -> Result<Option<HashSet<String>>, String> {
    match args.get("registered_handlers") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| {
                name.as_str().map(str::to_owned).ok_or_else(|| {
                    crate::ffi::invalid_type("registered_handlers must be an array of strings")
                })
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err(crate::ffi::invalid_type(
            "registered_handlers must be an array of strings",
        )),
    }
}

/// `{status, reason_phrase, headers, body, streaming: false}` from a `server.response_plan` result.
fn plain_response(plan: &Value) -> Value {
    let mut response = json!({
        "status": plan["status"],
        "reason_phrase": plan["reason_phrase"],
        "headers": {
            "Content-Type": plan["content_type"],
            "Connection": plan["connection"],
        },
        "body": plan["body"],
        "streaming": false,
    });
    if let Some(allow) = plan.get("allow") {
        response["headers"]["Allow"] = allow.clone();
    }
    response
}

/// The browser guard's refusal (`ish_engine::http_api::guard_request`) in this server's error
/// shape, `{"error": message}`.
/// A 503 of a busy server (every connection or event-stream slot taken): the same body as the
/// session server's, `{"code": "invalid_request", "error": message}`.
pub(super) fn busy_response(message: &str) -> Result<Value, String> {
    Ok(plain_response(&json!({
        "status": 503,
        "reason_phrase": "Service Unavailable",
        "content_type": "application/json; charset=utf-8",
        "connection": "close",
        "body": crate::http_server::format_json_response_body(
            &ish_data_plane::events::UiError::invalid_request(message).to_body()
        )?,
    })))
}

pub(super) fn guard_response(status: u16, message: &str) -> Result<Value, String> {
    let reason_phrase = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        417 => "Expectation Failed",
        503 => "Service Unavailable",
        _ => "Error",
    };
    Ok(plain_response(&json!({
        "status": status,
        "reason_phrase": reason_phrase,
        "content_type": "application/json; charset=utf-8",
        "connection": "close",
        "body": crate::http_server::format_json_response_body(&json!({"error": message}))?,
    })))
}

/// The address the browser guard compares a request's Host with: the bind host (`localhost` is
/// loopback; a name that is not an IP is judged non-loopback, which needs a token) and the port.
/// The listener passes the bound port in the options; an operation called with port 0 accepts any
/// port on a loopback name.
fn guard_address(bind: &BindSettings) -> SocketAddr {
    let host = bind.host.trim_matches(|c| c == '[' || c == ']');
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    };
    SocketAddr::new(ip, u16::try_from(bind.port).unwrap_or(0))
}

/// Whether a request runs the agent or changes state: `run`, `stream` (any method, `GET
/// /stream?prompt=` included) and `approval_resume`. Health, events and approval lookup read.
fn request_acts(method: &str, target: &str) -> bool {
    match plan_http_route(method, target, b"", "") {
        Ok(route) => !matches!(
            route.get("action").and_then(Value::as_str),
            Some("health" | "events" | "approval_lookup" | "not_found" | "method_not_allowed")
        ),
        Err(_) => true,
    }
}

/// Whether a request is an event stream (`/stream`, `/events`), routed as Rust routes it, so the
/// listener reserves a stream slot for it whatever spelling of the path reached it.
pub(super) fn opens_stream(method: &str, target: &str) -> bool {
    plan_http_route(method, target, b"", "").is_ok_and(|route| {
        matches!(
            route.get("action").and_then(Value::as_str),
            Some("stream" | "events")
        )
    })
}

fn outcome_response(outcome: &str, args: Value) -> Result<Value, String> {
    Ok(plain_response(&response_plan(outcome, &args)?))
}

fn status_response(status: u16, error: &str) -> Result<Value, String> {
    Ok(plain_response(&response_plan_for_status(
        i64::from(status),
        &json!({"error": error}),
    )?))
}

/// Transport and host failures the host reports instead of a response. Rust owns the status,
/// the headers and the message, so every host answers the same way.
#[derive(Clone, Copy, PartialEq)]
enum TransportFact {
    BodyExceededLimit,
    BodyReadTimeout,
    BodyReadError,
    BodyNotUtf8,
    HandlerFailed,
    HandlerCancelled,
    HandlerTimeout,
}

impl TransportFact {
    fn parse(kind: &str) -> Option<Self> {
        Some(match kind {
            "body_exceeded_limit" => Self::BodyExceededLimit,
            "body_read_timeout" => Self::BodyReadTimeout,
            "body_read_error" => Self::BodyReadError,
            "body_not_utf8" => Self::BodyNotUtf8,
            "handler_failed" => Self::HandlerFailed,
            "handler_cancelled" => Self::HandlerCancelled,
            "handler_timeout" => Self::HandlerTimeout,
            _ => return None,
        })
    }

    /// Facts about reading the request body are answered only after the client authenticates,
    /// like an observed oversize body. Handler facts concern a request that was already accepted.
    fn concerns_the_body(self) -> bool {
        matches!(
            self,
            Self::BodyExceededLimit
                | Self::BodyReadTimeout
                | Self::BodyReadError
                | Self::BodyNotUtf8
        )
    }

    fn response(self) -> Result<Value, String> {
        match self {
            Self::BodyExceededLimit => outcome_response("request_too_large", json!({})),
            Self::BodyReadTimeout => outcome_response("timeout", json!({})),
            Self::BodyReadError => outcome_response(
                "bad_request",
                json!({"error": "Failed to read request body"}),
            ),
            Self::BodyNotUtf8 => outcome_response(
                "bad_request",
                json!({"error": "Request body is not valid UTF-8"}),
            ),
            Self::HandlerFailed => outcome_response("internal_error", json!({})),
            Self::HandlerCancelled => outcome_response("cancelled", json!({})),
            Self::HandlerTimeout => outcome_response("handler_timeout", json!({})),
        }
    }
}

pub(super) fn handle_request_with(
    args: &Value,
    host: &dyn HostCall,
    notify: Notify<'_>,
) -> Result<Value, String> {
    let registered = registered_handlers(args)?;
    // A transport failure the host already knows about (a read timeout, a framing error, a body
    // over the limit) is turned into its canonical response without routing anything.
    let mut fact = None;
    if let Some(failure) = args.get("transport_error").filter(|value| !value.is_null()) {
        match (failure.get("kind"), failure.get("outcome")) {
            (Some(kind), None) => {
                fact = Some(
                    kind.as_str().and_then(TransportFact::parse).ok_or_else(|| crate::ffi::invalid_argument("transport_error.kind must be body_exceeded_limit, body_read_timeout, body_read_error, body_not_utf8, handler_failed, handler_cancelled or handler_timeout"))?,
                );
                if failure
                    .get("detail")
                    .is_some_and(|detail| !detail.is_null() && !detail.is_string())
                {
                    return Err(crate::ffi::invalid_type(
                        "transport_error.detail must be a string",
                    ));
                }
            }
            (None, Some(_)) => {
                let outcome = failure
                    .get("outcome")
                    .and_then(Value::as_str)
                    .filter(|outcome| {
                        matches!(*outcome, "timeout" | "bad_request" | "request_too_large")
                    })
                    .ok_or_else(|| crate::ffi::invalid_argument("transport_error.outcome must be timeout, bad_request or request_too_large"))?;
                let message = failure.get("message").and_then(Value::as_str).unwrap_or("");
                return Ok(
                    json!({"response": outcome_response(outcome, json!({"error": message}))?}),
                );
            }
            _ => {
                return Err(crate::ffi::invalid_argument(
                    "transport_error needs exactly one of kind or outcome",
                ))
            }
        }
    }
    let options = Options::parse(args)?;
    let resolved = options.bind.to_json();
    if let Some(fact) = fact {
        let server = Server {
            host,
            options,
            registered,
            notify,
            started: Instant::now(),
        };
        let response = if fact.concerns_the_body() {
            // Order: authentication, then the declared length and framing, then the transport
            // fact. An unauthenticated client never learns the limit or how reading failed.
            let request = Request::from_transport(args)?;
            match server.precheck(&request) {
                Err(rejected) => rejected?,
                Ok(_) => fact.response()?,
            }
        } else {
            fact.response()?
        };
        let response = with_wire(response, server.options.wire);
        return Ok(json!({"response": response, "resolved": resolved}));
    }
    let request = Request::parse(args)?;
    let server = Server {
        host,
        options,
        registered,
        notify,
        started: Instant::now(),
    };
    let response = with_wire(server.respond(&request)?, server.options.wire);
    Ok(json!({"response": response, "resolved": resolved}))
}

/// A plain response with its HTTP/1.1 serialisation added as `wire` (option `wire`). A stream
/// response already carries its own: the tail still to write, or the whole stream.
fn with_wire(mut response: Value, wire: bool) -> Value {
    if wire && response.get("wire").is_none() {
        let body = response["body"].as_str().unwrap_or("");
        let mut text = format!(
            "HTTP/1.1 {} {}\r\n",
            response["status"],
            response["reason_phrase"].as_str().unwrap_or("")
        );
        if let Some(headers) = response["headers"].as_object() {
            for (name, value) in headers {
                text.push_str(&format!("{name}: {}\r\n", value.as_str().unwrap_or("")));
            }
        }
        text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        response["wire"] = json!(text);
    }
    response
}

impl Server<'_> {
    fn is_registered(&self, name: &str) -> bool {
        self.registered
            .as_ref()
            .is_none_or(|names| names.contains(name))
    }

    /// A handler failure becomes the server's response (an HTTP error, a failed stream), never the
    /// error of the native call: its text names no callback.
    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        self.map_failure(self.host.call(name, args))
    }

    /// The failure of a host handler call as this module sees it (see [`Self::call`]).
    fn map_failure(&self, result: Result<Value, String>) -> Result<Value, String> {
        result.map_err(|text| {
            let outcome = super::host_failure::outcome_of(&text);
            let text = ish_data_plane::callback_failure::strip_owned(text);
            match outcome {
                Some(outcome) if outcome.code == "approval_required" => {
                    format!("{APPROVAL_PREFIX}{}", Value::Object(outcome.details))
                }
                Some(outcome) if outcome.code == "stream_cancelled" => CANCELLED.to_string(),
                _ => text,
            }
        })
    }

    /// Call a request handler under the default deadline, which Rust alone times (see
    /// [`HostCall::call_with_deadline`]): a failure once the deadline has passed is
    /// [`DEADLINE_EXCEEDED`], whatever the host's text.
    fn call_with_deadline(&self, name: &str, args: Value) -> Result<Value, String> {
        // A handler that fails once the hard handler timeout is spent (the host cancelled it, or
        // it failed late) is that timeout, whatever its own message: answered 504.
        self.call_within_deadline(name, args).map_err(|message| {
            if self.timed_out()
                && !message.starts_with(APPROVAL_PREFIX)
                && !message.starts_with(super::completion::HANDLER_TIMEOUT_PREFIX)
            {
                format!(
                    "{} host handler '{name}' did not complete within {} ms",
                    super::completion::HANDLER_TIMEOUT_PREFIX,
                    self.options.bind.handler_timeout_ms
                )
            } else {
                message
            }
        })
    }

    fn call_within_deadline(&self, name: &str, args: Value) -> Result<Value, String> {
        let deadline = self.options.bind.handler_deadline_ms;
        if deadline == 0 {
            return self.call(name, &args);
        }
        let deadline = Duration::from_millis(deadline);
        let start = Instant::now();
        self.map_failure(
            self.host
                .call_with_deadline(name, &args, deadline, DEADLINE_EXCEEDED),
        )
        .map_err(|message| {
            // Rust's own deadline fired (the host abandoned the call), or the handler failed on
            // its own once the deadline had passed: both are the deadline.
            let passed = message == DEADLINE_EXCEEDED || start.elapsed() >= deadline;
            if passed
                && !message.starts_with(APPROVAL_PREFIX)
                && !message.starts_with(super::completion::HANDLER_TIMEOUT_PREFIX)
            {
                DEADLINE_EXCEEDED.to_owned()
            } else {
                message
            }
        })
    }

    /// True once the hard handler timeout (`handler_timeout_ms`) of this request is spent.
    /// The host's own record comes first: the listener's timer that cancelled the request is the
    /// one fact a cancellation failure is judged by (a second clock started elsewhere could still
    /// read under the limit when that failure arrives).
    fn timed_out(&self) -> bool {
        let limit = self.options.bind.handler_timeout_ms;
        limit > 0
            && (self.host.handler_timed_out()
                || self.started.elapsed() >= Duration::from_millis(limit))
    }

    /// An approval request in a handler's result or error, if any.
    fn approval_in(result: &Result<Value, String>) -> Option<Value> {
        match result {
            Ok(value) => value
                .as_object()
                .filter(|object| object.len() == 1)
                .and_then(|object| object.get("approval_required"))
                .cloned(),
            Err(message) => message
                .strip_prefix(APPROVAL_PREFIX)
                .and_then(|payload| serde_json::from_str::<Value>(payload).ok()),
        }
    }

    /// Plain `ish_invoke_json` has no host: a route that needs a handler cannot be served.
    fn require_host(&self, handler: &str) -> Result<(), String> {
        if self.host.attached() {
            Ok(())
        } else {
            Err(crate::ffi::invalid_argument(format!(
                "server.handle_request needs host handler '{handler}'; call it through ish_ffi_call_with_handlers"
            )))
        }
    }

    fn not_configured(&self, message: &str) -> Result<Value, String> {
        outcome_response("not_configured", json!({"error": message}))
    }

    /// Authentication, then the body framing, the declared length and the Expect header, then the
    /// browser guard (Host, Origin, Sec-Fetch-Site and a JSON Content-Type on a body, the same
    /// checks as `serve_http`), then the observed body length. `Ok` is the body framing the host
    /// reads by; `Err` is the response that refuses the request.
    fn precheck(&self, request: &Request<'_>) -> Result<HttpRequestBody, Result<Value, String>> {
        let token = self.options.auth_token.as_deref();
        let max = self.options.bind.max_body_bytes;
        // one Authorization header carrying the token, judged as `session_http` judges it
        if token.is_some_and(|token| !http_bearer_matches(&request.values("authorization"), token))
        {
            return Err(status_response(401, "Unauthorized"));
        }
        // every Transfer-Encoding and Content-Length header, judged as `session_http` judges them
        let framing = http_request_body_framing(
            request.http11,
            &request.values("transfer-encoding"),
            &request.values("content-length"),
        )
        .map_err(|(status, error)| status_response(status, &error))?;
        let declared = match framing {
            HttpRequestBody::Length(length) => length,
            HttpRequestBody::None | HttpRequestBody::Chunked => 0,
        };
        if u128::from(declared) > max as u128 {
            return Err(status_response(413, "Request body too large"));
        }
        http_expects_continue(&request.values("expect"))
            .map_err(|(status, error)| guard_response(status, &error))?;
        let has_body =
            declared > 0 || framing == HttpRequestBody::Chunked || !request.body.is_empty();
        if let Err((status, error)) = crate::engine::http_api::guard_request(
            &request.headers,
            has_body,
            guard_address(&self.options.bind),
            request_acts(request.method, request.target),
        ) {
            return Err(guard_response(status, &error.message));
        }
        if request.body.len() > max {
            // The observed body is over the limit whatever Content-Length claimed.
            let observed = i64::try_from(request.body.len()).unwrap_or(i64::MAX);
            return Err(match validate_http_request("", None, observed, max) {
                Err((status, error)) => status_response(status, &error),
                Ok(()) => {
                    Err("Rust accepted a request body that exceeded its configured limit".into())
                }
            });
        }
        Ok(framing)
    }

    fn respond(&self, request: &Request<'_>) -> Result<Value, String> {
        if let Err(rejected) = self.precheck(request) {
            return rejected;
        }
        let Ok(body) = std::str::from_utf8(&request.body) else {
            return TransportFact::BodyNotUtf8.response();
        };
        let route = match plan_http_route(
            request.method,
            request.target,
            body.as_bytes(),
            request.header("accept").unwrap_or(""),
        ) {
            Ok(route) => route,
            Err(message) => return outcome_response("bad_request", json!({"error": message})),
        };
        let text = |field: &str| route.get(field).and_then(Value::as_str).unwrap_or("");
        match route.get("action").and_then(Value::as_str).unwrap_or("") {
            "health" => outcome_response("health", json!({})),
            "not_found" => outcome_response("not_found", json!({"path": text("path")})),
            "method_not_allowed" => outcome_response("method_not_allowed", route.clone()),
            "run" => self.run(text("prompt")),
            "stream" => {
                if !self.is_registered("stream") {
                    return self.not_configured("Agent streaming is not configured");
                }
                self.require_host("stream")?;
                let ndjson = route.get("ndjson").and_then(Value::as_bool) == Some(true);
                self.stream(
                    "stream",
                    json!({"prompt": text("prompt"), "ndjson": ndjson}),
                    if ndjson { "ndjson" } else { "sse" },
                    match (ndjson, self.options.stream_events) {
                        (true, _) => None,
                        (false, true) => Some("stream_event"),
                        (false, false) => Some("agent"),
                    },
                    request,
                )
            }
            "events" => {
                // No event source: an empty event stream (200, the SSE head and no frame), the
                // same answer in every SDK. Python 0.1.2 answered this way; no caller could get
                // any event from the 501 of the other servers either.
                if self.is_registered("events") {
                    self.require_host("events")?;
                }
                self.stream(
                    "events",
                    json!({"topic": text("topic")}),
                    "sse",
                    Some("bus"),
                    request,
                )
            }
            "approval_lookup" => {
                if !self.is_registered("approval_lookup") {
                    return self.not_configured("Approval lookup is not configured");
                }
                self.require_host("approval_lookup")?;
                match self.call_with_deadline(
                    "approval_lookup",
                    json!({"snapshot_id": text("snapshot_id")}),
                ) {
                    Ok(result) => outcome_response("ok", json!({"data": result})),
                    Err(message)
                        if message.starts_with(super::completion::HANDLER_TIMEOUT_PREFIX) =>
                    {
                        TransportFact::HandlerTimeout.response()
                    }
                    Err(message) => outcome_response("lookup_error", json!({"error": message})),
                }
            }
            "approval_resume" => {
                if !self.is_registered("approval_resume") {
                    return self.not_configured("Approval resume is not configured");
                }
                self.require_host("approval_resume")?;
                let arguments = json!({
                    "snapshot_id": text("snapshot_id"),
                    "approved": route.get("approved").and_then(Value::as_bool).unwrap_or(false),
                    "feedback": route.get("feedback").cloned().unwrap_or(Value::Null),
                });
                let result = self.call_with_deadline("approval_resume", arguments);
                // A resumed run may stop at the next approval: answered like `run`'s.
                if let Some(details) = Self::approval_in(&result) {
                    return self.approval_required(&details);
                }
                match result {
                    Ok(result) => outcome_response("ok", json!({"data": result})),
                    Err(message)
                        if message.starts_with(super::completion::HANDLER_TIMEOUT_PREFIX) =>
                    {
                        TransportFact::HandlerTimeout.response()
                    }
                    Err(message) => outcome_response("resume_error", json!({"error": message})),
                }
            }
            other => outcome_response(
                "server_error",
                json!({"error": format!("Rust returned an unsupported HTTP route action '{other}'")}),
            ),
        }
    }

    fn run(&self, prompt: &str) -> Result<Value, String> {
        if !self.is_registered("run") {
            return self.not_configured("Agent run is not configured");
        }
        self.require_host("run")?;
        let result = self.call_with_deadline("run", json!({"prompt": prompt}));
        if let Some(details) = Self::approval_in(&result) {
            return self.approval_required(&details);
        }
        match result {
            Ok(result) => outcome_response("ok", json!({"data": result})),
            Err(message) => {
                if message.starts_with(super::completion::HANDLER_TIMEOUT_PREFIX) {
                    return TransportFact::HandlerTimeout.response();
                }
                if message == CANCELLED || super::is_cancellation_text(&message) {
                    // A cancelled run (the client left, or the handler deadline cancelled the
                    // token) is Rust's `cancelled` response, not a 500 carrying the sentinel.
                    return TransportFact::HandlerCancelled.response();
                }
                outcome_response("server_error", json!({"error": message}))
            }
        }
    }

    /// The 202 response for a run that needs approval, plus the optional host notification and
    /// the Rust-delivered webhook.
    fn approval_required(&self, details: &Value) -> Result<Value, String> {
        let server_error =
            |message: String| outcome_response("server_error", json!({"error": message}));
        // An approval that names no snapshot (missing, null or empty) cannot be resumed.
        let Some(snapshot_id) = details
            .get("snapshot_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return server_error("approval request is missing snapshot_id".into());
        };
        let reason = details.get("reason").and_then(Value::as_str).unwrap_or("");
        let action = details.get("action").cloned().unwrap_or(Value::Null);
        if self
            .registered
            .as_ref()
            .is_some_and(|names| names.contains("on_approval_required"))
        {
            // `message` is Rust's approval text, the message of the SDK's ApprovalRequired error.
            // `details` is the details object of the SDK's ApprovalRequired error, ready to use.
            let hook = json!({"snapshot_id": snapshot_id, "reason": reason, "action": action,
                              "message": ish_data_plane::host_error::approval_required_text(reason),
                              "details": {"kind": "approval_required", "snapshot_id": snapshot_id,
                                          "reason": reason, "action": action}});
            // The snapshot is stored: a failed notice must not cost the client its id.
            if let Err(message) = self.call("on_approval_required", &hook) {
                crate::warnings::ish_warn!("on_approval_required failed: {message}");
            }
        }
        let mut plan_request = json!({
            "snapshot_id": snapshot_id, "reason": reason, "action": action,
        });
        if let Some(base) = &self.options.bind.public_base_url {
            plan_request["public_base_url"] = json!(base);
        }
        let plan = response_plan("approval_required", &plan_request)?;
        if let Some(url) = &self.options.bind.webhook_url {
            let mut webhook = json!({
                "url": url,
                "host": self.options.bind.host,
                "port": self.options.bind.port,
                "snapshot_id": snapshot_id,
                "reason": reason,
                "action": action,
            });
            if let Some(base) = &self.options.bind.public_base_url {
                webhook["public_base_url"] = json!(base);
            }
            if let Some(timeout) = self.options.bind.webhook_timeout_seconds {
                webhook["timeout_seconds"] = json!(timeout);
            }
            if let Some(redirects) = self.options.bind.webhook_max_redirects {
                webhook["max_redirects"] = json!(redirects);
            }
            if self.options.allow_private_webhooks {
                webhook["allow_private_hosts"] = json!(true);
            }
            // The message names the webhook's host or address: for this log, not for the client.
            if let Err(message) = (self.notify)("server.notify_webhook", webhook) {
                crate::warnings::ish_warn!("approval webhook not sent: {message}");
            }
        }
        Ok(plain_response(&plan))
    }

    /// Open a stream handler, pull its items one at a time and frame them. With the response sink
    /// registered every frame is written as it is produced; otherwise the frames are returned.
    ///
    /// The pull contract is Rust's: `handler` (`stream` `{prompt, ndjson}` or `events` `{topic}`)
    /// opens the producer, then each [`STREAM_NEXT`] `{max_events: 1}` call answers as
    /// a Rust stream pull does, `{"events": [item], "done": bool}` (one pull contract for every
    /// Rust pull stream, [`super::stream::batch`]), and [`STREAM_CLOSE`] is called once after an opened producer ended (done,
    /// failed, or the client left). Rust asks for the next item only after the previous frame was
    /// written, so the host buffers nothing. A producer error ends the stream with an error frame
    /// (`event: error`, or an NDJSON error record), on every route.
    fn stream(
        &self,
        handler: &str,
        handler_args: Value,
        format: &str,
        source: Option<&str>,
        request: &Request<'_>,
    ) -> Result<Value, String> {
        // HTTP/1.0 has no transfer codings: its stream ends when the connection closes
        let http11 = request.http11;
        let closes =
            !http11 || crate::http_head::ends_connection(http11, &request.values("connection"));
        let mut plan = stream_plan(format)?;
        if closes {
            plan["connection"] = json!("close");
        }
        let headers = json!({
            "Content-Type": plan["content_type"],
            "Cache-Control": plan["cache_control"],
            "Connection": plan["connection"],
        });
        let sink = self
            .registered
            .as_ref()
            .is_some_and(|names| names.contains(RESPONSE_SINK));
        let mut frames: Vec<String> = Vec::new();
        let mut open = true;
        // Raw HTTP/1.1 (option `wire`): the stream head, NDJSON in chunked transfer coding, and the
        // tail; an SSE stream ends when the connection closes.
        let wire = self.options.wire;
        let chunked = wire && format == "ndjson" && http11;
        let head_wire = wire.then(|| crate::http_server::stream_head(&plan, chunked));
        let frame_wire = |frame: &str| {
            if chunked {
                format!("{:x}\r\n{frame}\r\n", frame.len())
            } else {
                frame.to_string()
            }
        };
        let mut wire_frames: Vec<String> = Vec::new();
        if sink {
            let mut head = json!({
                "kind": "head", "status": plan["status"],
                "reason_phrase": plan["reason_phrase"], "headers": headers,
            });
            if let Some(text) = &head_wire {
                head["wire"] = json!(text);
            }
            open = self.call(RESPONSE_SINK, &head).is_ok();
        }
        let mut write = |frame: String, open: &mut bool| {
            if !*open {
                return;
            }
            if sink {
                let mut call = json!({"kind": "frame", "data": frame});
                if wire {
                    call["wire"] = json!(frame_wire(&frame));
                }
                *open = self.call(RESPONSE_SINK, &call).is_ok();
            } else {
                if wire {
                    wire_frames.push(frame_wire(&frame));
                }
                frames.push(frame);
            }
        };
        let error_frame = |message: &str| {
            (message != CANCELLED)
                .then(|| {
                    format_stream_record(
                        format,
                        None,
                        Some("error"),
                        &json!({"error": message}),
                        None,
                    )
                    .ok()
                })
                .flatten()
        };
        // The event feed is long-lived: an idle interval is answered with a keepalive comment so
        // proxies keep the connection.
        let keepalive = (handler == "events" && format == "sse")
            .then(|| Duration::from_millis(self.options.bind.keepalive_ms));
        // An unregistered source yields nothing: the stream is the head alone.
        if open && self.is_registered(handler) && !self.timed_out() {
            match self.call(handler, &handler_args) {
                Err(message) => {
                    if let Some(frame) = error_frame(&message) {
                        write(frame, &mut open);
                    }
                }
                Ok(_) => {
                    self.pull(handler, format, source, keepalive, &mut |item| match item {
                        Pulled::Frame(frame) => {
                            write(frame, &mut open);
                            open
                        }
                        Pulled::Failed(message) => {
                            if let Some(frame) = error_frame(&message) {
                                write(frame, &mut open);
                            }
                            false
                        }
                    });
                    // The producer is released whatever ended the stream; its answer is not used.
                    let _ = self.call(STREAM_CLOSE, &json!({}));
                }
            }
        }
        let mut response = json!({
            "status": plan["status"],
            "reason_phrase": plan["reason_phrase"],
            "headers": headers,
            "body": frames.concat(),
            "frames": frames,
            "streaming": true,
            "delivered": sink,
        });
        if let Some(head) = head_wire {
            let tail = if chunked { "0\r\n\r\n" } else { "" };
            response["wire"] = json!(if sink {
                tail.to_string()
            } else {
                format!("{head}{}{tail}", wire_frames.concat())
            });
        }
        Ok(response)
    }

    /// Pull items with [`STREAM_NEXT`] until the producer is done, fails, the hard handler timeout
    /// is spent or `deliver` returns false. Each pull runs on a scoped worker so that an idle event
    /// feed still gets its keepalive comment every `keepalive`; the next pull starts only after the
    /// previous item was delivered.
    fn pull(
        &self,
        handler: &str,
        format: &str,
        source: Option<&str>,
        keepalive: Option<Duration>,
        deliver: &mut dyn FnMut(Pulled) -> bool,
    ) {
        let host = self.host;
        std::thread::scope(|scope| {
            let (ask, asked) = std::sync::mpsc::channel::<()>();
            let (answer, answers) = std::sync::mpsc::channel::<Result<Value, String>>();
            #[cfg(test)]
            if tests::NO_PULL_THREAD.get() {
                deliver(Pulled::Failed(
                    "failed to start ish-http-pull thread: none left".into(),
                ));
                return;
            }
            let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                while asked.recv().is_ok() {
                    let result = host
                        .call(STREAM_NEXT, &json!({"max_events": 1}))
                        .map_err(ish_data_plane::callback_failure::strip_owned);
                    if answer.send(result).is_err() {
                        break;
                    }
                }
            });
            if let Err(error) = worker {
                deliver(Pulled::Failed(format!(
                    "failed to start ish-http-pull thread: {error}"
                )));
                return;
            }
            let mut last_frame = Instant::now();
            loop {
                if self.timed_out() || ask.send(()).is_err() {
                    break;
                }
                let result = loop {
                    let Some(interval) = keepalive else {
                        break answers.recv().ok();
                    };
                    match answers.recv_timeout(interval.saturating_sub(last_frame.elapsed())) {
                        Ok(result) => break Some(result),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            last_frame = Instant::now();
                            if !deliver(Pulled::Frame(crate::http_server::format_sse_comment(
                                "keepalive",
                            ))) {
                                break None;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
                    }
                };
                let Some(result) = result else { break };
                // One pull answers like a Rust stream pull: {"events": [item], "done": bool}.
                let batch = result.and_then(|value| {
                    let (events, done) = super::stream::batch(value).map_err(|error| {
                        format!("the {handler} producer's {STREAM_NEXT}: {error}")
                    })?;
                    let frames = events
                        .iter()
                        .map(|event| format_stream_record(format, None, source, event, None))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok((frames, done))
                });
                match batch {
                    Ok((frames, done)) => {
                        let mut open = true;
                        for frame in frames {
                            last_frame = Instant::now();
                            if !deliver(Pulled::Frame(frame)) {
                                open = false;
                                break;
                            }
                        }
                        if done || !open {
                            break;
                        }
                    }
                    Err(message) => {
                        deliver(Pulled::Failed(message));
                        break;
                    }
                }
            }
            // Dropping `ask` ends the worker once its pull (if any) returns.
            drop(ask);
        });
    }
}

/// One step of [`Server::pull`].
enum Pulled {
    Frame(String),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    /// The requests of these tests come from a well-behaved local client: `Host` names the
    /// server and a body is JSON. Unless a request has its own, both headers are added to an
    /// object or list of headers (any other `headers` value is left as it is), so the tests
    /// below exercise what follows the browser guard; the guard's own tests call
    /// [`super::handle_request_with`] and [`super::admit_request`] directly.
    fn local(args: &Value) -> Value {
        let mut args = args.clone();
        let has = |headers: &Value, wanted: &str| match headers {
            Value::Object(map) => map.keys().any(|name| name.eq_ignore_ascii_case(wanted)),
            Value::Array(entries) => entries.iter().any(|entry| {
                entry
                    .get("name")
                    .or_else(|| entry.get(0))
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
            }),
            _ => true,
        };
        let headers = match args.get("headers") {
            None | Some(Value::Null) => json!({}),
            Some(headers) => headers.clone(),
        };
        let mut headers = headers;
        for (name, value) in [("Host", "localhost"), ("Content-Type", "application/json")] {
            if has(&headers, name) {
                continue;
            }
            match &mut headers {
                Value::Object(map) => {
                    map.insert(name.into(), json!(value));
                }
                Value::Array(entries) => entries.push(json!([name, value])),
                _ => {}
            }
        }
        if let Some(object) = args.as_object_mut() {
            object.insert("headers".into(), headers);
        }
        args
    }

    fn handle_request_with(
        args: &Value,
        host: &dyn HostCall,
        notify: Notify<'_>,
    ) -> Result<Value, String> {
        super::handle_request_with(&local(args), host, notify)
    }

    fn admit_request(args: &Value) -> Result<Value, String> {
        super::admit_request(&local(args))
    }

    type Answer = Box<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

    struct Mock {
        calls: Mutex<Vec<(String, Value)>>,
        answer: Answer,
        attached: bool,
    }

    impl Mock {
        fn new(
            answer: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                answer: Box::new(answer),
                attached: true,
            }
        }

        fn names(&self) -> Vec<String> {
            self.calls
                .lock()
                .iter()
                .map(|(name, _)| name.clone())
                .collect()
        }
    }

    impl HostCall for Mock {
        fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
            self.calls.lock().push((name.to_owned(), args.clone()));
            (self.answer)(name, args)
        }

        fn attached(&self) -> bool {
            self.attached
        }
    }

    /// A host whose own timers fired: the hard handler timeout (`handler_timed_out`) and the
    /// default deadline (`call_with_deadline` fails with the deadline error) at once.
    struct TimerFired(Mock);

    impl HostCall for TimerFired {
        fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
            self.0.call(name, args)
        }

        fn call_with_deadline(
            &self,
            name: &str,
            args: &Value,
            _deadline: Duration,
            deadline_error: &str,
        ) -> Result<Value, String> {
            let _ = self.0.call(name, args);
            Err(deadline_error.to_owned())
        }

        fn handler_timed_out(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_failure_is_judged_by_the_timer_that_fired_not_by_elapsed_time() {
        // The handler fails at once, long before either bound by any clock of this request: the
        // listener's timer that cancelled it is what makes it the timeout or the deadline.
        let host = TimerFired(Mock::new(|_, _| Err("aborted".into())));
        let timed_out = handle_request_with(
            &with(
                post("/run", r#"{"prompt":"p"}"#),
                "options",
                json!({"handler_timeout_ms": 60000}),
            ),
            &host,
            &no_webhook,
        )
        .unwrap()["response"]
            .clone();
        assert_eq!(timed_out["status"], 504, "{timed_out}");
        let deadline = handle_request_with(
            &with(
                get("/v1/approvals/s1"),
                "options",
                json!({"request_timeout_seconds": 60}),
            ),
            &host,
            &no_webhook,
        )
        .unwrap()["response"]
            .clone();
        assert_eq!(
            body_json(&deadline),
            json!({"error": "context deadline exceeded"})
        );
    }

    fn no_webhook(_: &str, _: Value) -> Result<Value, String> {
        panic!("no webhook expected")
    }

    fn serve(host: &Mock, request: Value) -> Value {
        handle_request_with(&request, host, &no_webhook).unwrap()["response"].clone()
    }

    fn get(path: &str) -> Value {
        json!({"method": "GET", "target": path})
    }

    fn post(path: &str, body: &str) -> Value {
        json!({"method": "POST", "target": path, "body": body})
    }

    fn with(mut request: Value, field: &str, value: Value) -> Value {
        request[field] = value;
        request
    }

    fn body_json(response: &Value) -> Value {
        serde_json::from_str(response["body"].as_str().unwrap()).unwrap()
    }

    fn quiet() -> Mock {
        Mock::new(|name, _| Err(format!("unexpected handler {name}")))
    }

    #[test]
    fn health_and_unknown_paths_need_no_host() {
        let host = quiet();
        let health = serve(&host, get("/health"));
        assert_eq!(health["status"], 200);
        assert_eq!(health["reason_phrase"], "OK");
        assert_eq!(body_json(&health), json!({"status": "ok"}));
        assert_eq!(
            health["headers"]["Content-Type"],
            "application/json; charset=utf-8"
        );
        assert_eq!(health["headers"]["Connection"], "close");
        assert_eq!(health["streaming"], false);
        let missing = serve(&host, get("/nope?x=1"));
        assert_eq!(missing["status"], 404);
        assert_eq!(
            body_json(&missing),
            json!({"error": "Path '/nope' not found"})
        );
        assert!(host.names().is_empty());
        // Plain `ish_invoke_json` has no host and still answers these.
        let response = handle_request_with(
            &get("/health"),
            &super::super::host_ops::NoHost,
            &no_webhook,
        )
        .unwrap();
        assert_eq!(response["response"]["status"], 200);
    }

    #[test]
    fn run_calls_the_host_and_wraps_its_result() {
        let host = Mock::new(|name, args| {
            assert_eq!(name, "run");
            Ok(json!({"answer": args["prompt"]}))
        });
        let response = serve(&host, post("/run", r#"{"prompt":"hello"}"#));
        assert_eq!(response["status"], 200);
        assert_eq!(body_json(&response), json!({"answer": "hello"}));
        // Rust times the default handler deadline itself: the call carries no deadline.
        assert_eq!(host.calls.lock()[0].1, json!({"prompt": "hello"}));
        let empty = serve(&host, post("/run", ""));
        assert_eq!(body_json(&empty), json!({"answer": ""}));
    }

    #[test]
    fn a_failing_run_is_a_500_and_a_missing_run_handler_is_a_501() {
        let failing = Mock::new(|_, _| Err("model exploded".into()));
        let response = serve(&failing, post("/run", "{}"));
        assert_eq!(response["status"], 500);
        assert_eq!(body_json(&response), json!({"error": "model exploded"}));
        let host = quiet();
        let absent = serve(
            &host,
            with(post("/run", "{}"), "registered_handlers", json!(["stream"])),
        );
        assert_eq!(absent["status"], 501);
        assert_eq!(
            body_json(&absent),
            json!({"error": "Agent run is not configured"})
        );
        assert!(host.names().is_empty());
    }

    #[test]
    fn without_a_host_a_handler_route_is_a_call_error() {
        let error = handle_request_with(
            &post("/run", "{}"),
            &super::super::host_ops::NoHost,
            &no_webhook,
        )
        .unwrap_err();
        assert!(error.contains("needs host handler 'run'"), "{error}");
    }

    #[test]
    fn invalid_route_bodies_are_400_responses() {
        let host = quiet();
        for body in ["not json", "[]"] {
            let response = serve(&host, post("/run", body));
            assert_eq!(response["status"], 400, "{body}");
            assert!(body_json(&response)["error"].is_string());
        }
        assert!(host.names().is_empty());
    }

    #[test]
    fn auth_is_enforced_before_routing() {
        let host = Mock::new(|_, _| Ok(json!("ok")));
        let options = json!({"auth_token": "s3cret"});
        let denied = serve(&host, with(get("/health"), "options", options.clone()));
        assert_eq!(denied["status"], 401);
        assert_eq!(body_json(&denied), json!({"error": "Unauthorized"}));
        let wrong = with(
            with(get("/health"), "options", options.clone()),
            "headers",
            json!({"Authorization": "Bearer nope"}),
        );
        assert_eq!(serve(&host, wrong)["status"], 401);
        let right = with(
            with(get("/health"), "options", options.clone()),
            "headers",
            json!({"authorization": "Bearer s3cret"}),
        );
        assert_eq!(serve(&host, right)["status"], 200);
        // The token is checked before the body is routed or a handler is called.
        let run = with(
            with(post("/run", "{}"), "options", options),
            "headers",
            json!({"Authorization": ["Bearer wrong"]}),
        );
        assert_eq!(serve(&host, run)["status"], 401);
        assert!(host.names().is_empty());
    }

    #[test]
    fn body_limits_and_framing_follow_the_shared_policy() {
        let host = Mock::new(|_, _| Ok(json!("ok")));
        let small = json!({"max_body_bytes": 10});
        let declared = with(
            with(post("/run", "{}"), "options", small.clone()),
            "headers",
            json!({"Content-Length": "999"}),
        );
        let response = serve(&host, declared);
        assert_eq!(response["status"], 413);
        assert_eq!(
            body_json(&response),
            json!({"error": "Request body too large"})
        );
        // A body over the limit is refused even when Content-Length lied.
        let observed = with(
            post("/run", r#"{"prompt":"much longer than ten bytes"}"#),
            "options",
            small.clone(),
        );
        assert_eq!(serve(&host, observed)["status"], 413);
        let within = with(post("/run", "{}"), "options", small);
        assert_eq!(serve(&host, within)["status"], 200);
        let bad_length = with(
            post("/run", "{}"),
            "headers",
            json!({"Content-Length": "-1"}),
        );
        let response = serve(&host, bad_length);
        assert_eq!(response["status"], 400);
        assert_eq!(
            body_json(&response),
            json!({"error": "Invalid Content-Length"})
        );
        let gzip = with(
            post("/run", "{}"),
            "headers",
            json!({"Transfer-Encoding": "gzip"}),
        );
        assert_eq!(serve(&host, gzip)["status"], 400);
        let both = with(
            post("/run", "{}"),
            "headers",
            json!({"Transfer-Encoding": "chunked", "Content-Length": "2"}),
        );
        assert_eq!(serve(&host, both)["status"], 400);
        let chunked = with(
            post("/run", "{}"),
            "headers",
            json!({"Transfer-Encoding": "chunked"}),
        );
        assert_eq!(serve(&host, chunked)["status"], 200);
    }

    /// Every Transfer-Encoding and Content-Length header is judged, not only the first: the shapes
    /// `session_http` refuses are refused here too, by `server.handle_request` and by
    /// `server.admit_request` (the head-only check a socket host makes before reading the body).
    #[test]
    fn every_framing_header_is_judged_as_the_session_server_judges_it() {
        let host = Mock::new(|_, _| Ok(json!("ok")));
        let request = |headers: Value| with(post("/run", "{}"), "headers", headers);
        let refused = [
            json!({"transfer-encoding": ["chunked", "chunked"]}),
            json!({"transfer-encoding": ["chunked", "identity"]}),
            json!({"transfer-encoding": ["chunked", ""]}),
            json!({"transfer-encoding": "chunked, identity"}),
            json!({"transfer-encoding": "chunked,"}),
            json!({"transfer-encoding": ""}),
            json!({"transfer-encoding": "chunked", "content-length": "2"}),
            json!({"content-length": ["2", "3"]}),
            json!({"content-length": ["2", "02"]}),
            json!({"content-length": "2, 2"}),
            json!({"content-length": "+2"}),
            // only spaces and tabs are optional whitespace around a value
            json!({"transfer-encoding": "\u{b}chunked"}),
            json!({"transfer-encoding": "\u{a0}chunked"}),
            json!({"content-length": "\u{c}2"}),
            json!({"content-length": "\u{85}2"}),
        ];
        for headers in refused {
            let response = serve(&host, request(headers.clone()));
            assert_eq!(response["status"], 400, "{headers}");
            let admission = admit_request(&json!({
                "method": "POST", "target": "/run", "headers": headers.clone(),
            }))
            .unwrap();
            assert_eq!(admission["admitted"], false, "{headers}");
            assert_eq!(admission["response"]["status"], 400, "{headers}");
        }
        for headers in [
            json!({"transfer-encoding": "Chunked"}),
            json!({"content-length": ["2", " 2"]}),
        ] {
            assert_eq!(
                serve(&host, request(headers.clone()))["status"],
                200,
                "{headers}"
            );
        }
        // HTTP/1.0 has no transfer codings; an expectation other than 100-continue is 417
        let admit = |extra: Value| {
            let mut args = json!({"method": "POST", "target": "/run", "headers": {"transfer-encoding": "chunked"}});
            for (key, value) in extra.as_object().unwrap() {
                args[key] = value.clone();
            }
            admit_request(&args).unwrap()
        };
        let old = admit(json!({"http_version": "HTTP/1.0"}));
        assert_eq!(
            (old["admitted"].clone(), old["response"]["status"].clone()),
            (json!(false), json!(400))
        );
        let expect = admit(json!({"headers": {"content-length": "2", "expect": "gzip"}}));
        assert_eq!(expect["response"]["status"], 417);
        let continued =
            admit(json!({"headers": {"content-length": "2", "expect": "100-continue"}}));
        assert_eq!(continued["admitted"], true);
    }

    /// `server.admit_request` hands the host the framing it decided, so the host never derives it
    /// again from the headers (a Content-Length too large for a 64-bit integer is not "no body").
    #[test]
    fn admission_tells_the_host_how_the_body_is_framed() {
        let admit = |headers: Value, max: u64| {
            admit_request(&json!({
                "method": "POST", "target": "/run", "headers": headers,
                "options": {"max_body_bytes": max},
            }))
            .unwrap()
        };
        assert_eq!(admit(json!({}), 64)["body"], json!({"framing": "none"}));
        assert_eq!(
            admit(json!({"content-length": ["2", "2"]}), 64)["body"],
            json!({"framing": "length", "length": 2})
        );
        assert_eq!(
            admit(json!({"transfer-encoding": "chunked"}), 64)["body"],
            json!({"framing": "chunked"})
        );
        let huge = admit(json!({"content-length": "99999999999999999999"}), u64::MAX);
        assert_eq!(huge["admitted"], true, "{huge}");
        assert_eq!(
            huge["body"],
            json!({"framing": "length", "length": u64::MAX}),
            "a length beyond 64 bits is read as the largest, never as no body"
        );
        let refused = admit(json!({"content-length": "65"}), 64);
        assert_eq!(
            (refused["admitted"].clone(), refused["body"].clone()),
            (json!(false), Value::Null)
        );
    }

    /// The token rule of the session server: exactly one Authorization header with the token. A
    /// token no header could carry is refused when the server is configured.
    #[test]
    fn one_authorization_header_carries_the_token() {
        let host = Mock::new(|_, _| Ok(json!("ok")));
        let request = |authorization: Value| {
            with(
                with(post("/run", "{}"), "options", json!({"auth_token": "t0k"})),
                "headers",
                json!({"authorization": authorization}),
            )
        };
        assert_eq!(serve(&host, request(json!("Bearer t0k")))["status"], 200);
        assert_eq!(serve(&host, request(json!("bearer t0k")))["status"], 200);
        for refused in [
            json!(["Bearer t0k", "Bearer t0k"]),
            json!(["Bearer wrong", "Bearer t0k"]),
            json!("Bearer t0k "),
            json!("t0k"),
        ] {
            assert_eq!(
                serve(&host, request(refused.clone()))["status"],
                401,
                "{refused}"
            );
        }
        for token in [" t0k", "t0k ", "t\u{1}k"] {
            let error = admit_request(&json!({
                "method": "GET", "target": "/health", "options": {"auth_token": token},
            }))
            .unwrap_err();
            assert!(error.contains("auth_token"), "{token:?}: {error}");
        }
    }

    #[test]
    fn an_observed_oversize_body_still_checks_auth_first() {
        let host = quiet();
        let request = |headers: Value| {
            with(
                with(
                    post("/run", r#"{"prompt":"this is over the limit"}"#),
                    "options",
                    json!({"auth_token": "t", "max_body_bytes": 4}),
                ),
                "headers",
                headers,
            )
        };
        let status = |headers| serve(&host, request(headers))["status"].clone();
        assert_eq!(status(json!({"Authorization": "Bearer t"})), 413);
        // Without the token nothing is said about the size.
        assert_eq!(status(json!({"Authorization": "Bearer wrong"})), 401);
        assert_eq!(status(json!({})), 401);
    }

    #[test]
    fn transport_errors_become_canonical_responses() {
        let host = quiet();
        for (outcome, status) in [
            ("timeout", 408),
            ("request_too_large", 413),
            ("bad_request", 400),
        ] {
            let response = serve(
                &host,
                json!({"transport_error": {"outcome": outcome, "message": "Invalid chunked request body"}}),
            );
            assert_eq!(response["status"], status);
        }
        let bad = serve(
            &host,
            json!({"transport_error": {"outcome": "bad_request", "message": "Request headers too large"}}),
        );
        assert_eq!(
            body_json(&bad),
            json!({"error": "Request headers too large"})
        );
        assert!(handle_request_with(
            &json!({"transport_error": {"outcome": "ok"}}),
            &host,
            &no_webhook
        )
        .is_err());
    }

    fn fact(kind: &str) -> Value {
        json!({"transport_error": {"kind": kind, "detail": "secret socket detail"}})
    }

    #[test]
    fn a_cancelled_run_is_the_cancelled_response() {
        for text in [
            "operation cancelled",
            "StreamCancelled: execution cancelled",
        ] {
            let host = Mock::new(move |_, _| Err(text.to_string()));
            let response = serve(&host, post("/run", r#"{"prompt":"x"}"#));
            assert_eq!(response["status"], 503, "{text}");
            assert_eq!(body_json(&response), json!({"error": "Request cancelled"}));
        }
    }

    #[test]
    fn transport_facts_get_one_canonical_response_each() {
        let host = quiet();
        let expected = [
            ("body_exceeded_limit", 413, "Request body too large"),
            ("body_read_timeout", 408, "Request timed out"),
            ("body_read_error", 400, "Failed to read request body"),
            ("body_not_utf8", 400, "Request body is not valid UTF-8"),
            ("handler_failed", 500, "internal server error"),
            ("handler_cancelled", 503, "Request cancelled"),
            ("handler_timeout", 504, "Request handler timed out"),
        ];
        for (kind, status, message) in expected {
            let response = serve(&host, fact(kind));
            assert_eq!(response["status"], status, "{kind}");
            assert_eq!(body_json(&response), json!({"error": message}), "{kind}");
            assert!(!response["body"].as_str().unwrap().contains("secret"));
            assert_eq!(response["streaming"], false);
        }
        for bad in [
            json!({"transport_error": {"kind": "oops"}}),
            json!({"transport_error": {"kind": "body_read_error", "outcome": "timeout"}}),
            json!({"transport_error": {}}),
            json!({"transport_error": {"kind": "body_read_error", "detail": 1}}),
        ] {
            assert!(
                handle_request_with(&bad, &host, &no_webhook).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn body_facts_check_authentication_before_revealing_anything() {
        let host = quiet();
        let options = json!({"auth_token": "t", "max_body_bytes": 4});
        let request = |kind: &str, authorization: Option<&str>| {
            let mut request = with(fact(kind), "options", options.clone());
            if let Some(authorization) = authorization {
                request["headers"] = json!({"Authorization": authorization});
            }
            serve(&host, request)
        };
        for kind in [
            "body_exceeded_limit",
            "body_read_timeout",
            "body_read_error",
            "body_not_utf8",
        ] {
            assert_eq!(request(kind, None)["status"], 401, "{kind}");
            assert_eq!(request(kind, Some("Bearer wrong"))["status"], 401, "{kind}");
        }
        assert_eq!(
            request("body_exceeded_limit", Some("Bearer t"))["status"],
            413
        );
        // Handler failures concern an accepted request and need no headers.
        assert_eq!(request("handler_failed", None)["status"], 500);
        assert_eq!(request("handler_timeout", None)["status"], 504);
        // Declared framing is still checked first.
        let framing = with(
            with(fact("body_read_error"), "options", options),
            "headers",
            json!({"Authorization": "Bearer t", "Transfer-Encoding": "gzip"}),
        );
        assert_eq!(serve(&host, framing)["status"], 400);
    }

    #[test]
    fn a_raw_body_is_measured_and_decoded_by_rust() {
        let host = quiet();
        let limited = |body: &str| {
            with(
                with(
                    json!({"method": "POST", "target": "/run", "body_base64": body}),
                    "options",
                    json!({"auth_token": "t", "max_body_bytes": 4}),
                ),
                "headers",
                json!({"Authorization": "Bearer t"}),
            )
        };
        // "0123456789" is over the limit; the bytes are never decoded as text first.
        assert_eq!(serve(&host, limited("MDEyMzQ1Njc4OQ=="))["status"], 413);
        // Invalid UTF-8 within the limit is a 400 with Rust's message.
        let response = serve(&host, limited("/w=="));
        assert_eq!(response["status"], 400);
        assert_eq!(
            body_json(&response),
            json!({"error": "Request body is not valid UTF-8"})
        );
        // Without authentication the same body is a 401, whatever its bytes.
        let mut anonymous = limited("/w==");
        anonymous["headers"] = json!({});
        assert_eq!(serve(&host, anonymous)["status"], 401);
        assert!(handle_request_with(
            &json!({"method": "POST", "target": "/run", "body": "x", "body_base64": "eA=="}),
            &host,
            &no_webhook
        )
        .is_err());
        assert!(handle_request_with(
            &json!({"method": "POST", "target": "/run", "body_base64": "***"}),
            &host,
            &no_webhook
        )
        .is_err());
        // A UTF-8 body sent as base64 routes like a text body.
        let host = Mock::new(|name, args| {
            assert_eq!((name, args["prompt"].as_str()), ("run", Some("hi")));
            Ok(json!("ok"))
        });
        let response = serve(
            &host,
            json!({"method": "POST", "target": "/run", "body_base64": "eyJwcm9tcHQiOiJoaSJ9"}),
        );
        assert_eq!(response["status"], 200);
    }

    #[test]
    fn header_lists_and_repeated_headers_follow_one_rule() {
        let host = quiet();
        let guarded = |headers: Value| {
            serve(
                &host,
                with(
                    with(get("/health"), "options", json!({"auth_token": "t"})),
                    "headers",
                    headers,
                ),
            )["status"]
                .clone()
        };
        // Every accepted shape gives the same header lines; a repeated Authorization header is
        // refused whichever copy carries the token (the session server's rule).
        assert_eq!(guarded(json!({"authorization": "Bearer t"})), 200);
        assert_eq!(
            guarded(json!([{"name": "Authorization", "value": "Bearer t"}])),
            200
        );
        assert_eq!(
            guarded(json!({"authorization": ["Bearer t", "Bearer x"]})),
            401
        );
        assert_eq!(
            guarded(json!({"authorization": ["Bearer x", "Bearer t"]})),
            401
        );
        assert_eq!(
            guarded(
                json!([{"name": "Authorization", "value": "Bearer t"}, ["authorization", "Bearer x"]])
            ),
            401
        );
        assert_eq!(
            guarded(
                json!([["authorization", "Bearer x"], {"name": "Authorization", "value": "Bearer t"}])
            ),
            401
        );
        // Conflicting Content-Length copies are ambiguous framing; identical copies are one.
        let with_lengths = |lengths: Value| {
            serve(
                &host,
                with(
                    get("/health"),
                    "headers",
                    json!({"content-length": lengths}),
                ),
            )["status"]
                .clone()
        };
        assert_eq!(with_lengths(json!(["0", "0"])), 200);
        assert_eq!(with_lengths(json!(["0", "5"])), 400);
        for bad in [json!([1]), json!([["a"]]), json!([{"name": "a"}]), json!(3)] {
            assert!(
                handle_request_with(&with(get("/"), "headers", bad.clone()), &host, &no_webhook)
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_resolved_bind_settings_are_returned_with_every_response() {
        let host = quiet();
        let answer = |options: Value| {
            handle_request_with(
                &with(get("/health"), "options", options),
                &host,
                &no_webhook,
            )
            .unwrap()["resolved"]
                .clone()
        };
        assert_eq!(
            answer(json!({})),
            json!({"host": "127.0.0.1", "port": 8000, "max_body_bytes": 1048576,
                "public_base_url": null, "webhook_url": null, "handler_timeout_ms": 0,
                "handler_deadline_ms": 15000, "request_timeout_seconds": 15.0,
                "keepalive_seconds": 15.0})
        );
        assert_eq!(
            answer(
                json!({"host": "::1", "port": 0, "max_body_bytes": 0, "webhook_url": "",
                "public_base_url": "", "handler_timeout_ms": 2500})
            ),
            json!({"host": "::1", "port": 0, "max_body_bytes": 0,
                "public_base_url": null, "webhook_url": null, "handler_timeout_ms": 2500,
                "handler_deadline_ms": 0, "request_timeout_seconds": 15.0,
                "keepalive_seconds": 15.0})
        );
        // A zero limit is literal: any non-empty body is refused.
        let refused = serve(
            &host,
            with(post("/run", "x"), "options", json!({"max_body_bytes": 0})),
        );
        assert_eq!(refused["status"], 413);
        for bad in [
            json!({"handler_timeout_ms": -1}),
            json!({"handler_timeout_ms": 86400001u64}),
            json!({"handler_timeout_ms": 1.5}),
            json!({"handler_timeout_ms": "5"}),
        ] {
            assert!(
                handle_request_with(&with(get("/"), "options", bad.clone()), &host, &no_webhook)
                    .is_err(),
                "{bad}"
            );
        }
        // Transport-fact responses carry the same resolved settings.
        let resolved = handle_request_with(
            &with(fact("handler_timeout"), "options", json!({"port": 9})),
            &host,
            &no_webhook,
        )
        .unwrap();
        assert_eq!(resolved["resolved"]["port"], 9);
    }

    #[test]
    fn malformed_requests_are_call_errors() {
        let host = quiet();
        for request in [
            json!({"target": "/"}),
            json!({"method": "GET"}),
            json!({"method": "GET", "target": "/", "body": 3}),
            json!({"method": "GET", "target": "/", "headers": 3}),
            json!({"method": "GET", "target": "/", "headers": {"a": 1}}),
            json!({"method": "GET", "target": "/", "headers": {"a": [1]}}),
            json!({"method": "GET", "target": "/", "options": 1}),
            json!({"method": "GET", "target": "/", "options": {"auth_token": 1}}),
            // an empty token is not "a token is set": it is refused as configuration
            json!({"method": "GET", "target": "/", "options": {"auth_token": ""}}),
            json!({"method": "GET", "target": "/", "options": {"auth_token": " "}}),
            json!({"method": "GET", "target": "/", "options": {"max_body_bytes": -1}}),
            json!({"method": "GET", "target": "/", "options": {"webhook_timeout_seconds": "x"}}),
            json!({"method": "GET", "target": "/", "options": {"port": 70000}}),
            json!({"method": "GET", "target": "/", "registered_handlers": "run"}),
            json!({"method": "GET", "target": "/", "registered_handlers": [1]}),
        ] {
            assert!(
                handle_request_with(&request, &host, &no_webhook).is_err(),
                "{request}"
            );
        }
    }

    #[test]
    fn binding_beyond_loopback_without_a_token_is_refused() {
        let host = quiet();
        let open = with(get("/health"), "options", json!({"host": "0.0.0.0"}));
        let error = handle_request_with(&open, &host, &no_webhook).unwrap_err();
        assert!(error.contains("requires auth_token"), "{error}");
        let guarded = with(
            get("/health"),
            "options",
            json!({"host": "0.0.0.0", "auth_token": "t"}),
        );
        let response = handle_request_with(
            &with(guarded, "headers", json!({"Authorization": "Bearer t"})),
            &host,
            &no_webhook,
        )
        .unwrap();
        assert_eq!(response["response"]["status"], 200);
    }

    /// A handler failure as a host reports it: the SDK's ApprovalRequired error, parsed by Rust.
    fn approval_report(details: Value) -> String {
        super::super::host_failure::record(
            "handler",
            Some("run"),
            json!({"type": "ApprovalRequiredError", "message": "Approval required: r",
                   "code": "approval_required", "details": details})
            .to_string(),
        )
    }

    fn approval_error(snapshot: &str) -> String {
        approval_report(
            json!({"snapshot_id": snapshot, "reason": "needs a human", "action": {"name": "deploy"}}),
        )
    }

    #[test]
    fn approval_required_is_a_202_with_the_snapshot_and_resume_url() {
        let host = Mock::new(|_, _| Err(approval_error("snap 1")));
        let response = handle_request_with(
            &with(
                post("/run", "{}"),
                "options",
                json!({"public_base_url": "https://agents.example.com/"}),
            ),
            &host,
            &no_webhook,
        )
        .unwrap()["response"]
            .clone();
        assert_eq!(response["status"], 202);
        assert_eq!(response["reason_phrase"], "Accepted");
        let body = body_json(&response);
        assert_eq!(body["status"], "approval_required");
        assert_eq!(body["snapshot_id"], "snap 1");
        assert_eq!(body["reason"], "needs a human");
        assert_eq!(body["action"], json!({"name": "deploy", "arguments": {}}));
        assert_eq!(
            body["resume_url"],
            "https://agents.example.com/v1/approvals/snap%201"
        );
    }

    #[test]
    fn the_result_form_of_approval_required_is_accepted_too() {
        let host = Mock::new(|_, _| {
            Ok(json!({"approval_required": {"snapshot_id": "s2", "reason": "r"}}))
        });
        let response = serve(&host, post("/run", "{}"));
        assert_eq!(response["status"], 202);
        let body = body_json(&response);
        assert_eq!(body["snapshot_id"], "s2");
        assert_eq!(body["resume_url"], "/v1/approvals/s2");
        // An object with other members is just a result.
        let plain =
            Mock::new(|_, _| Ok(json!({"approval_required": {"snapshot_id": "s"}, "extra": 1})));
        assert_eq!(serve(&plain, post("/run", "{}"))["status"], 200);
        // An approval request without a snapshot id cannot be resumed.
        let broken = Mock::new(|_, _| Err(approval_report(json!({"reason": "r"}))));
        assert_eq!(serve(&broken, post("/run", "{}"))["status"], 500);
        // A failure without the approval code is an ordinary failure, whatever its text.
        let plain = Mock::new(|_, _| {
            Err(r#"{"type":"Error","message":"Approval required: x"}"#.to_string())
        });
        let response = serve(&plain, post("/run", "{}"));
        assert_eq!(response["status"], 500);
    }

    #[test]
    fn approval_notifies_the_host_hook_then_the_webhook_with_the_bound_address() {
        let host = Mock::new(|name, _| match name {
            "run" => Err(approval_error("snap-9")),
            "on_approval_required" => Ok(json!(null)),
            other => Err(format!("unexpected {other}")),
        });
        let sent = Mutex::new(Vec::new());
        let notify = |op: &str, payload: Value| {
            sent.lock().push((op.to_owned(), payload));
            Ok(json!({"accepted": true}))
        };
        let request = with(
            with(
                post("/run", "{}"),
                "registered_handlers",
                json!(["run", "on_approval_required"]),
            ),
            "options",
            json!({
                "webhook_url": "https://hooks.example.com/a",
                "webhook_timeout_seconds": 2.5,
                "public_base_url": "https://agents.example.com",
                "host": "127.0.0.1",
                "port": 4312,
            }),
        );
        let response = handle_request_with(&request, &host, &notify).unwrap()["response"].clone();
        assert_eq!(response["status"], 202);
        assert_eq!(host.names(), ["run", "on_approval_required"]);
        assert_eq!(
            host.calls.lock()[1].1,
            json!({"snapshot_id": "snap-9", "reason": "needs a human", "action": {"name": "deploy", "arguments": {}},
                   "message": "Approval required: needs a human",
                   "details": {"kind": "approval_required", "snapshot_id": "snap-9",
                               "reason": "needs a human", "action": {"name": "deploy", "arguments": {}}}})
        );
        let sent = sent.lock();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "server.notify_webhook");
        assert_eq!(
            sent[0].1,
            json!({
                "url": "https://hooks.example.com/a",
                "host": "127.0.0.1",
                "port": 4312,
                "snapshot_id": "snap-9",
                "reason": "needs a human",
                "action": {"name": "deploy", "arguments": {}},
                "public_base_url": "https://agents.example.com",
                "timeout_seconds": 2.5,
            })
        );
    }

    #[test]
    fn the_hook_is_not_called_unless_it_is_listed_and_an_empty_webhook_is_ignored() {
        let host = Mock::new(|name, _| match name {
            "run" => Err(approval_error("s")),
            other => Err(format!("unexpected {other}")),
        });
        let request = with(
            post("/run", "{}"),
            "options",
            json!({"webhook_url": "", "public_base_url": ""}),
        );
        let response = serve(&host, request);
        assert_eq!(response["status"], 202);
        assert_eq!(host.names(), ["run"]);
        assert_eq!(body_json(&response)["resume_url"], "/v1/approvals/s");
    }

    #[test]
    fn a_failing_webhook_or_hook_still_answers_202_with_the_snapshot() {
        let host = Mock::new(|_, _| Err(approval_error("s")));
        let failing =
            |_: &str, _: Value| Err("server.notify_webhook target rejected: private".to_string());
        let request = with(
            post("/run", "{}"),
            "options",
            json!({"webhook_url": "http://127.0.0.1/hook"}),
        );
        let response = handle_request_with(&request, &host, &failing).unwrap()["response"].clone();
        assert_eq!(response["status"], 202);
        assert_eq!(body_json(&response)["snapshot_id"], "s");
        assert_eq!(body_json(&response)["resume_url"], "/v1/approvals/s");
        assert!(!response.to_string().contains("target rejected"));

        let hook_fails = Mock::new(|name, _| match name {
            "run" => Err(approval_error("s")),
            _ => Err("hook failed".into()),
        });
        let request = with(
            post("/run", "{}"),
            "registered_handlers",
            json!(["run", "on_approval_required"]),
        );
        let response = serve(&hook_fails, request);
        assert_eq!(response["status"], 202);
        assert_eq!(body_json(&response)["snapshot_id"], "s");
    }

    #[test]
    fn a_target_the_real_webhook_operation_rejects_is_not_told_to_the_client() {
        let host = Mock::new(|_, _| Err(approval_error("s")));
        let request = with(
            post("/run", "{}"),
            "options",
            json!({"webhook_url": "http://127.0.0.1:9/hook"}),
        );
        let response = handle_request_with(&request, &host, &notify).unwrap()["response"].clone();
        assert_eq!(response["status"], 202);
        assert_eq!(body_json(&response)["snapshot_id"], "s");
        assert!(!response.to_string().contains("non-public"));
        assert!(!response.to_string().contains("127.0.0.1:9"));
    }

    #[test]
    fn approval_lookup_and_resume_call_the_host() {
        let host = Mock::new(|name, args| match name {
            "approval_lookup" => Ok(json!({"found": args["snapshot_id"]})),
            "approval_resume" => Ok(json!({"resumed": args.clone()})),
            other => Err(format!("unexpected {other}")),
        });
        let lookup = serve(&host, get("/v1/approvals/snap-1"));
        assert_eq!(lookup["status"], 200);
        assert_eq!(body_json(&lookup), json!({"found": "snap-1"}));
        let resume = serve(
            &host,
            post("/resume/snap-2", r#"{"approved":false,"feedback":"no"}"#),
        );
        assert_eq!(
            body_json(&resume),
            json!({"resumed": {"snapshot_id": "snap-2", "approved": false, "feedback": "no"}})
        );
        let approved = serve(&host, post("/v1/approvals/snap-3", r#"{"approved":true}"#));
        assert_eq!(
            body_json(&approved),
            json!({"resumed": {"snapshot_id": "snap-3", "approved": true, "feedback": null}})
        );
        let asked = host.names().len();
        for path in ["/resume/snap-4", "/v1/approvals/snap-4"] {
            for body in ["", "{}", r#"{"approved":null}"#, r#"{"approve":false}"#] {
                let refused = serve(&host, post(path, body));
                assert_eq!(refused["status"], 400, "{path} {body}: {refused}");
            }
        }
        assert_eq!(
            host.names().len(),
            asked,
            "an answer that says nothing runs nothing"
        );
    }

    #[test]
    fn approval_errors_and_missing_handlers_have_their_own_statuses() {
        let failing = Mock::new(|_, _| Err("no such snapshot".into()));
        let lookup = serve(&failing, get("/v1/approvals/x"));
        assert_eq!(lookup["status"], 404);
        assert_eq!(body_json(&lookup), json!({"error": "no such snapshot"}));
        let resume = serve(&failing, post("/resume/x", r#"{"approved":true}"#));
        assert_eq!(resume["status"], 500);
        assert_eq!(body_json(&resume), json!({"error": "no such snapshot"}));
        let host = quiet();
        let only_run = json!(["run"]);
        for (request, message) in [
            (get("/v1/approvals/x"), "Approval lookup is not configured"),
            (
                post("/resume/x", r#"{"approved":true}"#),
                "Approval resume is not configured",
            ),
            (get("/stream?prompt=p"), "Agent streaming is not configured"),
        ] {
            let response = serve(
                &host,
                with(request, "registered_handlers", only_run.clone()),
            );
            assert_eq!(response["status"], 501, "{message}");
            assert_eq!(body_json(&response), json!({"error": message}));
        }
        assert!(host.names().is_empty());
    }

    #[test]
    fn the_default_handler_deadline_is_the_default_request_timeout() {
        let bind = BindSettings::parse(&json!({}), "").unwrap();
        assert_eq!(
            bind.handler_deadline_ms,
            (DEFAULT_REQUEST_TIMEOUT_SECONDS * 1000.0) as u64
        );
        assert_eq!(bind.handler_deadline_ms, 15_000);
        assert_eq!(bind.handler_timeout_ms, 0);
    }

    #[test]
    fn events_without_an_event_source_is_an_empty_event_stream() {
        let host = quiet();
        let only_run = json!(["run"]);
        let response = serve(
            &host,
            with(get("/events?topic=t"), "registered_handlers", only_run),
        );
        assert_eq!(response["status"], 200);
        assert_eq!(response["streaming"], true);
        assert_eq!(response["headers"]["Content-Type"], "text/event-stream");
        assert_eq!(response["body"], "");
        assert_eq!(response["frames"], json!([]));
        // Raw HTTP/1.1: the SSE head alone; the connection closes.
        let wire = serve(
            &host,
            with(
                with(get("/events"), "registered_handlers", json!(["run"])),
                "options",
                json!({"wire": true}),
            ),
        );
        assert_eq!(
            wire["wire"],
            json!(crate::http_server::stream_head(
                &stream_plan("sse").unwrap(),
                false
            ))
        );
        // With the incremental sink the head is written through it and nothing follows.
        let sink = Mock::new(|name, args| {
            assert_eq!(name, RESPONSE_SINK);
            assert_eq!(args["kind"], "head");
            assert_eq!(args["status"], 200);
            Ok(Value::Null)
        });
        let delivered = serve(
            &sink,
            with(
                get("/events"),
                "registered_handlers",
                json!(["run", RESPONSE_SINK]),
            ),
        );
        assert_eq!(delivered["delivered"], true);
        assert_eq!(sink.names(), vec![RESPONSE_SINK.to_owned()]);
        assert!(host.names().is_empty());
        // The headers-only phase admits it like any served route.
        let admitted = admit_request(&json!({"method": "GET", "target": "/events"})).unwrap();
        assert_eq!(admitted["admitted"], true);
    }

    /// A host whose `stream` and `events` producer yields `items`, then ends with `end` (`Ok`:
    /// done). The sink accepts every write.
    fn producer(items: Vec<Value>, end: Result<(), String>) -> Mock {
        let queue = Mutex::new(std::collections::VecDeque::from(items));
        Mock::new(move |name, _| match name {
            "stream" | "events" | STREAM_CLOSE | RESPONSE_SINK => Ok(Value::Null),
            STREAM_NEXT => match queue.lock().pop_front() {
                Some(item) => Ok(json!({"events": [item], "done": false})),
                None => end.clone().map(|()| json!({"events": [], "done": true})),
            },
            other => Err(format!("unexpected {other}")),
        })
    }

    thread_local! {
        /// The system refuses to start the thread that pulls a producer.
        pub(super) static NO_PULL_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Without a thread to pull with, the stream ends with an error and its producer is released.
    #[test]
    fn a_stream_whose_pull_thread_cannot_start_fails_and_releases_its_producer() {
        let host = producer(vec![json!({"n": 1})], Ok(()));
        NO_PULL_THREAD.set(true);
        let response = serve(&host, get("/stream?prompt=go"));
        NO_PULL_THREAD.set(false);
        let body = response["body"].as_str().unwrap();
        assert!(
            body.contains("failed to start ish-http-pull thread"),
            "{body}"
        );
        let names: Vec<String> = host
            .calls
            .lock()
            .iter()
            .map(|call| call.0.clone())
            .collect();
        assert_eq!(names, ["stream", STREAM_CLOSE]);
    }

    #[test]
    fn an_agent_stream_is_framed_as_sse_with_agent_event_names() {
        let host = producer(
            vec![
                json!({"event_type": "token", "text": "he"}),
                json!({"text": "llo"}),
            ],
            Ok(()),
        );
        let response = serve(&host, get("/stream?prompt=go"));
        assert_eq!(response["status"], 200);
        assert_eq!(response["streaming"], true);
        assert_eq!(response["delivered"], false);
        assert_eq!(response["headers"]["Content-Type"], "text/event-stream");
        assert_eq!(response["headers"]["Cache-Control"], "no-cache");
        assert_eq!(response["headers"]["Connection"], "close");
        assert_eq!(
            response["frames"],
            json!([
                "event: token\ndata: {\"event_type\":\"token\",\"text\":\"he\"}\n\n",
                "data: {\"text\":\"llo\"}\n\n",
            ])
        );
        assert_eq!(
            response["body"],
            response["frames"]
                .as_array()
                .unwrap()
                .iter()
                .map(|frame| frame.as_str().unwrap())
                .collect::<String>()
        );
        let calls = host.calls.lock();
        assert_eq!(
            calls[0],
            (
                "stream".to_owned(),
                json!({"prompt": "go", "ndjson": false})
            )
        );
        // One pull per item, then the done answer, then the producer is released.
        let names: Vec<_> = calls.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "stream",
                STREAM_NEXT,
                STREAM_NEXT,
                STREAM_NEXT,
                STREAM_CLOSE
            ]
        );
    }

    #[test]
    fn ndjson_is_selected_by_accept_or_format_and_post_bodies_carry_the_prompt() {
        let items = || producer(vec![json!({"n": 1}), json!({"n": 2})], Ok(()));
        let by_accept = with(
            get("/stream?prompt=p"),
            "headers",
            json!({"Accept": "application/x-ndjson"}),
        );
        let host = items();
        let response = serve(&host, by_accept);
        assert_eq!(response["headers"]["Content-Type"], "application/x-ndjson");
        assert_eq!(response["body"], "{\"n\":1}\n{\"n\":2}\n");
        assert_eq!(host.calls.lock()[0].1["ndjson"], true);
        let host = items();
        let by_format = serve(
            &host,
            post("/stream?format=ndjson", r#"{"prompt":"from body"}"#),
        );
        assert_eq!(by_format["body"], "{\"n\":1}\n{\"n\":2}\n");
        assert_eq!(host.calls.lock()[0].1["prompt"], "from body");
    }

    #[test]
    fn a_producer_that_ends_at_once_is_an_empty_stream() {
        let host = producer(Vec::new(), Ok(()));
        let response = serve(&host, get("/stream?format=ndjson"));
        assert_eq!(response["body"], "");
        assert_eq!(host.names(), ["stream", STREAM_NEXT, STREAM_CLOSE]);
    }

    #[test]
    fn the_events_feed_uses_the_topic_and_bus_event_names() {
        let host = producer(
            vec![json!({"topic": "agent/done", "n": 1}), json!({"n": 2})],
            Ok(()),
        );
        let response = serve(&host, get("/events?topic=agent%2Fdone"));
        assert_eq!(response["headers"]["Content-Type"], "text/event-stream");
        assert_eq!(
            response["frames"],
            json!([
                "event: agent/done\ndata: {\"topic\":\"agent/done\",\"n\":1}\n\n",
                "event: event\ndata: {\"n\":2}\n\n",
            ])
        );
        assert_eq!(
            host.calls.lock()[0],
            ("events".to_owned(), json!({"topic": "agent/done"}))
        );
        let all = producer(Vec::new(), Ok(()));
        assert_eq!(serve(&all, get("/events"))["body"], "");
        assert_eq!(all.calls.lock()[0].1["topic"], "*");
    }

    #[test]
    fn a_failing_agent_stream_ends_with_an_error_frame() {
        let host = producer(vec![json!({"n": 1})], Err("model dropped".into()));
        let sse = serve(&host, get("/stream?prompt=p"));
        assert_eq!(sse["status"], 200);
        assert_eq!(
            sse["frames"],
            json!([
                "data: {\"n\":1}\n\n",
                "event: error\ndata: {\"error\":\"model dropped\"}\n\n"
            ])
        );
        // The producer is released after a failure too.
        assert_eq!(host.names().last().unwrap(), STREAM_CLOSE);
        // A producer that cannot be opened fails the stream the same way, with nothing to release.
        let nd = Mock::new(|_, _| Err("boom".into()));
        let response = serve(&nd, get("/stream?format=ndjson"));
        assert_eq!(
            response["body"],
            "{\"event\":\"error\",\"error\":\"boom\"}\n"
        );
        assert_eq!(nd.names(), ["stream"]);
    }

    #[test]
    fn a_failing_event_feed_ends_with_an_error_frame_and_a_cancel_adds_none() {
        let host = producer(Vec::new(), Err("bus closed".into()));
        let feed = serve(&host, get("/events"));
        assert_eq!(feed["status"], 200);
        assert_eq!(
            feed["frames"],
            json!(["event: error\ndata: {\"error\":\"bus closed\"}\n\n"])
        );
        let cancelled = producer(Vec::new(), Err(CANCELLED.to_string()));
        let stream = serve(&cancelled, get("/stream?prompt=p"));
        assert_eq!(stream["frames"], json!([]));
    }

    #[test]
    fn bad_stream_results_end_the_stream_with_an_error_frame() {
        for result in [json!("text"), json!({"events": 3}), json!(null), json!([1])] {
            let host = Mock::new(move |name, _| match name {
                STREAM_NEXT => Ok(result.clone()),
                _ => Ok(Value::Null),
            });
            let response = serve(&host, get("/stream?format=ndjson"));
            let frame: Value =
                serde_json::from_str(response["body"].as_str().unwrap().trim()).unwrap();
            assert_eq!(frame["event"], "error");
            assert_eq!(host.names().last().unwrap(), STREAM_CLOSE);
        }
        // An event the SSE framer rejects fails the stream the same way.
        let host = producer(vec![json!({"event_type": "bad\nname"})], Ok(()));
        let response = serve(&host, get("/stream?prompt=p"));
        assert!(response["body"]
            .as_str()
            .unwrap()
            .starts_with("event: error\n"));
    }

    #[test]
    fn the_response_sink_receives_the_head_and_each_frame_as_it_is_produced() {
        let host = producer(vec![json!({"n": 1}), json!({"n": 2})], Ok(()));
        let response = serve(
            &host,
            with(
                get("/stream?prompt=p"),
                "registered_handlers",
                json!(["stream", RESPONSE_SINK]),
            ),
        );
        assert_eq!(response["delivered"], true);
        assert_eq!(response["frames"], json!([]));
        assert_eq!(response["body"], "");
        let calls = host.calls.lock();
        let names: Vec<_> = calls.iter().map(|(name, _)| name.as_str()).collect();
        // Each frame is written before Rust asks the producer for the next item.
        assert_eq!(
            names,
            [
                RESPONSE_SINK,
                "stream",
                STREAM_NEXT,
                RESPONSE_SINK,
                STREAM_NEXT,
                RESPONSE_SINK,
                STREAM_NEXT,
                STREAM_CLOSE,
            ]
        );
        assert_eq!(calls[0].1["kind"], "head");
        assert_eq!(calls[0].1["status"], 200);
        assert_eq!(calls[0].1["headers"]["Content-Type"], "text/event-stream");
        assert_eq!(
            calls[3].1,
            json!({"kind": "frame", "data": "data: {\"n\":1}\n\n"})
        );
        assert_eq!(
            calls[5].1,
            json!({"kind": "frame", "data": "data: {\"n\":2}\n\n"})
        );
    }

    #[test]
    fn the_wire_option_serialises_responses_and_chunked_ndjson_for_raw_socket_hosts() {
        let wire = json!({"wire": true});
        let health = serve(&quiet(), with(get("/health"), "options", wire.clone()));
        let text = health["wire"].as_str().unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(
            text.ends_with("Content-Length: 15\r\n\r\n{\"status\":\"ok\"}"),
            "{text}"
        );
        assert!(serve(&quiet(), get("/health")).get("wire").is_none());

        let host = producer(vec![json!({"n": 1})], Ok(()));
        let request = with(
            with(post("/stream", r#"{"prompt":"p"}"#), "options", wire),
            "registered_handlers",
            json!(["stream", RESPONSE_SINK]),
        );
        let request = with(
            request,
            "headers",
            json!({"Accept": "application/x-ndjson"}),
        );
        let response = serve(&host, request);
        assert_eq!(response["wire"], "0\r\n\r\n");
        let calls = host.calls.lock();
        let head = calls[0].1["wire"].as_str().unwrap();
        assert!(
            head.contains("Transfer-Encoding: chunked\r\n") && head.ends_with("\r\n\r\n"),
            "{head}"
        );
        assert_eq!(calls[3].1["wire"], "8\r\n{\"n\":1}\n\r\n");
    }

    #[test]
    fn a_sink_write_failure_stops_pulling_from_the_source() {
        let host = Mock::new(|name, _| match name {
            RESPONSE_SINK => Err("client left".into()),
            _ => Ok(Value::Null),
        });
        let response = serve(
            &host,
            with(
                get("/events"),
                "registered_handlers",
                json!(["events", RESPONSE_SINK]),
            ),
        );
        assert_eq!(response["streaming"], true);
        // The head write failed, so the producer is never opened.
        assert_eq!(host.names(), [RESPONSE_SINK]);

        let writes = Mutex::new(0);
        let later = Mock::new(move |name, _| match name {
            RESPONSE_SINK => {
                let mut writes = writes.lock();
                *writes += 1;
                if *writes >= 2 {
                    Err("client left".into())
                } else {
                    Ok(Value::Null)
                }
            }
            STREAM_NEXT => Ok(json!({"events": [{"n": 1}], "done": false})),
            _ => Ok(Value::Null),
        });
        serve(
            &later,
            with(
                get("/events"),
                "registered_handlers",
                json!(["events", RESPONSE_SINK]),
            ),
        );
        // Head written, the first frame fails: one pull, no second, and the producer is released.
        assert_eq!(
            later.names(),
            [
                RESPONSE_SINK,
                "events",
                STREAM_NEXT,
                RESPONSE_SINK,
                STREAM_CLOSE
            ]
        );
    }

    #[test]
    fn the_sink_is_never_used_unless_it_is_listed() {
        let host = producer(vec![json!({"n": 1})], Ok(()));
        let response = serve(&host, get("/events"));
        assert_eq!(response["delivered"], false);
        assert_eq!(response["frames"].as_array().unwrap().len(), 1);
        assert_eq!(
            host.names(),
            ["events", STREAM_NEXT, STREAM_NEXT, STREAM_CLOSE]
        );
    }

    fn admit(request: Value) -> Value {
        admit_request(&request).unwrap()
    }

    #[test]
    fn admission_answers_from_the_head_alone() {
        let huge = json!({"Content-Length": "99999999999", "Authorization": "Bearer nope"});
        let secured = json!({"auth_token": "s3cret"});
        // The token is checked first: the declared size is never revealed to a stranger.
        let stranger = admit(json!({"method": "POST", "target": "/run", "headers": huge,
            "options": secured}));
        assert_eq!(stranger["admitted"], false);
        assert_eq!(stranger["response"]["status"], 401);
        assert_eq!(
            body_json(&stranger["response"]),
            json!({"error": "Unauthorized"})
        );
        let unknown = admit(json!({"method": "GET", "target": "/nope", "options": secured}));
        assert_eq!(unknown["response"]["status"], 401);
        let authed = json!({"Authorization": "Bearer s3cret"});
        let oversize = admit(json!({"method": "POST", "target": "/run",
            "headers": {"Authorization": "Bearer s3cret", "Content-Length": "2048"},
            "options": {"auth_token": "s3cret", "max_body_bytes": 1024}}));
        assert_eq!(oversize["response"]["status"], 413);
        let invalid = admit(json!({"method": "POST", "target": "/run",
            "headers": [["Content-Length", "1"], ["Content-Length", "2"]]}));
        assert_eq!(invalid["response"]["status"], 400);
        let framing = admit(json!({"method": "POST", "target": "/run",
            "headers": {"Transfer-Encoding": "gzip"}}));
        assert_eq!(framing["response"]["status"], 400);
        let missing = admit(json!({"method": "POST", "target": "/missing?x=1",
            "headers": authed, "options": secured}));
        assert_eq!(missing["response"]["status"], 404);
        assert_eq!(
            body_json(&missing["response"]),
            json!({"error": "Path '/missing' not found"})
        );
        let admitted = admit(json!({"method": "POST", "target": "/run",
            "headers": {"Authorization": "Bearer s3cret", "Content-Length": "10"},
            "options": {"auth_token": "s3cret", "max_body_bytes": 64}}));
        assert_eq!(admitted["admitted"], true);
        assert_eq!(admitted["response"], Value::Null);
        assert_eq!(admitted["max_body_bytes"], 64);
        assert_eq!(admitted["resolved"]["max_body_bytes"], 64);
        // A chunked body has no declared length: it is admitted and measured as it is read.
        let chunked = admit(json!({"method": "POST", "target": "/stream",
            "headers": {"Transfer-Encoding": "chunked"}}));
        assert_eq!(chunked["admitted"], true);
        assert!(admit_request(&json!({"method": "GET", "target": "/", "body": ""})).is_err());
        assert!(admit_request(&json!({"target": "/"})).is_err());
        assert!(admit_request(
            &json!({"method": "GET", "target": "/", "options": {"host": "0.0.0.0"}})
        )
        .is_err());
    }

    #[test]
    fn a_handler_failing_after_its_default_deadline_is_the_deadline_response() {
        let host = Mock::new(|_, args| {
            assert!(args.get("deadline_ms").is_none(), "{args}");
            std::thread::sleep(Duration::from_millis(120));
            match args["prompt"].as_str() {
                Some("late") => Ok(json!({"served": "late"})),
                _ => Err("This operation was aborted".into()),
            }
        });
        let options = json!({"request_timeout_seconds": 0.1});
        let failed = serve(&host, with(post("/run", "{}"), "options", options.clone()));
        assert_eq!(failed["status"], 500);
        assert_eq!(
            body_json(&failed),
            json!({"error": "context deadline exceeded"})
        );
        // A host that cannot abandon one call (no per-call cancellation) is waited for: its late
        // success is served. The HTTP listener's request host is cut off at the deadline instead.
        let late = serve(
            &host,
            with(
                post("/run", r#"{"prompt":"late"}"#),
                "options",
                options.clone(),
            ),
        );
        assert_eq!(late["status"], 200);
        let lookup = serve(&host, with(get("/v1/approvals/s"), "options", options));
        assert_eq!(
            body_json(&lookup),
            json!({"error": "context deadline exceeded"})
        );
        // A fast failure keeps its own message; an explicit timeout replaces the deadline.
        let fast = Mock::new(|_, args| {
            assert!(args.get("deadline_ms").is_none(), "{args}");
            Err("model exploded".into())
        });
        let response = serve(
            &fast,
            with(
                post("/run", "{}"),
                "options",
                json!({"handler_timeout_ms": 5000}),
            ),
        );
        assert_eq!(body_json(&response), json!({"error": "model exploded"}));
    }

    #[test]
    fn a_resumed_run_that_needs_approval_again_is_a_202() {
        for answer in [
            Ok(
                json!({"approval_required": {"snapshot_id": "s2", "reason": "again", "action": {}}}),
            ),
            Err(approval_report(
                json!({"snapshot_id": "s2", "reason": "again", "action": {"name": "deploy"}}),
            )),
        ] {
            let host = Mock::new(move |_, _| answer.clone());
            let response = serve(&host, post("/resume/s1", r#"{"approved":true}"#));
            assert_eq!(response["status"], 202, "{response}");
            assert_eq!(body_json(&response)["snapshot_id"], "s2");
        }
    }

    #[test]
    fn an_idle_event_feed_gets_keepalive_comments_at_the_interval() {
        // Gate the first pull on actual keepalive delivery through the response sink so no
        // wall-clock scheduling hiccup can let the event arrive before keepalives are emitted.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_tx = Mutex::new(Some(release_tx));
        let release_rx = Mutex::new(release_rx);
        let delivered = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_sink = delivered.clone();
        let pulls = Mutex::new(0);
        let host = Mock::new(move |name, args| match name {
            RESPONSE_SINK => {
                if args.get("kind").and_then(Value::as_str) == Some("frame") {
                    let frame = args["data"].as_str().unwrap_or_default().to_owned();
                    let mut frames = delivered_sink.lock();
                    frames.push(frame);
                    if frames.len() == 2 {
                        if let Some(tx) = release_tx.lock().take() {
                            let _ = tx.send(());
                        }
                    }
                }
                Ok(Value::Null)
            }
            STREAM_NEXT => {
                let mut count = pulls.lock();
                *count += 1;
                match *count {
                    1 => {
                        release_rx
                            .lock()
                            .recv_timeout(Duration::from_secs(5))
                            .expect("keepalive frames were not emitted at the interval");
                        Ok(json!({"events": [{"topic": "t"}], "done": false}))
                    }
                    _ => Ok(json!({"events": [], "done": true})),
                }
            }
            _ => Ok(Value::Null),
        });
        let request = with(
            with(
                get("/events"),
                "registered_handlers",
                json!(["events", RESPONSE_SINK]),
            ),
            "options",
            json!({"keepalive_seconds": 0.005}),
        );
        let response = serve(&host, request);
        assert_eq!(response["delivered"], true, "{response}");
        let frames = delivered.lock().clone();
        let (event, keepalives) = frames.split_last().expect("at least the event frame");
        assert_eq!(event, "event: t\ndata: {\"topic\":\"t\"}\n\n", "{frames:?}");
        assert!(keepalives.len() >= 2, "{frames:?}");
        assert!(
            keepalives.iter().all(|f| f == ": keepalive\n\n"),
            "{frames:?}"
        );

        // An active event feed with a long interval gets no premature keepalive.
        let fast_pulls = Mutex::new(0);
        let fast = Mock::new(move |name, _| {
            if name != STREAM_NEXT {
                return Ok(Value::Null);
            }
            let mut count = fast_pulls.lock();
            *count += 1;
            match *count {
                1 => Ok(json!({"events": [{"topic": "t"}], "done": false})),
                _ => Ok(json!({"events": [], "done": true})),
            }
        });
        let active = serve(
            &fast,
            with(get("/events"), "options", json!({"keepalive_seconds": 60})),
        );
        assert_eq!(
            active["frames"],
            json!(["event: t\ndata: {\"topic\":\"t\"}\n\n"])
        );

        // Agent streams get no keepalive even when idle across multiple intervals.
        let slow = Mock::new(|name, _| {
            if name == STREAM_NEXT {
                std::thread::sleep(Duration::from_millis(30));
                return Ok(json!({"events": [], "done": true}));
            }
            Ok(Value::Null)
        });
        let stream = serve(
            &slow,
            with(
                get("/stream?prompt=p"),
                "options",
                json!({"keepalive_seconds": 0.005}),
            ),
        );
        assert_eq!(stream["frames"], json!([]));

        assert!(handle_request_with(
            &with(get("/events"), "options", json!({"keepalive_seconds": -1})),
            &quiet(),
            &no_webhook
        )
        .is_err());
    }

    #[test]
    fn the_hard_handler_timeout_ends_a_stream() {
        let host = Mock::new(|name, _| {
            if name == STREAM_NEXT {
                std::thread::sleep(Duration::from_millis(30));
                return Ok(json!({"events": [{"n": 1}], "done": false}));
            }
            Ok(Value::Null)
        });
        let response = serve(
            &host,
            with(
                get("/stream?format=ndjson"),
                "options",
                json!({"handler_timeout_ms": 500}),
            ),
        );
        // The producer is never done: only the timeout ends the stream, after at most one pull per 30 ms of it.
        let frames = response["frames"].as_array().unwrap().len();
        assert!((1..=17).contains(&frames), "{frames} frames");
        assert_eq!(host.names().last().unwrap(), STREAM_CLOSE);
    }

    #[test]
    fn a_handler_failing_after_the_hard_timeout_is_the_504() {
        let host = Mock::new(|_, _| {
            std::thread::sleep(Duration::from_millis(60));
            Err("aborted".into())
        });
        let options = json!({"handler_timeout_ms": 30});
        for request in [
            with(
                post("/run", r#"{"prompt":"p"}"#),
                "options",
                options.clone(),
            ),
            with(get("/v1/approvals/s1"), "options", options.clone()),
            with(
                post("/resume/s1", r#"{"approved":true}"#),
                "options",
                options.clone(),
            ),
        ] {
            let response = serve(&host, request);
            assert_eq!(response["status"], 504, "{response}");
        }
        // Before the timeout a failure keeps its own answer.
        let quick = Mock::new(|_, _| Err("boom".into()));
        let response = serve(
            &quick,
            with(
                post("/run", r#"{"prompt":"p"}"#),
                "options",
                json!({"handler_timeout_ms": 60_000}),
            ),
        );
        assert_eq!(response["status"], 500);
    }

    #[test]
    fn stream_events_frames_agent_stream_events_in_their_sse_shape() {
        let event = json!({"event_type": "delta", "data": {"text": "hi"}, "event_id": "e1",
            "trace_id": null, "sequence": 3});
        let host = producer(vec![event.clone()], Ok(()));
        let response = serve(
            &host,
            with(
                get("/stream?prompt=p"),
                "options",
                json!({"stream_events": true}),
            ),
        );
        assert_eq!(
            response["frames"],
            json!(["event: delta\ndata: {\"event\":\"delta\",\"data\":{\"text\":\"hi\"},\"event_id\":\"e1\",\"sequence\":3}\n\n"])
        );
        let host = producer(vec![event], Ok(()));
        let plain = serve(&host, get("/stream?prompt=p"));
        assert!(plain["frames"][0]
            .as_str()
            .unwrap()
            .contains("\"event_type\":\"delta\""));
    }

    #[test]
    fn private_webhooks_are_allowed_only_when_asked() {
        let seen = Mutex::new(Vec::new());
        let notify = |_: &str, payload: Value| -> Result<Value, String> {
            seen.lock().push(payload["allow_private_hosts"].clone());
            Ok(Value::Null)
        };
        let host = Mock::new(|_, _| {
            Ok(json!({"approval_required": {"snapshot_id": "s", "reason": "r", "action": {}}}))
        });
        for allow in [false, true] {
            let request = with(
                post("/run", "{}"),
                "options",
                json!({"webhook_url": "http://127.0.0.1:9/hook", "allow_private_webhooks": allow}),
            );
            handle_request_with(&request, &host, &notify).unwrap();
        }
        assert_eq!(*seen.lock(), vec![Value::Null, json!(true)]);
    }

    // ----- the browser guard (Host, Origin, Sec-Fetch-Site, Content-Type) -----

    /// Serve exactly `request`, with no headers added.
    fn serve_raw(host: &dyn HostCall, request: Value) -> Value {
        super::handle_request_with(&request, host, &no_webhook).unwrap()["response"].clone()
    }

    fn everything() -> Mock {
        let queue = Mutex::new(std::collections::VecDeque::from([json!({"text": "x"})]));
        Mock::new(move |name, args| match name {
            "run" => Ok(json!({"echo": args["prompt"]})),
            "approval_lookup" => Ok(json!({"found": args["snapshot_id"]})),
            "approval_resume" => Ok(json!({"resumed": args["snapshot_id"]})),
            "stream" | "events" | STREAM_CLOSE | RESPONSE_SINK => Ok(Value::Null),
            STREAM_NEXT => Ok(match queue.lock().pop_front() {
                Some(item) => json!({"events": [item], "done": false}),
                None => json!({"events": [], "done": true}),
            }),
            other => Err(format!("unexpected {other}")),
        })
    }

    fn refused(response: &Value, status: u16) {
        assert_eq!(response["status"], status, "{response}");
        assert!(body_json(response)["error"].is_string(), "{response}");
    }

    #[test]
    fn every_host_function_a_route_reaches_is_handed_an_object() {
        let host = everything();
        for request in [
            post("/run", r#"{"prompt":"p"}"#),
            post("/run", "[1]"),
            post("/run", "null"),
            get("/stream?prompt=p"),
            get("/events?topic=t"),
            get("/v1/approvals/s1"),
            post("/v1/approvals/s1", r#"{"approved":true,"feedback":[1]}"#),
            post("/v1/approvals/s1", "[true]"),
        ] {
            serve(&host, request);
        }
        let calls = host.calls.lock();
        for name in [
            "run",
            "stream",
            "events",
            "approval_lookup",
            "approval_resume",
        ] {
            assert!(calls.iter().any(|call| call.0 == name), "{name}");
        }
        for (name, args) in calls.iter() {
            assert!(args.is_object(), "{name}: {args}");
        }
    }

    #[test]
    fn a_cross_site_get_of_the_stream_route_runs_nothing() {
        let host = everything();
        // what <img src="http://127.0.0.1:8000/stream?prompt=..."> on another site sends
        let image = json!({
            "method": "GET",
            "target": "/stream?prompt=delete%20everything",
            "headers": {
                "Host": "127.0.0.1:8000",
                "Sec-Fetch-Site": "cross-site",
                "Sec-Fetch-Mode": "no-cors",
                "Sec-Fetch-Dest": "image",
            },
        });
        refused(&serve_raw(&host, image.clone()), 403);
        // a link on another port of localhost, and the URL typed into the address bar
        for site in ["same-site", "none"] {
            let mut request = image.clone();
            request["headers"]["Sec-Fetch-Site"] = json!(site);
            request["headers"]["Sec-Fetch-Dest"] = json!("document");
            refused(&serve_raw(&host, request), 403);
        }
        let mut head = image.clone();
        head["method"] = json!("HEAD");
        refused(&serve_raw(&host, head), 403);
        // the admission phase refuses it before any body byte is read
        let mut admitted = image.clone();
        admitted["registered_handlers"] = json!(["run", "stream"]);
        let admission = super::admit_request(&admitted).unwrap();
        assert_eq!(admission["admitted"], false);
        assert_eq!(admission["response"]["status"], 403);
        assert!(
            host.names().is_empty(),
            "no handler ran: {:?}",
            host.names()
        );
        // a typed URL may still read: health and approval lookup
        for target in ["/health", "/v1/approvals/s1"] {
            let read = serve_raw(
                &host,
                json!({"method": "GET", "target": target,
                       "headers": {"Host": "localhost:8000", "Sec-Fetch-Site": "none"}}),
            );
            assert_eq!(read["status"], 200, "{target}: {read}");
        }
    }

    #[test]
    fn a_text_plain_post_of_run_from_a_foreign_origin_is_refused() {
        let host = everything();
        let body = r#"{"prompt":"run something"}"#;
        let from_a_page = json!({
            "method": "POST",
            "target": "/run",
            "body": body,
            "headers": {
                "Host": "127.0.0.1:8000",
                "Origin": "https://evil.example",
                "Content-Type": "text/plain;charset=UTF-8",
                "Content-Length": body.len().to_string(),
                "Sec-Fetch-Site": "cross-site",
            },
        });
        refused(&serve_raw(&host, from_a_page.clone()), 403);
        let mut no_metadata = from_a_page.clone();
        no_metadata["headers"]
            .as_object_mut()
            .unwrap()
            .remove("Sec-Fetch-Site");
        refused(&serve_raw(&host, no_metadata.clone()), 403);
        // without an Origin, the media type alone refuses it
        no_metadata["headers"]
            .as_object_mut()
            .unwrap()
            .remove("Origin");
        refused(&serve_raw(&host, no_metadata), 415);
        // a rebound host name
        let mut rebound = from_a_page.clone();
        rebound["headers"] =
            json!({"Host": "evil.example:8000", "Content-Type": "application/json"});
        refused(&serve_raw(&host, rebound), 403);
        assert!(
            host.names().is_empty(),
            "no handler ran: {:?}",
            host.names()
        );
    }

    #[test]
    fn a_non_browser_client_reaches_every_route() {
        let json_body = |method: &str, target: &str, body: &str| {
            json!({"method": method, "target": target, "body": body,
                   "headers": {"Host": "127.0.0.1:8000", "Content-Type": "application/json",
                               "Content-Length": body.len().to_string()}})
        };
        let bare = |method: &str, target: &str| json!({"method": method, "target": target, "headers": {"Host": "localhost:8000"}});
        let cases = [
            (bare("GET", "/health"), 200, "health"),
            (json_body("POST", "/run", r#"{"prompt":"hi"}"#), 200, "run"),
            (bare("GET", "/stream?prompt=hi"), 200, "stream"),
            (
                json_body("POST", "/stream", r#"{"prompt":"hi"}"#),
                200,
                "stream",
            ),
            (bare("GET", "/events?topic=t"), 200, "events"),
            (bare("GET", "/v1/approvals/s1"), 200, "approval_lookup"),
            (
                json_body("POST", "/resume/s1", r#"{"approved":true}"#),
                200,
                "approval_resume",
            ),
            (bare("GET", "/missing"), 404, ""),
        ];
        for (request, status, handler) in cases {
            let host = everything();
            let response = serve_raw(&host, request.clone());
            assert_eq!(response["status"], status, "{request}: {response}");
            if !handler.is_empty() && handler != "health" {
                assert_eq!(
                    host.names().first().map(String::as_str),
                    Some(handler),
                    "{request}"
                );
            }
        }
        // a token-protected non-loopback bind does not check the host name
        let host = everything();
        let public = serve_raw(
            &host,
            json!({"method": "POST", "target": "/run", "body": r#"{"prompt":"hi"}"#,
                   "options": {"host": "0.0.0.0", "auth_token": "t"},
                   "headers": {"Host": "agents.example:8000", "Authorization": "Bearer t",
                               "Content-Type": "application/json"}}),
        );
        assert_eq!(public["status"], 200, "{public}");
    }

    #[test]
    fn the_stream_route_answers_get_and_post_only() {
        let host = everything();
        for method in ["PUT", "DELETE", "PATCH", "OPTIONS", "HEAD", "TRACE"] {
            let response = serve(
                &host,
                json!({"method": method, "target": "/stream?prompt=p"}),
            );
            assert_eq!(response["status"], 405, "{method}: {response}");
            assert_eq!(response["headers"]["Allow"], "GET, POST", "{method}");
        }
        assert!(host.names().is_empty(), "{:?}", host.names());
    }

    #[test]
    fn no_spelling_of_the_stream_route_runs_the_agent_from_a_browser() {
        let host = everything();
        for (method, target) in [
            ("GET", "/stream?prompt=x"),
            ("get", "/stream?prompt=x"),
            ("HEAD", "/stream?prompt=x"),
            ("POST", "/stream"),
            ("GET", "/stream/?prompt=x"),
            ("GET", "//stream?prompt=x"),
            ("GET", "/./stream?prompt=x"),
            ("GET", "/x/../stream?prompt=x"),
            ("GET", "/%73tream?prompt=x"),
            ("GET", "/STREAM?prompt=x"),
            ("GET", "http://127.0.0.1:8000/stream?prompt=x"),
            ("POST", "/run"),
            ("post", "/run"),
            ("POST", "/run?x=1"),
            ("POST", "/resume/s1"),
            ("POST", "/v1/approvals/s1"),
        ] {
            for site in ["none", "cross-site", "same-site"] {
                let response = serve_raw(
                    &host,
                    json!({"method": method, "target": target, "body": "{}",
                           "headers": {"Host": "127.0.0.1:8000", "Content-Type": "application/json",
                                       "Sec-Fetch-Site": site}}),
                );
                assert_ne!(
                    response["status"], 200,
                    "{method} {target} ({site}): {response}"
                );
            }
        }
        assert!(
            host.names().is_empty(),
            "no handler ran: {:?}",
            host.names()
        );
    }
}

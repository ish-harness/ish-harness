//! The Streamable HTTP transport of the MCP specification, revision 2025-11-25 (unchanged in
//! this respect since 2025-06-18).
//!
//! Every client message is a POST to the one MCP endpoint with
//! `Accept: application/json, text/event-stream`. A request is answered with one JSON document or
//! with an SSE stream that carries the response, possibly after requests and notifications from
//! the server; the client answers the server's requests with further POSTs. The `Mcp-Session-Id`
//! the server returns with the `initialize` result is sent on every later message, together with
//! the negotiated `MCP-Protocol-Version`. A 404 on a message that carried it means the server
//! ended the session: as the specification requires, the client starts a new one with a fresh
//! `initialize` that carries no session id (see `NativeMcpClient`'s HTTP requests for when the
//! message is sent again). A new session is used by no message but `notifications/initialized`
//! until the server has accepted that notification. Closing the client ends the session with a
//! DELETE, as does a session id whose `initialize` failed or was answered after the client closed.
//!
//! The specification uses 400 Bad Request for a message that lacks a required session id, and
//! 404 Not Found for one whose session the server ended; only a 404 opens a new session. A server
//! that answers 400 for a session it ended does not follow the specification: its error reaches
//! the caller as it is.
//!
//! No redirect is followed: a message carries the server spec's headers (typically a credential)
//! and the session id, which must not reach another location. A redirect fails the message with
//! an error naming its status and target host.
//!
//! A transport built inside [`with_address_guard`] connects only where the guard says: every
//! connection it opens (the first one and each later one, after a pool timeout or a broken
//! connection) asks the guard for the addresses of the server's host and uses those and no other,
//! so the address that was checked is the address connected to. Such a transport uses no proxy
//! (a proxy would resolve the name itself).
//!
//! Not implemented, as the specification makes them optional: the GET stream for messages the
//! server sends outside a request, and resuming a broken stream with `Last-Event-ID`.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use super::transports::{McpTimeouts, RequestError, CLIENT_CLOSED, MCP_MAX_MESSAGE_BYTES};
use super::{client_result_for_id, MCP_MODERN_VERSION};
use ish_data_plane::sse::{SseDecoder, SseError};

const SESSION_HEADER: &str = "Mcp-Session-Id";
const PROTOCOL_HEADER: &str = "MCP-Protocol-Version";
const ACCEPT: &str = "application/json, text/event-stream";
/// Headers the transport sets itself; a server spec that gives one is refused.
const RESERVED_HEADERS: [&str; 8] = [
    "accept",
    "content-type",
    "content-length",
    "transfer-encoding",
    "mcp-session-id",
    "mcp-protocol-version",
    "mcp-method",
    "mcp-name",
];
/// How long closing waits for the server to acknowledge the session's end.
const DELETE_TIMEOUT: Duration = Duration::from_secs(5);

/// The session the server issued. Every change happens in one critical section: a message takes
/// the id it carries and the generation together ([`Session::outgoing`]), a 404 drops exactly
/// that id ([`Session::ended`]), an accepted `initialize` stores its id ([`Session::opened`]) and
/// an accepted `notifications/initialized` makes it the session every message uses
/// ([`Session::ready`]).
#[derive(Default, Debug)]
struct Session {
    id: Option<String>,
    /// Counts the session ids dropped after a 404, so a message that failed with an older id
    /// does not drop a newer one.
    generation: u64,
    phase: Phase,
    /// Set when the client is closed: no message is sent any more.
    closed: bool,
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Every message carries `id` (none before the first `initialize`, or for a server that
    /// issues no session).
    #[default]
    Ready,
    /// The server ended the session: a message other than `initialize` is held back.
    Ended,
    /// `initialize` was answered; only `notifications/initialized` may use the new id until the
    /// server accepts it. A failed, timed-out or cancelled notification leaves the session here,
    /// and the next message opens one again.
    Opening,
}

/// What a message carries, taken from the session in one step.
#[derive(Debug, PartialEq)]
enum Carry {
    /// Send it with this session id (none before the first `initialize`, or for `initialize`).
    Send {
        id: Option<String>,
        generation: u64,
    },
    /// No usable session: the server ended it, or a new one is being opened. Not sent.
    Expired,
    Closed,
}

const INITIALIZE: &str = "initialize";
const INITIALIZED: &str = "notifications/initialized";

impl Session {
    fn outgoing(&self, method: &str) -> Carry {
        let send = || Carry::Send {
            id: self.id.clone(),
            generation: self.generation,
        };
        if self.closed {
            Carry::Closed
        } else if method == INITIALIZE {
            Carry::Send {
                id: None,
                generation: self.generation,
            }
        } else {
            match self.phase {
                Phase::Ready => send(),
                Phase::Opening if method == INITIALIZED => send(),
                Phase::Opening | Phase::Ended => Carry::Expired,
            }
        }
    }

    /// A 404 for the id a message carried at `generation`; drops it unless a message that saw
    /// the same 404 already did.
    fn ended(&mut self, generation: u64) {
        if self.generation == generation {
            self.id = None;
            self.generation += 1;
            self.phase = Phase::Ended;
        }
    }

    /// An `initialize` sent at `generation` was answered and its result read: its id (if any)
    /// is stored for `notifications/initialized`. `false` when the answer came too late (the
    /// client was closed, or the state moved on): the id it carries is then nobody's.
    fn opened(&mut self, id: Option<String>, generation: u64) -> bool {
        if self.closed || self.generation != generation {
            return false;
        }
        self.id = id;
        self.phase = Phase::Opening;
        true
    }

    /// The server accepted `notifications/initialized` sent at `generation`: every message now
    /// uses the session.
    fn ready(&mut self, generation: u64) {
        if self.generation == generation && self.phase == Phase::Opening {
            self.phase = Phase::Ready;
        }
    }
}

/// Resolves the host of an MCP server (a name, or an IP address as written in its URL) to the
/// addresses a connection may go to, or refuses it with the reason. Called for every connection.
pub type AddressGuard =
    std::sync::Arc<dyn Fn(&str) -> Result<Vec<std::net::IpAddr>, String> + Send + Sync>;

tokio::task_local! {
    static ADDRESS_GUARD: AddressGuard;
}

/// Run `work` with `guard` as the address guard of every HTTP MCP transport built in it (the
/// transports keep it for their lifetime).
pub async fn with_address_guard<T>(
    guard: AddressGuard,
    work: impl std::future::Future<Output = T>,
) -> T {
    ADDRESS_GUARD.scope(guard, work).await
}

/// The name resolution of a guarded transport: the guard's answer, on the blocking pool (a guard
/// may ask the system resolver).
struct GuardedResolver(AddressGuard);

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let guard = self.0.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addresses = tokio::task::spawn_blocking(move || guard(&host))
                .await
                .map_err(|error| guard_refusal(error.to_string()))?
                .map_err(guard_refusal)?;
            let addresses: reqwest::dns::Addrs = Box::new(
                addresses
                    .into_iter()
                    .map(|ip| std::net::SocketAddr::new(ip, 0)),
            );
            Ok(addresses)
        })
    }
}

fn guard_refusal(reason: String) -> Box<dyn std::error::Error + Send + Sync> {
    format!("the address of the MCP server is refused: {reason}").into()
}

/// How a message ended when the server no longer knew its session id.
pub(crate) const SESSION_EXPIRED: &str =
    "MCP server ended the session (HTTP 404 for its Mcp-Session-Id)";

pub(crate) struct HttpTransport {
    client: reqwest::Client,
    url: String,
    /// Extra headers from the server spec (typically authentication). Their values are never
    /// written into an error or a log.
    headers: Vec<(String, String)>,
    session: Mutex<Session>,
    timeouts: McpTimeouts,
}

/// Where a message goes in the exchange; decides the headers it carries.
pub(crate) struct Outgoing<'a> {
    pub method: &'a str,
    pub params: &'a Value,
    pub protocol_version: &'a str,
    /// The `Mcp-Param-*` headers of a `tools/call` (2026-07-28): names and encoded values.
    pub param_headers: &'a [(String, String)],
}

/// The JSON-RPC error code of a server that found the headers of a request missing, malformed or
/// different from its body (`HeaderMismatch`, 2026-07-28); it comes with HTTP 400.
const HEADER_MISMATCH: i64 = -32020;

impl HttpTransport {
    pub(crate) fn new(
        url: String,
        headers: Option<HashMap<String, String>>,
        timeouts: McpTimeouts,
    ) -> Result<Self, String> {
        check_url(&url)?;
        // The whole of each request is bounded by its caller; here a connection may take the
        // request limit to open, and stay silent for as long as the longest request may take
        // (a tool call answered with one JSON body sends nothing until it is done).
        let mut builder = ish_models::transport::client_builder()
            .map_err(|error| format!("Failed to build HTTP client: {error}"))?
            .connect_timeout(timeouts.request)
            .read_timeout(timeouts.longest())
            .redirect(reqwest::redirect::Policy::none());
        if let Ok(guard) = ADDRESS_GUARD.try_with(Clone::clone) {
            // An address written in the URL is never resolved: it is checked here, once.
            let host = reqwest::Url::parse(&url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
                .unwrap_or_default();
            let literal = host.trim_start_matches('[').trim_end_matches(']');
            if literal.parse::<std::net::IpAddr>().is_ok() {
                guard(literal).map_err(|reason| {
                    format!("the address of the MCP server is refused: {reason}")
                })?;
            }
            builder = builder
                .no_proxy()
                .dns_resolver(std::sync::Arc::new(GuardedResolver(guard)));
        }
        let client = builder
            .build()
            .map_err(|error| format!("Failed to build HTTP client: {}", error_text(&error)))?;
        let mut headers: Vec<(String, String)> = headers.unwrap_or_default().into_iter().collect();
        headers.sort();
        if let Some((name, _)) = headers.iter().find(|(name, _)| {
            let name = name.to_ascii_lowercase();
            // `Mcp-Param-*` headers are made from the arguments of each tool call
            RESERVED_HEADERS.contains(&name.as_str()) || name.starts_with("mcp-param-")
        }) {
            return Err(format!(
                "MCP server header '{name}' is set by the transport itself and cannot be given in \
                 the server's headers"
            ));
        }
        for (name, value) in &headers {
            if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
                return Err(format!(
                    "MCP server header name '{name}' is not a valid HTTP header name"
                ));
            }
            if reqwest::header::HeaderValue::from_str(value).is_err() {
                return Err(format!(
                    "MCP server header '{name}' has a value that is not a valid HTTP header value"
                ));
            }
        }
        Ok(Self {
            client,
            // Sent exactly as configured: `/mcp` and `/mcp/` may be different endpoints.
            url,
            headers,
            session: Mutex::new(Session::default()),
            timeouts,
        })
    }

    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the server ended a session that has not been replaced yet (and the client is
    /// still open). Requests that failed on the same 404 see `false` once one of them opened
    /// the replacement.
    pub(crate) fn needs_new_session(&self) -> bool {
        let session = self.session();
        !session.closed && session.phase != Phase::Ready
    }

    fn post(
        &self,
        body: Vec<u8>,
        outgoing: &Outgoing<'_>,
        session_id: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut request = self.client.post(&self.url);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, ACCEPT);
        if outgoing.method != "initialize" {
            request = request.header(PROTOCOL_HEADER, outgoing.protocol_version);
        }
        // A reply to a server request has no method, so it carries no `Mcp-Method`.
        if outgoing.protocol_version == MCP_MODERN_VERSION && !outgoing.method.is_empty() {
            request = request.header("Mcp-Method", outgoing.method);
            if let Some(name) = outgoing
                .params
                .get("name")
                .or_else(|| outgoing.params.get("uri"))
                .and_then(Value::as_str)
            {
                request = request.header("Mcp-Name", super::param_headers::header_value(name));
            }
            for (name, value) in outgoing.param_headers {
                request = request.header(name, value);
            }
        }
        if let Some(id) = session_id {
            request = request.header(SESSION_HEADER, id);
        }
        request.body(body)
    }

    /// Sends a message and checks the status; returns the response and the session generation
    /// it was sent at. The session id is taken once, with its generation; `initialize` never
    /// carries one. A 404 on a message that carried the id drops it and fails with
    /// [`RequestError::SessionExpired`], for the client to open a new session. While the session
    /// is not usable (the server ended it, or a new one waits for `notifications/initialized`),
    /// a message other than `initialize` is not sent at all.
    async fn send(
        &self,
        body: Vec<u8>,
        outgoing: &Outgoing<'_>,
    ) -> Result<(reqwest::Response, u64), RequestError> {
        let carry = self.session().outgoing(outgoing.method);
        let (session_id, generation) = match carry {
            Carry::Send { id, generation } => (id, generation),
            Carry::Expired => return Err(RequestError::SessionExpired { sent: false }),
            Carry::Closed => return Err(RequestError::Transport(CLIENT_CLOSED.to_string())),
        };
        let response = self
            .post(body, outgoing, session_id.as_deref())
            .send()
            .await
            .map_err(|error| self.failure("HTTP request failed", &error))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND && session_id.is_some() {
            self.session().ended(generation);
            return Err(RequestError::SessionExpired { sent: true });
        }
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok());
            return Err(RequestError::Transport(format!(
                "MCP server {}",
                ish_data_plane::http_wire::redirect_refused(
                    status.as_u16(),
                    response.url().as_str(),
                    location
                )
            )));
        }
        if status == reqwest::StatusCode::BAD_REQUEST {
            // the one status whose body is read: a header mismatch says so in a JSON-RPC error
            let body = read_capped(response).await.unwrap_or_default();
            let error = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|message| message.get("error").cloned())
                .filter(|error| error.get("code").and_then(Value::as_i64) == Some(HEADER_MISMATCH));
            return Err(match error {
                Some(error) => {
                    // as long as the server made it: an error is bounded where it leaves the
                    // client, with a marker
                    let said = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    RequestError::HeaderMismatch(format!(
                        "MCP server refused the headers of the request (HTTP 400, \
                         HeaderMismatch): {said}"
                    ))
                }
                None => RequestError::Reply(format!("HTTP request returned status {status}")),
            });
        }
        if !status.is_success() {
            return Err(RequestError::Reply(format!(
                "HTTP request returned status {status}"
            )));
        }
        if outgoing.method == INITIALIZED {
            self.session().ready(generation);
        }
        Ok((response, generation))
    }

    /// Sends one request and returns its result. The caller bounds the whole exchange with the
    /// request timeout.
    pub(crate) async fn request(
        &self,
        request_id: u64,
        body: Vec<u8>,
        outgoing: Outgoing<'_>,
    ) -> Result<Value, RequestError> {
        let (response, generation) = self.send(body, &outgoing).await?;
        if outgoing.method != INITIALIZE {
            return self.read_result(response, request_id, &outgoing).await;
        }
        let issued = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let result = self.read_result(response, request_id, &outgoing).await;
        // The session `initialize` opened counts only once its result was read. An id that does
        // not become the session (the result failed, or came after the client closed) is ended
        // at once, so the server does not keep it.
        let kept = result.is_ok() && self.session().opened(issued.clone(), generation);
        if let (false, Some(id)) = (kept, issued) {
            self.end_session(id, outgoing.protocol_version).await;
        }
        result
    }

    async fn read_result(
        &self,
        response: reqwest::Response,
        request_id: u64,
        outgoing: &Outgoing<'_>,
    ) -> Result<Value, RequestError> {
        let event_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(is_event_stream);
        let expected = json!(request_id);
        if event_stream {
            return self.read_event_stream(response, &expected, outgoing).await;
        }
        let body = read_capped(response).await.map_err(|error| {
            error.unwrap_or_else(|error| self.failure("HTTP response failed", &error))
        })?;
        let message: Value = serde_json::from_slice(&body).map_err(|error| {
            RequestError::Reply(format!("Invalid JSON response from HTTP server: {error}"))
        })?;
        client_result_for_id(&message, Some(&expected)).map_err(RequestError::Reply)
    }

    /// A reqwest failure as a request error: a timeout (connect or read) as such, anything else
    /// as a transport failure; the URL's secrets are removed either way.
    fn failure(&self, context: &str, error: &reqwest::Error) -> RequestError {
        if error.is_timeout() {
            let limit = if error.is_connect() {
                self.timeouts.request
            } else {
                self.timeouts.longest()
            };
            RequestError::Timeout(format!(
                "MCP request timed out after {limit:?} ({context}: {})",
                error_text(error)
            ))
        } else {
            RequestError::Transport(format!("{context}: {}", error_text(error)))
        }
    }

    /// Sends a notification or a reply to a server request; the server answers 202 Accepted.
    pub(crate) async fn deliver(
        &self,
        body: Vec<u8>,
        outgoing: Outgoing<'_>,
    ) -> Result<(), RequestError> {
        self.send(body, &outgoing).await.map(|_| ())
    }

    /// Reads an SSE response until the message that answers `expected`, answering the server's
    /// requests on the way. Notifications are ignored.
    async fn read_event_stream(
        &self,
        mut response: reqwest::Response,
        expected: &Value,
        outgoing: &Outgoing<'_>,
    ) -> Result<Value, RequestError> {
        let mut parser =
            SseDecoder::new(MCP_MAX_MESSAGE_BYTES).with_max_event_bytes(MCP_MAX_MESSAGE_BYTES);
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|error| self.failure("HTTP response stream failed", &error))?;
            let Some(chunk) = chunk else {
                let ran = match outgoing.method {
                    "tools/call" => "; the tool call may have run",
                    _ => "",
                };
                return Err(RequestError::Transport(format!(
                    "MCP server closed the event stream without answering the request{ran}"
                )));
            };
            for event in parser.push(&chunk).map_err(event_stream_error)? {
                let Ok(message) = serde_json::from_str::<Value>(&event.data) else {
                    continue;
                };
                let messages = match message {
                    Value::Array(items) => items,
                    single => vec![single],
                };
                for message in messages {
                    if let Some(reply) = server_request_reply(&message) {
                        let body = serde_json::to_vec(&reply).unwrap_or_default();
                        let _ = self
                            .deliver(
                                body,
                                Outgoing {
                                    method: "",
                                    params: &Value::Null,
                                    protocol_version: outgoing.protocol_version,
                                    param_headers: &[],
                                },
                            )
                            .await;
                        continue;
                    }
                    if message.get("method").is_none() && message.get("id") == Some(expected) {
                        return client_result_for_id(&message, Some(expected))
                            .map_err(RequestError::Reply);
                    }
                }
            }
        }
    }

    /// Ends the session the server issued, if any. A server may refuse (405); that is fine.
    pub(crate) async fn close(&self, protocol_version: &str) {
        let id = {
            let mut session = self.session();
            session.closed = true;
            session.id.take()
        };
        if let Some(id) = id {
            self.end_session(id, protocol_version).await;
        }
    }

    /// Sends the DELETE that ends session `id`. A server may refuse (405); that is fine.
    async fn end_session(&self, id: String, protocol_version: &str) {
        let mut request = self.client.delete(&self.url);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let request = request
            .header(SESSION_HEADER, id)
            .header(PROTOCOL_HEADER, protocol_version);
        let _ = tokio::time::timeout(DELETE_TIMEOUT, request.send()).await;
    }
}

/// The reply to a request the server sent (it carries a `method` and an id): an empty result for
/// `ping`, "method not found" for anything else. `None` for responses and notifications.
pub(crate) fn server_request_reply(message: &Value) -> Option<Value> {
    let method = message.get("method").and_then(Value::as_str)?;
    let id = message.get("id").filter(|id| !id.is_null())?;
    Some(if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("Method not found: {method}")},
        })
    })
}

fn too_large() -> RequestError {
    RequestError::Reply(format!(
        "MCP server sent a message larger than {MCP_MAX_MESSAGE_BYTES} bytes; it was discarded"
    ))
}

/// Reads a whole response body, refusing one over the message cap (`Ok` of the error) or failing
/// with the read error (`Err`).
async fn read_capped(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, Result<RequestError, reqwest::Error>> {
    if response
        .content_length()
        .is_some_and(|length| length > MCP_MAX_MESSAGE_BYTES as u64)
    {
        return Err(Ok(too_large()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Err)? {
        if body.len() + chunk.len() > MCP_MAX_MESSAGE_BYTES {
            return Err(Ok(too_large()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Whether a `Content-Type` value names an event stream: the media type is compared without
/// regard to case and its parameters (`; charset=utf-8`) are ignored.
fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// A decoder failure on an SSE reply as a request error: an event over the message cap is
/// refused like any other oversized message.
fn event_stream_error(error: SseError) -> RequestError {
    match error {
        SseError::LineTooLong(_) | SseError::EventTooLarge(_) => too_large(),
        SseError::InvalidUtf8(detail) => RequestError::Reply(format!(
            "MCP server sent an event stream that is not valid UTF-8 ({detail})"
        )),
    }
}

/// The text of a reqwest error and of its causes (refused connection, DNS, TLS: reqwest's own
/// text names only the kind of failure), with its URL reduced to its origin (a hosted MCP URL
/// often carries a secret in its path, and the model sees these errors).
fn error_text(error: &reqwest::Error) -> String {
    ish_data_plane::http_wire::redact_error_text_to_origin(
        &ish_data_plane::http_wire::error_chain_text(error),
        error.url().map(reqwest::Url::as_str),
    )
}

/// Refuses a server URL the client could never reach: not a URL, or not `http`/`https` with a
/// host. The URL is not repeated (it may carry a secret); its origin is, when it has one.
fn check_url(url: &str) -> Result<(), String> {
    if url.trim().is_empty() {
        return Err("MCP server URL is empty".to_string());
    }
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| format!("MCP server URL is not a valid URL ({error})"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "MCP server URL must use http or https, not '{}'",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("MCP server URL has no host".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{event_stream_error, is_event_stream, server_request_reply};
    use ish_data_plane::sse::SseDecoder;
    use serde_json::json;

    fn data(parser: &mut SseDecoder, chunk: &[u8]) -> Vec<String> {
        parser
            .push(chunk)
            .map_err(event_stream_error)
            .unwrap()
            .into_iter()
            .map(|event| event.data)
            .collect()
    }

    use super::{Carry, Session, INITIALIZE, INITIALIZED};

    fn send(id: Option<&str>, generation: u64) -> Carry {
        Carry::Send {
            id: id.map(str::to_string),
            generation,
        }
    }

    /// The session's state moves in single steps: `initialize` never carries an id, a message is
    /// held back while the session is ended or a new one waits for `notifications/initialized`
    /// (which alone carries the new id), and the new id is used by everyone once that
    /// notification is accepted.
    #[test]
    fn session_state_changes_in_single_steps() {
        let mut session = Session::default();
        assert_eq!(session.outgoing(INITIALIZE), send(None, 0));
        assert!(session.opened(Some("sess-1".into()), 0));
        assert_eq!(session.outgoing("tools/list"), Carry::Expired);
        assert_eq!(session.outgoing(INITIALIZED), send(Some("sess-1"), 0));
        session.ready(0);
        assert_eq!(session.outgoing("tools/list"), send(Some("sess-1"), 0));
        assert_eq!(session.outgoing(INITIALIZE), send(None, 0));
        // Two messages saw the same 404: the id is dropped once.
        session.ended(0);
        session.ended(0);
        assert_eq!(session.generation, 1);
        assert_eq!(session.outgoing("tools/list"), Carry::Expired);
        assert_eq!(session.outgoing(INITIALIZED), Carry::Expired);
        // An `initialize` answered for an older generation changes nothing.
        assert!(!session.opened(Some("stale".into()), 0));
        assert_eq!(session.outgoing("tools/list"), Carry::Expired);
        assert!(session.opened(Some("sess-2".into()), 1));
        // A stale `ready` does not make the new session usable.
        session.ready(0);
        assert_eq!(session.outgoing("tools/call"), Carry::Expired);
        session.ready(1);
        assert_eq!(session.outgoing("tools/call"), send(Some("sess-2"), 1));
        session.closed = true;
        assert_eq!(session.outgoing(INITIALIZE), Carry::Closed);
        assert!(!session.opened(Some("late".into()), 1));
    }

    /// A reply to a server request (no method) carries no `Mcp-Method` header.
    #[test]
    fn a_reply_to_a_server_request_carries_no_mcp_method() {
        let transport = super::HttpTransport::new(
            "http://127.0.0.1:9/mcp".into(),
            None,
            super::McpTimeouts::of(Some(1.0)).unwrap(),
        )
        .unwrap();
        let headers = |method: &str| {
            transport
                .post(
                    Vec::new(),
                    &super::Outgoing {
                        method,
                        params: &json!({}),
                        protocol_version: super::MCP_MODERN_VERSION,
                        param_headers: &[],
                    },
                    None,
                )
                .build()
                .unwrap()
                .headers()
                .clone()
        };
        assert!(headers("").get("mcp-method").is_none());
        assert_eq!(headers("tools/list")["mcp-method"], "tools/list");
    }

    /// `Mcp-Name` carries the tool name or resource URI: plain when a header can carry it as
    /// plain ASCII, else in the Base64 form of the 2026-07-28 specification.
    #[test]
    fn mcp_name_is_sent_plain_or_in_the_base64_form() {
        let transport = super::HttpTransport::new(
            "http://127.0.0.1:9/mcp".into(),
            None,
            super::McpTimeouts::of(Some(1.0)).unwrap(),
        )
        .unwrap();
        let named = |name: &str| {
            transport
                .post(
                    Vec::new(),
                    &super::Outgoing {
                        method: "tools/call",
                        params: &json!({"name": name}),
                        protocol_version: super::MCP_MODERN_VERSION,
                        param_headers: &[],
                    },
                    None,
                )
                .build()
                .map(|request| request.headers().get("mcp-name").cloned())
        };
        // A name a header cannot carry as plain ASCII is sent in the specification's Base64 form
        // (its own example is the second one); a plain name and a plain URI are sent as they are.
        for (name, sent) in [
            ("météo", "=?base64?bcOpdMOpbw==?="),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            ("two\nlines", "=?base64?dHdvCmxpbmVz?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            (
                "=?base64?ZWNobw==?=",
                "=?base64?PT9iYXNlNjQ/WldOb2J3PT0/PQ==?=",
            ),
            ("echo", "echo"),
            ("get weather", "get weather"),
            (
                "file:///projects/myapp/config.json",
                "file:///projects/myapp/config.json",
            ),
        ] {
            assert_eq!(named(name).unwrap().unwrap(), sent, "{name:?}");
        }
        let read = transport
            .post(
                Vec::new(),
                &super::Outgoing {
                    method: "resources/read",
                    params: &json!({"uri": "file:///données"}),
                    protocol_version: super::MCP_MODERN_VERSION,
                    param_headers: &[],
                },
                None,
            )
            .build()
            .unwrap();
        assert_eq!(
            read.headers()["mcp-name"],
            "=?base64?ZmlsZTovLy9kb25uw6llcw==?="
        );
    }

    #[test]
    fn server_urls_and_headers_are_checked_at_start() {
        let start = |url: &str, headers: &[(&str, &str)]| {
            super::HttpTransport::new(
                url.into(),
                Some(
                    headers
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.to_string()))
                        .collect(),
                ),
                super::McpTimeouts::of(Some(1.0)).unwrap(),
            )
            .err()
        };
        assert_eq!(start("", &[]).unwrap(), "MCP server URL is empty");
        assert!(start("htps://h/x", &[]).unwrap().contains("not 'htps'"));
        assert!(start("ws://h/x", &[]).unwrap().contains("not 'ws'"));
        assert!(start("not a url", &[]).unwrap().contains("not a valid URL"));
        assert!(start("http://h/x", &[("Accept ", "x")])
            .unwrap()
            .contains("not a valid HTTP header name"));
        let value = start("http://h/x", &[("X-Key", "line\nbreak-s3cret")]).unwrap();
        assert!(value.contains("not a valid HTTP header value"), "{value}");
        assert!(!value.contains("s3cret"), "{value}");
        for name in ["Content-Length", "transfer-encoding"] {
            assert!(start("http://h/x", &[(name, "1")])
                .unwrap()
                .contains("set by the transport"));
        }
        assert!(start("https://h:8443/x?k=v", &[("X-Key", "v")]).is_none());
    }

    #[test]
    fn event_stream_parser_joins_data_lines_and_splits_events() {
        let mut parser = SseDecoder::new(1024);
        let mut events = data(
            &mut parser,
            b": comment\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\nid: 7\ndata: x",
        );
        events.extend(data(&mut parser, b"y\n\n"));
        assert_eq!(events, vec!["{\"a\":\n1}".to_string(), "xy".to_string()]);
    }

    #[test]
    fn a_bare_cr_ends_an_event_stream_line() {
        let mut parser = SseDecoder::new(1024);
        let events = data(&mut parser, b"data: {\"a\":\rdata: 1}\r\rdata: 2\r\r");
        assert_eq!(events, vec!["{\"a\":\n1}".to_string(), "2".to_string()]);
    }

    #[test]
    fn the_event_stream_media_type_ignores_case_and_parameters() {
        for value in [
            "text/event-stream",
            "Text/Event-Stream",
            " text/event-stream; charset=utf-8",
            "TEXT/EVENT-STREAM;charset=UTF-8",
        ] {
            assert!(is_event_stream(value), "{value}");
        }
        for value in [
            "application/json",
            "text/event-streams",
            "text/plain; x=text/event-stream",
        ] {
            assert!(!is_event_stream(value), "{value}");
        }
    }

    #[test]
    fn server_requests_get_answers_and_replies_do_not() {
        assert_eq!(
            server_request_reply(&json!({"jsonrpc":"2.0","id":3,"method":"ping"})),
            Some(json!({"jsonrpc":"2.0","id":3,"result":{}}))
        );
        assert_eq!(
            server_request_reply(&json!({"jsonrpc":"2.0","id":"a","method":"roots/list"})).unwrap()
                ["error"]["code"],
            -32601
        );
        assert_eq!(
            server_request_reply(&json!({"jsonrpc":"2.0","method":"notifications/x"})),
            None
        );
        assert_eq!(
            server_request_reply(&json!({"jsonrpc":"2.0","id":3,"result":{}})),
            None
        );
    }
}

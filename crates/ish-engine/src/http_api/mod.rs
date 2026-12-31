//! The session API over HTTP, transport-neutral: the routes as a function from a parsed request to
//! a JSON reply or an SSE stream. No sockets and no HTTP library here; `serve_http` (ish-core) and
//! ish-server each put their own listener in front of [`SessionApi::handle`].
//!
//! Errors have the codes of `UiErrorCode`: a failure before a stream opens is JSON `{code, error, details?}` with the
//! status of [`UiErrorCode::http_status`]; a failure after the stream opened (a model failure, a
//! context overflow, an interrupted turn) is already an `error` core event followed by `turn_end`
//! inside the stream, never an HTTP status.
//!
//! [`guard_request`] is the browser guard a listener runs on each request head before reading the
//! body (Host on a loopback bind, Origin, and a JSON `Content-Type` on a body).

use crate::request_members::{fields_of, only_declared};
use crate::session::{
    AddressGuard, ClientOrigin, LoadOptions, RequestNotice, Session, SessionHost, SessionState,
};
use crate::sse::SseStream;
use ish_data_plane::events::{
    ContentPart, McpServerSpec, NameValue, SessionOptions, SettingsChange, UiError, UiErrorCode,
};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

mod guard;
#[cfg(test)]
mod limits_tests;
#[cfg(test)]
mod manage_tests;
mod routes;
#[cfg(test)]
pub(crate) mod tests;

pub use guard::{guard_request, GuardRefusal};
use routes::Found;

/// The start options a create and a load take beside the others.
const SETTINGS: [&str; 6] = [
    "interactive",
    "answer_timeout_seconds",
    "commands",
    "settings_files",
    "additional_folders",
    "sandbox",
];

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
    /// Who asks, in the words of the server that took the request in: a message it sends keeps
    /// that, and its turn is built for it ([`crate::session::TurnBuild::origin`]).
    pub origin: Option<serde_json::Value>,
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

/// `reply` for a client that may not answer for a project: wherever a permission request is shown, the answer that
/// keeps a rule for the project is not offered. Answering with it is refused all the same.
fn without_project_answers(reply: ApiReply) -> ApiReply {
    fn strip(value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(strip),
            Value::Object(members) => {
                if let Some(Value::Array(options)) = members.get_mut("options") {
                    options.retain(|option| {
                        option["option_id"]
                            != ish_data_plane::events::PermissionOption::ALLOW_PROJECT
                    });
                }
                members.values_mut().for_each(strip);
            }
            _ => {}
        }
    }
    match reply {
        ApiReply::Json { status, mut body } => {
            strip(&mut body);
            ApiReply::Json { status, body }
        }
        ApiReply::Sse(stream) => ApiReply::Sse(stream.editing(strip)),
        ApiReply::NotMine => ApiReply::NotMine,
    }
}

/// What differs between the two servers that mount the API.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiPolicy {
    /// ish-server: session options may carry `agent` (model, provider, workspace tools).
    /// `serve_http`: the member is rejected with `invalid_request`.
    pub allow_agent_options: bool,
}

/// How long a request waits for the name of a client's MCP server to be looked up.
const NAME_LOOKUP_WAIT: Duration = Duration::from_secs(5);

/// Live sessions one server may hold at once by default ([`ClientLimits::max_sessions`]).
pub const DEFAULT_MAX_SESSIONS: usize = 64;
/// How long a server's session may stay idle by default before it is closed
/// ([`ClientLimits::idle_timeout`]).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long [`SessionApi::close_sessions`] waits for the sessions to close: what a close takes at
/// most ([`CLOSE_LIMIT`](crate::session::CLOSE_LIMIT); they close at the same time) and a margin.
pub const SESSION_CLOSE_DEADLINE: Duration =
    Duration::from_secs(crate::session::CLOSE_LIMIT.as_secs() + 2);

/// MCP servers a client may name for one session ([`SessionOptions::mcp_servers`], the
/// `mcp_servers` of a load): each is a connection (or, where allowed, a process) the server starts
/// and has to stop.
pub const MAX_SESSION_MCP_SERVERS: usize = 16;

/// What the clients of one server may do with sessions, and how many it keeps.
#[derive(Debug, Clone, Copy)]
pub struct ClientLimits {
    /// Sessions this server started or loaded that may be live at once; one more create or load
    /// is answered 503. A session that is closing counts until its close has finished.
    pub max_sessions: usize,
    /// A session this server started or loaded is closed (reason `idle`) once no turn runs, no
    /// event stream is open, no SDK handle holds it and no request named it for this long.
    /// `None`: never.
    pub idle_timeout: Option<Duration>,
    /// Session options and loads may name MCP servers with the `stdio` transport (a command the
    /// server starts). Refused with 403 otherwise.
    pub allow_stdio_mcp_servers: bool,
    /// Session options and loads may name HTTP MCP servers whose URL is, or resolves to, an
    /// address that is not public (loopback, private, link-local, ...). Refused with 403 otherwise.
    pub allow_private_mcp_servers: bool,
    /// Session options and loads may set `cwd`, and a session may be given additional folders.
    /// Refused with 403 otherwise.
    pub allow_cwd: bool,
    /// Clients may change which folders are trusted: the settings of a trusted folder can name
    /// programs that then run, so the option that allows it is `allow_stdio_mcp_servers`.
    pub allow_trust: bool,
    /// Clients may turn a session's sandbox off and let a command run outside it. Refused with 403
    /// otherwise.
    pub allow_unconfined: bool,
    /// Clients may delete a stored session with its history and outputs. Refused with 403
    /// otherwise; closing one is always allowed.
    pub allow_session_delete: bool,
}

impl ClientLimits {
    /// The limits for clients that may do on this host what the server's own process may, but not
    /// run commands outside the sandbox.
    pub fn trusted_clients() -> Self {
        Self {
            allow_stdio_mcp_servers: true,
            allow_private_mcp_servers: true,
            allow_cwd: true,
            allow_trust: true,
            allow_session_delete: true,
            ..Self::default()
        }
    }
}

impl Default for ClientLimits {
    /// Clients may not start processes, reach private addresses or pick a working directory
    /// through session options: a server names each thing it allows.
    fn default() -> Self {
        Self {
            max_sessions: DEFAULT_MAX_SESSIONS,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            allow_stdio_mcp_servers: false,
            allow_private_mcp_servers: false,
            allow_cwd: false,
            allow_trust: false,
            allow_unconfined: false,
            allow_session_delete: false,
        }
    }
}

/// The sessions one server started or loaded (made live), which it closes when it closes or when
/// they are idle.
#[derive(Default)]
struct Owned {
    state: Mutex<OwnedState>,
    reaper: AtomicBool,
    stop: CancellationToken,
    /// Told whenever a slot is given back.
    slot_freed: tokio::sync::Notify,
}

#[derive(Default)]
struct OwnedState {
    sessions: HashMap<String, Arc<Session>>,
    /// Creates and loads in progress that hold a slot.
    reserved: usize,
    /// The server closed: no new session.
    closed: bool,
    /// Keeps every reservation alive, in place of a create or load task that has not ended.
    #[cfg(test)]
    lingering: Option<Vec<Arc<Reservation>>>,
}

/// A slot for one session a create or load is making live.
struct Reservation {
    owned: Arc<Owned>,
    released: AtomicBool,
}

impl Reservation {
    /// Give the slot back (once: the session now holds it, or there is none).
    fn release(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            self.owned.state.lock().reserved -= 1;
            self.owned.slot_freed.notify_waiters();
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone)]
pub struct SessionApi {
    host: SessionHost,
    policy: ApiPolicy,
    limits: ClientLimits,
    owned: Arc<Owned>,
    /// Told of every request for the user of the sessions its clients use.
    request_notice: Option<Arc<RequestNotice>>,
    /// In place of [`ish_data_plane::net::public_addresses`] (tests: no name is resolved).
    public_addresses: Option<AddressGuard>,
}

/// What a client asked for (in a request, or when a session was stored), with the names its
/// members go by in a refusal.
struct ClientAsk<'a> {
    servers: &'a [McpServerSpec],
    servers_field: &'a str,
    cwd: Option<&'a str>,
    cwd_field: &'a str,
    folders: Option<&'a [String]>,
    /// What stands before the names of the other members: `options.` in a create.
    under: &'a str,
    /// The members are a stored session's, not this request's.
    stored: bool,
}

/// A server's rule on what its clients may ask for: at most [`MAX_SESSION_MCP_SERVERS`] MCP
/// servers (400), no stdio MCP server (a command on the host), no HTTP MCP server at an address
/// `guard` refuses, no working directory or additional folder (403).
/// `Some(reply)`: the refusal, naming the member (`field`) and, for a 403 (`forbidden`), the server
/// option that would allow it.
async fn refuse_client_options(
    limits: ClientLimits,
    guard: Option<AddressGuard>,
    asked: ClientAsk<'_>,
) -> Option<ApiReply> {
    let whose = if asked.stored {
        "the stored session's "
    } else {
        ""
    };
    let forbidden = |field: &str, why: String, option: &str| {
        Some(error_reply(
            UiError::forbidden(
                option,
                format!(
                    "{whose}'{field}' is refused: {why}; the host of this server allows it with \
                     the server option {option}"
                ),
            )
            .with_details(json!({ "field": field, "option": option, "stored": asked.stored })),
        ))
    };
    if asked.servers.len() > MAX_SESSION_MCP_SERVERS {
        let field = asked.servers_field;
        return Some(json_reply(
            400,
            bad(format!(
                "{whose}'{field}' names {} MCP servers: a session of this server has at most \
                 {MAX_SESSION_MCP_SERVERS}",
                asked.servers.len()
            ))
            .with_details(
                json!({ "field": field, "max_mcp_servers": MAX_SESSION_MCP_SERVERS,
                                  "stored": asked.stored }),
            )
            .to_body(),
        ));
    }
    // a spec that is not one is a malformed request, not a refused one
    if let Some(error) = asked
        .servers
        .iter()
        .find_map(|server| server.validate().err())
    {
        return Some(error_reply(error));
    }
    for server in asked.servers {
        match (server.transport.as_str(), &guard) {
            ("stdio", _) if !limits.allow_stdio_mcp_servers => {
                return forbidden(
                    asked.servers_field,
                    format!(
                        "MCP server '{}' uses the stdio transport, which runs a command on \
                         this server's host",
                        server.name
                    ),
                    "allow_stdio_mcp_servers",
                );
            }
            ("http", Some(guard)) => {
                // The same question the connection asks each time it is made (the session's MCP
                // client is given this guard), so a name that passes here and resolves elsewhere
                // later is refused then.
                let host = ish_data_plane::net::url_host(server.url.as_deref().unwrap_or(""));
                let checked = match host {
                    Ok(host) => {
                        let guard = guard.clone();
                        let lookup = tokio::task::spawn_blocking(move || guard(&host));
                        match tokio::time::timeout(NAME_LOOKUP_WAIT, lookup).await {
                            Ok(joined) => joined.unwrap_or_else(|error| Err(error.to_string())),
                            Err(_) => Err("its name was not looked up within 5 s".to_string()),
                        }
                    }
                    Err(error) => Err(error),
                };
                if let Err(refusal) = checked {
                    return forbidden(
                        asked.servers_field,
                        format!(
                            "MCP server '{}' must be at a public address ({refusal})",
                            server.name
                        ),
                        "allow_private_mcp_servers",
                    );
                }
            }
            _ => {}
        }
    }
    if !limits.allow_cwd && asked.cwd.is_some() {
        return forbidden(
            asked.cwd_field,
            "the clients of this server do not choose a session's working directory".into(),
            "allow_session_cwd",
        );
    }
    if !limits.allow_cwd && asked.folders.is_some_and(|folders| !folders.is_empty()) {
        return forbidden(
            &format!("{}additional_folders", asked.under),
            "the clients of this server do not add folders to a session".into(),
            "allow_session_cwd",
        );
    }
    None
}

/// A client on another machine has no use for the files of this one: the jobs it is told of do not
/// name them.
fn hide_log_paths(jobs: &mut Value) {
    for job in jobs.as_array_mut().into_iter().flatten() {
        if let Some(job) = job.as_object_mut() {
            job.remove("log_path");
        }
    }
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
                // two hex digits exactly: `from_str_radix` alone would take a sign (`%+f`)
                let hex = bytes
                    .get(index + 1..index + 3)
                    .filter(|pair| pair.iter().all(u8::is_ascii_hexdigit))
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

/// The names and values of a query, decoded.
fn query_pairs(query: Option<&str>) -> Result<Vec<(String, String)>, UiError> {
    let pairs = query.unwrap_or_default().split('&');
    pairs
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((percent_decode(name, true)?, percent_decode(value, true)?))
        })
        .collect()
}

fn query_param(query: Option<&str>, name: &str) -> Result<Option<String>, UiError> {
    let mut pairs = query_pairs(query)?.into_iter();
    Ok(pairs
        .find(|(given, _)| given == name)
        .map(|(_, value)| value))
}

/// Whether the query of a `DELETE /api/sessions/{id}` asks to delete the stored session.
pub fn deletes_stored(query: Option<&str>) -> bool {
    matches!(query_param(query, "stored"), Ok(Some(value)) if value == "true")
}

/// A JSON object body with only `allowed` members (`None`: the operation checks them). An empty body is `{}` when `optional`.
fn object_body(
    request: &ApiRequest,
    allowed: Option<&[&str]>,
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
    if let Some(allowed) = allowed {
        only_declared(&map, allowed)?;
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

/// The members a create and a load take for the session: those of both, and `more`.
fn start_options(more: &[&'static str]) -> Vec<&'static str> {
    [&["cwd", "mcp_servers"][..], &SETTINGS, more].concat()
}

/// The members of each server of `mcp_servers`, and of its `env` and `headers`, are declared ones: a misspelt
/// `headers` would else start the server without them.
fn declared_server_members(servers: &Value) -> Result<(), UiError> {
    for server in servers.as_array().into_iter().flatten() {
        let Some(server) = server.as_object() else {
            continue;
        };
        only_declared(server, fields_of::<McpServerSpec>())?;
        for list in ["env", "headers"] {
            let pairs = server.get(list).and_then(Value::as_array);
            for pair in pairs.into_iter().flatten().filter_map(Value::as_object) {
                only_declared(pair, fields_of::<NameValue>())?;
            }
        }
    }
    Ok(())
}

fn mcp_servers_member(map: &Map<String, Value>) -> Result<Option<Vec<McpServerSpec>>, UiError> {
    if let Some(servers) = map.get("mcp_servers") {
        declared_server_members(servers)?;
    }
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

/// Whether `request` has one of these methods and paths (`/api/sessions/{id}/<name>`).
fn is_one_of(request: &ApiRequest, routes: &[(&str, &str)]) -> bool {
    match session_segments(request).as_slice() {
        [_, name] => routes.contains(&(request.method.as_str(), name)),
        _ => false,
    }
}

/// The path segments of a session route, decoded as routing decodes them; none for another path.
fn session_segments(request: &ApiRequest) -> Vec<String> {
    let rest = request.path.strip_prefix("/api/sessions");
    let segments = rest.and_then(|rest| route_segments(rest).ok().flatten());
    segments.unwrap_or_default()
}

impl SessionApi {
    /// The session API of one server. Its limits are the caller's to state: no server gets a cap
    /// or an idle close it did not name.
    pub fn new(host: SessionHost, policy: ApiPolicy, limits: ClientLimits) -> Self {
        Self {
            host,
            policy,
            limits,
            owned: Arc::default(),
            request_notice: None,
            public_addresses: None,
        }
    }

    /// The same API, telling `notice` of every permission, question and plan that waits for the
    /// user in a session a client of this server made, loaded or named in a request.
    pub fn with_request_notice(mut self, notice: Arc<RequestNotice>) -> Self {
        self.request_notice = Some(notice);
        self
    }

    /// The same API with `guard` deciding which addresses are public.
    #[cfg(test)]
    pub(crate) fn with_public_addresses(mut self, guard: AddressGuard) -> Self {
        self.public_addresses = Some(guard);
        self
    }

    /// What decides the addresses of a client's HTTP MCP servers: `None` when the server lets its
    /// clients name any address.
    fn mcp_guard(&self) -> Option<AddressGuard> {
        if self.limits.allow_private_mcp_servers {
            return None;
        }
        Some(
            self.public_addresses.clone().unwrap_or_else(|| {
                Arc::new(|host: &str| ish_data_plane::net::public_addresses(host))
            }),
        )
    }

    /// The server's rules as a session open applies them: the client's HTTP MCP servers connect
    /// only where [`Self::mcp_guard`] allows, and what a client chose for a stored session is
    /// refused at its load as it would be in a create. The refusal's reply is left in `refused`.
    fn client_origin(&self, refused: &Arc<Mutex<Option<ApiReply>>>) -> ClientOrigin {
        let (limits, guard) = (self.limits, self.mcp_guard());
        let refused = refused.clone();
        ClientOrigin {
            keep: None,
            stop: self.owned.stop.clone(),
            allow_unconfined: limits.allow_unconfined,
            allow_trust: limits.allow_trust,
            mcp_guard: guard.clone(),
            admit: Arc::new(move |state: SessionState| {
                let (guard, refused) = (guard.clone(), refused.clone());
                Box::pin(async move {
                    let servers: &[McpServerSpec] = if state.client_set.mcp_servers {
                        &state.mcp_servers
                    } else {
                        &[]
                    };
                    let cwd = state.cwd.as_deref().filter(|_| state.client_set.cwd);
                    let folders = state.client_set.folders.then_some(&state.folders[..]);
                    let asked = ClientAsk {
                        servers,
                        servers_field: "mcp_servers",
                        cwd,
                        cwd_field: "cwd",
                        folders,
                        under: "",
                        stored: true,
                    };
                    match refuse_client_options(limits, guard, asked).await {
                        None => Ok(()),
                        Some(reply) => {
                            *refused.lock() = Some(reply);
                            Err(bad("the stored session is refused by this server"))
                        }
                    }
                })
            }),
        }
    }

    pub fn limits(&self) -> ClientLimits {
        self.limits
    }

    /// The ids of the live sessions this server started or loaded.
    pub fn owned_sessions(&self) -> Vec<String> {
        let mut state = self.owned.state.lock();
        state
            .sessions
            .retain(|_, session| !session.close_finished());
        state
            .sessions
            .values()
            .filter(|session| !session.is_closed())
            .map(|session| session.id().to_string())
            .collect()
    }

    /// Close the server's sessions (reason `server_closed`): the ones it started or loaded that no
    /// SDK handle holds; their turns are cancelled, jobs ended and MCP servers stopped, as a
    /// `DELETE` does. Creates and loads in progress are waited for too: the session they make is
    /// closed. Waits at most `deadline` (each close still runs to its end); a close that ended in
    /// time leaves every session free for the next server. The API starts and loads no session
    /// from then on.
    pub async fn close_sessions(&self, deadline: Duration) {
        let sessions: Vec<Arc<Session>> = {
            let mut state = self.owned.state.lock();
            state.closed = true;
            state.sessions.drain().map(|(_, session)| session).collect()
        };
        self.owned.stop.cancel();
        let closes = sessions
            .into_iter()
            .filter(|session| !session.is_held())
            .map(|session| async move { session.close_with("server_closed").await });
        let ended = async {
            futures::future::join_all(closes).await;
            loop {
                let freed = self.owned.slot_freed.notified();
                tokio::pin!(freed);
                // registered before the look, so a change after it is not missed
                freed.as_mut().enable();
                if self.owned.state.lock().reserved == 0 {
                    break;
                }
                freed.await;
            }
        };
        let _ = tokio::time::timeout(deadline, ended).await;
    }

    /// A slot for one more live session, or the 503 refusal.
    fn reserve(&self) -> Result<Reservation, ApiReply> {
        let mut state = self.owned.state.lock();
        if state.closed {
            return Err(json_reply(
                503,
                bad("this server is closing: it starts and loads no session").to_body(),
            ));
        }
        // A session that is closing holds its slot until the close has finished: its turn, jobs
        // and MCP servers are still being wound down.
        state
            .sessions
            .retain(|_, session| !session.close_finished());
        let max = self.limits.max_sessions;
        if state.sessions.len() + state.reserved >= max {
            return Err(json_reply(
                503,
                bad(format!(
                    "this server already holds its limit of {max} live sessions: close one \
                     (DELETE /api/sessions/{{id}}) or try again later"
                ))
                .with_details(json!({ "max_sessions": max }))
                .to_body(),
            ));
        }
        state.reserved += 1;
        Ok(Reservation {
            owned: self.owned.clone(),
            released: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    fn linger(&self, reservation: &Arc<Reservation>) {
        if let Some(kept) = &mut self.owned.state.lock().lingering {
            kept.push(reservation.clone());
        }
    }

    /// The server's notice hears of the session's requests from now on; what this gives ends once
    /// it was told of those that are open.
    fn follow(&self, session: &Session) -> impl std::future::Future<Output = ()> {
        let told = self.request_notice.as_ref();
        let told = told.and_then(|notice| session.tell_requests_to(notice));
        async move {
            if let Some(told) = told {
                // a store that could not be read has been reported
                let _ = told.await;
            }
        }
    }

    /// Record a session this server made live; it holds the slot of `reservation` from now on.
    fn adopt(&self, reservation: &Arc<Reservation>, session: &Arc<Session>) {
        drop(self.follow(session));
        let closed = {
            let mut state = self.owned.state.lock();
            if !state.closed {
                state
                    .sessions
                    .insert(session.id().to_string(), session.clone());
            }
            state.closed
        };
        if closed {
            // the slot goes with the session: the close of the server waits for it
            let (session, reservation) = (session.clone(), reservation.clone());
            tokio::spawn(async move {
                session.close_with("server_closed").await;
                reservation.release();
            });
            return;
        }
        reservation.release();
        if let Some(idle) = self.limits.idle_timeout {
            self.start_reaper(idle);
        }
    }

    /// Close the server's sessions that stayed idle for `idle`, checking a few times per period.
    fn start_reaper(&self, idle: Duration) {
        if self.owned.reaper.swap(true, Ordering::SeqCst) {
            return;
        }
        let owned = Arc::downgrade(&self.owned);
        let stop = self.owned.stop.clone();
        let period = (idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(30));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(period) => {}
                }
                let Some(owned) = owned.upgrade() else {
                    return;
                };
                let expired: Vec<Arc<Session>> = {
                    let mut state = owned.state.lock();
                    state
                        .sessions
                        .retain(|_, session| !session.close_finished());
                    state
                        .sessions
                        .values()
                        .filter(|session| !session.is_closed() && session.is_idle_for(idle))
                        .cloned()
                        .collect()
                };
                drop(owned);
                for session in expired {
                    tokio::spawn(async move { session.close_if_idle(idle).await });
                }
            }
        });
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
        let routed = self.route(&request, rest);
        let routed = match request.origin.clone() {
            Some(origin) => crate::session::with_origin(origin, routed).await,
            None => routed.await,
        };
        match routed {
            Ok(reply) if !self.limits.allow_trust => without_project_answers(reply),
            Ok(reply) => reply,
            Err(error) => error_reply(error),
        }
    }

    /// Whether `request` would open an event stream (`GET …/events`, `POST …/prompt`): decided
    /// with the same path decoding as routing, so a listener can reserve a stream slot before the
    /// request runs, whatever spelling of the path reached it.
    pub fn opens_stream(&self, request: &ApiRequest) -> bool {
        is_one_of(request, &[("GET", "events"), ("POST", "prompt")])
    }

    /// Whether `request` carries a message for a session, which may hold images (`POST …/prompt`,
    /// `POST …/queue`, `PATCH …/queue/{message_id}`), decided the same way.
    pub fn carries_message(&self, request: &ApiRequest) -> bool {
        let segments = session_segments(request);
        let changed = matches!(segments.as_slice(), [_, queue, _] if queue == "queue");
        is_one_of(request, &[("POST", "prompt"), ("POST", "queue")])
            || (request.method == "PATCH" && changed)
    }

    async fn route(&self, request: &ApiRequest, rest: &str) -> Result<ApiReply, UiError> {
        let Some(segments) = route_segments(rest)? else {
            return Ok(not_found_route(format!("no route {}", request.path)));
        };
        let method = request.method.as_str();
        let parts: Vec<&str> = segments.iter().map(String::as_str).collect();
        // a request that names a live session is client activity (idle expiry)
        if let Some(Ok(session)) = parts.first().map(|id| self.host.session(id)) {
            session.touch();
            self.follow(&session).await;
        }
        match (parts.as_slice(), method) {
            ([], "POST") => self.create(request).await,
            ([], "GET") => self.list(request).await,
            ([], _) => Ok(wrong_method(method, &request.path)),

            ([id], "DELETE") => self.close(id, request).await,
            // no session has this id: ids are UUIDs
            (["search"], "POST") => self.search(request).await,
            (["search"], _) => Ok(wrong_method(method, &request.path)),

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
            ([_, "prompt" | "load" | "cancel" | "mode" | "config" | "events"], _)
            | ([_, "permissions", _], _) => Ok(wrong_method(method, &request.path)),
            ([id, rest @ ..], _) => match routes::find(rest, request)? {
                Found::Operation(operation, members) => {
                    self.operation(id, operation, members).await
                }
                Found::WrongMethod => Ok(wrong_method(method, &request.path)),
                Found::None => Ok(not_found_route(format!("no route {}", request.path))),
            },
        }
    }

    async fn create(&self, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let body = object_body(request, Some(&["options"]), true)?;
        let options = match body.get("options") {
            None | Some(Value::Null) => SessionOptions::default(),
            Some(Value::Object(map)) => {
                only_declared(map, &start_options(&["mode", "agent"]))?;
                mcp_servers_member(map)?;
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
        let asked = ClientAsk {
            servers: &options.mcp_servers,
            servers_field: "options.mcp_servers",
            cwd: options.cwd.as_deref(),
            cwd_field: "options.cwd",
            folders: options.settings.additional_folders.as_deref(),
            under: "options.",
            stored: false,
        };
        if let Some(refused) = refuse_client_options(self.limits, self.mcp_guard(), asked).await {
            return Ok(refused);
        }
        let reservation = match self.reserve() {
            Ok(reservation) => Arc::new(reservation),
            Err(refused) => return Ok(refused),
        };
        let mut origin = self.client_origin(&Arc::default());
        origin.keep = Some(reservation.clone());
        #[cfg(test)]
        self.linger(&reservation);
        let session = self
            .host
            .start_session_for_client(options, origin)
            .await
            // no session holds the slot: given back before the reply
            .inspect_err(|_| reservation.release())?;
        self.adopt(&reservation, &session);
        Ok(ok(json!({ "session_id": session.id() })))
    }

    async fn prompt(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, Some(&["text", "parts"]), false)?;
        let parts: Vec<ContentPart> = match (body.get("text"), body.get("parts")) {
            (Some(Value::String(text)), None) => vec![ContentPart::Text { text: text.clone() }],
            (None, Some(parts)) => crate::session::prompt_parts(parts)?,
            (Some(_), Some(_)) => return Err(bad("send 'text' or 'parts', not both")),
            (Some(_), None) => return Err(bad("'text' must be a string")),
            (None, None) => return Err(bad("send 'text' or 'parts'")),
        };
        let turn = session.prompt(parts).await?;
        Ok(ApiReply::Sse(SseStream::from_turn(turn)))
    }

    pub(super) async fn load(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let mut body = object_body(request, None, true)?;
        only_declared(&body, &start_options(&[]))?;
        let servers = mcp_servers_member(&body)?;
        body.remove("mcp_servers");
        let cwd = match body.remove("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(cwd)) => Some(cwd),
            Some(_) => return Err(bad("'cwd' must be a string")),
        };
        let settings: SettingsChange = serde_json::from_value(Value::Object(body))
            .map_err(|error| bad(format!("invalid session options: {error}")))?;
        let asked = ClientAsk {
            servers: servers.as_deref().unwrap_or_default(),
            servers_field: "mcp_servers",
            cwd: cwd.as_deref(),
            cwd_field: "cwd",
            folders: settings.additional_folders.as_deref(),
            under: "",
            stored: false,
        };
        if let Some(refused) = refuse_client_options(self.limits, self.mcp_guard(), asked).await {
            return Ok(refused);
        }
        // A load that makes a session live takes a slot; one of a live session does not. The slot
        // is taken first; with none left, only a load of a session that is live and open goes on.
        let reservation = match self.reserve() {
            Ok(reservation) => Some(Arc::new(reservation)),
            // (a live session that is closing holds its slot until the close ends: a load of it
            // waits behind that close and then asks for the slot again)
            Err(refused) => match self.host.session(id) {
                Ok(_) => None,
                Err(_) => return Ok(refused),
            },
        };
        // What a client chose when the session was stored (its servers, its working directory) is
        // held to this server's rules of now, before anything of the session is started.
        let refused = Arc::default();
        let mut origin = self.client_origin(&refused);
        origin.keep = reservation.clone().map(|slot| slot as _);
        #[cfg(test)]
        if let Some(reservation) = &reservation {
            self.linger(reservation);
        }
        // a slot no session will hold is given back before the reply
        let release = || {
            if let Some(reservation) = &reservation {
                reservation.release();
            }
        };
        let options = LoadOptions {
            cwd,
            mcp_servers: servers,
            settings,
        };
        let loaded = match self.host.load_session_for_client(id, options, origin).await {
            Ok(loaded) => loaded,
            Err(error) => {
                release();
                return match refused.lock().take() {
                    Some(reply) => Ok(reply),
                    None => Err(error),
                };
            }
        };
        if loaded.newly_live {
            // without a slot: the live session this load counted on closed meanwhile
            match reservation
                .clone()
                .map_or_else(|| self.reserve().map(Arc::new), Ok)
            {
                Ok(reservation) => self.adopt(&reservation, &loaded.session),
                Err(refused) => {
                    loaded.session.close_with("closed").await;
                    return Ok(refused);
                }
            }
        }
        if !loaded.newly_live {
            release();
        }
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
                let events = self.host.stored_reader(id, after.unwrap_or(0))?;
                Ok(ApiReply::Sse(SseStream::from_stored(events)))
            }
        }
    }

    fn set_mode(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, Some(&["mode"]), false)?;
        let mode = string_member(&body, "mode")?;
        session.set_mode(&mode)?;
        Ok(ok(json!({ "mode": session.mode().as_str() })))
    }

    fn set_config(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let session = self.host.session(id)?;
        let body = object_body(request, Some(&["key", "value"]), false)?;
        let key = string_member(&body, "key")?;
        let value = body
            .get("value")
            .cloned()
            .ok_or_else(|| bad("'value' is required"))?;
        let option = session.set_config_from(&key, value, self.limits.allow_unconfined)?;
        Ok(ok(json!({ "option": option })))
    }

    /// `DELETE …/{id}` closes the session, which stays stored; one that is closed already is no error. `warnings` in the answer: what the close could not wait for. With `?stored=true` it is deleted.
    async fn close(&self, id: &str, request: &ApiRequest) -> Result<ApiReply, UiError> {
        let query = request.query.as_deref();
        match query_param(query, "stored")?.as_deref() {
            _ if deletes_stored(query) => {
                routes::may_delete(self.limits)?;
                let mut deleted = json!(self.host.delete_session(id).await?);
                hide_log_paths(&mut deleted["jobs_not_ended"]);
                Ok(ok(deleted))
            }
            // one that is stored but not open, as after a time of no use, is closed already
            None | Some("false") => match self.host.close_session(id).await {
                Err(error) if error.code == UiErrorCode::SessionNotFound => {
                    self.host.known(id)?;
                    Ok(ok(json!({})))
                }
                closed => match closed? {
                    said if said.is_empty() => Ok(ok(json!({}))),
                    said => Ok(ok(json!({ "warnings": said }))),
                },
            },
            Some(_) => Err(bad("'stored' must be true or false")),
        }
    }
}

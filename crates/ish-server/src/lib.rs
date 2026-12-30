#[cfg(test)]
#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

mod conn;
mod db_threads;
mod sessions;
mod ssrf;

/// The one rule of a route that reads a body: it is a JSON object, and holds only members the route
/// declares. [`request_body::RequestBody`] is what a route is handed, so it cannot read one without
/// naming them.
mod request_body {
    use super::{json, json_response, model_request_refused, ApiResponse, StatusCode, UiErrorCode};
    use serde_json::{Map, Value};

    pub(crate) use ish_engine::request_members::{undeclared, unknown_option};

    /// The body of a request, as it was received.
    pub(crate) struct RequestBody(Vec<u8>);

    impl RequestBody {
        pub(crate) fn new(bytes: Vec<u8>) -> Self {
            Self(bytes)
        }

        /// The body of a route whose refusals carry no code.
        pub(crate) fn object(&self, options: &[&str]) -> Result<Value, Box<ApiResponse>> {
            self.read(options, |message| {
                json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": message}),
                )
            })
            .map(Value::Object)
        }

        /// The body of a route whose refusals carry a `code`.
        pub(crate) fn coded_members(
            &self,
            options: &[&str],
        ) -> Result<Map<String, Value>, Box<ApiResponse>> {
            self.read(options, |message| {
                model_request_refused(
                    StatusCode::BAD_REQUEST,
                    UiErrorCode::InvalidArgument,
                    "field",
                    message,
                )
            })
        }

        /// The bytes for the routes under `/api/sessions`, which the session API reads and whose members it
        /// checks itself ([`ish_engine::http_api`]). The bytes stay here: a path that is none of its routes goes on.
        pub(crate) fn session(&self) -> Vec<u8> {
            self.0.clone()
        }

        /// The bytes of a body whose format is open by design: OTLP/JSON, whose receivers ignore
        /// the fields they do not know.
        pub(crate) fn otlp(self) -> Vec<u8> {
            self.0
        }

        fn read(
            &self,
            options: &[&str],
            unknown: impl FnOnce(String) -> ApiResponse,
        ) -> Result<Map<String, Value>, Box<ApiResponse>> {
            let refused = |message: &str| {
                json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": message}),
                )
            };
            match serde_json::from_slice(&self.0) {
                Ok(Value::Object(map)) => match undeclared(&map, options) {
                    Some(name) => Err(Box::new(unknown(unknown_option(name, options)))),
                    None => Ok(map),
                },
                Ok(_) => Err(Box::new(refused("Request body must be a JSON object"))),
                Err(_) => Err(Box::new(refused("Invalid JSON body"))),
            }
        }
    }
}
use request_body::RequestBody;
pub use sessions::ServerSessionFactory;

use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ish_data_plane::events::{UiError, UiErrorCode};
use ish_data_plane::mask_budget::{MaskBudget, OverBudget};
use ish_data_plane::redact::Redactor;
use ish_data_plane::types::Warning;
use parking_lot::RwLock;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct BlackboardEntry {
    pub key: String,
    pub author: String,
    pub preview: String,
    pub revision: u64,
    pub timestamp: f64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct AuditEntry {
    pub sequence: u64,
    pub timestamp: f64,
    pub event_type: String,
    pub prev_hash: String,
    pub entry_hash: String,
    pub details: Value,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SkillRegistryEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub prompt: String,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UserRole {
    Admin,
    Developer,
    Auditor,
}

impl UserRole {
    #[allow(clippy::should_implement_trait)] // Preserve the existing infallible role-normalization API.
    pub fn from_str(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "admin" => UserRole::Admin,
            "auditor" => UserRole::Auditor,
            _ => UserRole::Developer,
        }
    }
}

#[derive(Clone)]
pub struct AuthIdentity {
    /// The first 12 characters of the key's SHA-256 hash, never of the key.
    pub key_prefix: String,
    pub tenant: String,
    pub role: UserRole,
}

impl AuthIdentity {
    /// What a session keeps with a message of this caller: what the server's rules for its turn
    /// ask for. (Not the key: the rules hold for whoever has the role.)
    pub(crate) fn origin(&self) -> Value {
        json!({"tenant": self.tenant, "role": self.role})
    }

    /// The caller [`Self::origin`] was made from, as far as the rules ask for it.
    pub(crate) fn from_origin(origin: &Value) -> Option<Self> {
        Some(Self {
            key_prefix: String::new(),
            tenant: origin["tenant"].as_str()?.to_string(),
            role: serde_json::from_value(origin["role"].clone()).ok()?,
        })
    }
}

#[derive(Default)]
pub struct RateLimiter {
    pub requests: HashMap<String, Vec<f64>>,
}

impl RateLimiter {
    pub fn check_and_record(&mut self, key: &str, limit_per_minute: usize) -> bool {
        let now = chrono::Utc::now().timestamp() as f64;
        let window_start = now - 60.0;
        let mut remove_stale_key = false;
        if let Some(timestamps) = self.requests.get_mut(key) {
            timestamps.retain(|&t| t > window_start);
            remove_stale_key = timestamps.is_empty();
        }
        if remove_stale_key {
            self.requests.remove(key);
        }
        if limit_per_minute == 0 {
            return false;
        }
        let timestamps = self.requests.entry(key.to_string()).or_default();
        if timestamps.len() >= limit_per_minute {
            false
        } else {
            timestamps.push(now);
            true
        }
    }
}

pub struct AppState {
    pub workspace: PathBuf,
    pub db_path: PathBuf,
    pub ui_dir: Option<PathBuf>,
    pub blackboard: RwLock<HashMap<String, BlackboardEntry>>,
    pub skills: RwLock<HashMap<String, SkillRegistryEntry>>,
    pub api_keys: RwLock<HashMap<String, (String, UserRole)>>,
    pub tenant_quotas: RwLock<HashMap<String, usize>>,
    pub rate_limiter: RwLock<RateLimiter>,
    /// The ISH core the control plane calls for ABI operations (`crypto.info`, `model.decide`).
    pub core: Arc<dyn CoreHost>,
    /// CORS, rate limits, blob directory and provider keys, resolved once at start.
    pub settings: ResolvedSettings,
    /// The session routes (`/api/sessions/...`) over the session store at `<data dir>/sessions.db`.
    pub sessions: ish_engine::http_api::SessionApi,
    /// The factory behind `sessions`, to drop what it keeps for a session that was closed.
    session_factory: Arc<ServerSessionFactory>,
    /// Per-route buckets (`/api/decide`, OTLP ingest), apart from the per-tenant buckets of
    /// `rate_limiter` so that no tenant name can share a bucket with a route.
    route_limiter: RwLock<RateLimiter>,
    /// Connection, read and `/api/decide` bounds.
    limits: ServerLimits,
    /// One permit per `/api/decide` call in flight.
    decide_slots: Arc<tokio::sync::Semaphore>,
    /// The last audit entry this server verified or wrote (sequence, hash): an append verifies
    /// only the entries after it.
    audit_head: parking_lot::Mutex<Option<(u64, String)>>,
    /// The threads every database call of a request runs on (never an async worker).
    db: db_threads::DbThreads,
    /// Requests in flight that are counted by key (ingest requests, a tenant's reads).
    in_flight: Arc<InFlight>,
    /// Slots of open session event streams ([`MAX_EVENT_STREAMS`]).
    event_streams: Arc<tokio::sync::Semaphore>,
    /// The last verification of the whole audit chain for `GET /api/audit` (when it ended, as
    /// Unix time, and its result), held while one runs; how many have ended; and how many
    /// callers wait for the one that runs.
    audit_check: parking_lot::Mutex<Option<(f64, Result<(), String>)>>,
    audit_checks: std::sync::atomic::AtomicU64,
    audit_check_waiters: std::sync::atomic::AtomicUsize,
    /// The blob stores `GET /api/blobs` has read, by folder: a store's folder is listed again
    /// only for a handle its listing does not answer.
    blob_tables: parking_lot::Mutex<HashMap<PathBuf, ish_data_plane::BlobTable>>,
}

/// Connections served at once; one more is answered 503 and closed (as the session servers of
/// ish-core do).
const MAX_CONNECTIONS: usize = 256;
/// How many of the connections may be long-lived session event streams: all but an eighth, kept
/// for short requests, so a server full of open streams still answers the requests that control
/// or close them (the share the core's own session listener keeps). One more stream is answered
/// 503.
const MAX_EVENT_STREAMS: usize = MAX_CONNECTIONS - MAX_CONNECTIONS / 8;
/// Refusals of connections over the cap written at once; beyond them a connection is dropped.
const MAX_REFUSALS: usize = 16;
/// Longest wait for a request's head, on a new or a kept-alive connection.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for a request's whole body.
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
/// Pause after a failed `accept` (out of descriptors), so the loop does not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// Threads for database reads; one more thread does every write, in arrival order.
const DB_READ_THREADS: usize = 8;
/// Database jobs that may wait for the read threads, and for the write thread; one more is
/// answered 503.
const DB_QUEUE: usize = 64;
/// `/api/decide` calls running at once; one more is answered 503.
const MAX_DECIDE_CALLS: usize = 32;
/// `/api/decide` calls of one tenant running at once (one more is answered 429), so that no
/// tenant holds every slot.
const MAX_TENANT_DECIDE_CALLS: usize = 8;
/// Longest a `/api/decide` request waits for its answer. The call's own bounds
/// ([`DECIDE_BOUNDS`]) end it within this time: 3 attempts of at most 60 s, two pauses of at most
/// 5 s plus jitter.
const DECIDE_DEADLINE: Duration = Duration::from_secs(200);
/// The caller-set timing and retry fields of `/api/decide`, each with the server's maximum. A
/// field that is absent or larger gets the maximum, so every call ends within [`DECIDE_DEADLINE`].
const DECIDE_BOUNDS: &[(&str, f64)] = &[
    ("timeout", 60.0),
    ("retry_attempts", 2.0),
    ("connect_timeout", 10.0),
    ("headers_timeout", 60.0),
    ("idle_timeout", 60.0),
    ("retry_backoff_base", 1.0),
    ("retry_backoff_max", 5.0),
];
/// Body limit of `POST /api/sessions/{id}/prompt`, the same as on ish-core's session server, so
/// that a prompt with an image part fits on both. Every other route has the server-wide limit.
const PROMPT_BODY_BYTES: usize = 8 * 1024 * 1024;
/// OTLP ingest requests per tenant per minute (system administrators are not limited).
const OTLP_RATE_LIMIT: usize = 600;
/// Spans in one ingest request; a request with more is refused (413) before anything is stored.
const MAX_INGEST_SPANS: usize = 2_000;
/// Spans of one trace; a further span is rejected.
const MAX_TRACE_SPANS: usize = 5_000;
/// Latest span time taken, in seconds since 1970 (the queries hold stored times to it too).
const MAX_SPAN_SECONDS: f64 = 1e12;
/// Most tokens of one kind a span counts; a larger number is stored as this one. The queries
/// that add counts up hold every stored value to it too, so no sum overflows.
const MAX_SPAN_TOKENS: u64 = 1_000_000_000;
/// Depth of a span below its trace's root (the root is 1). A deeper span is rejected at ingest,
/// and a trace's tree is cut there when it is read. A level of the tree is two levels of JSON, so
/// an answer stays under the hundred or so levels that common JSON parsers accept.
const MAX_SPAN_DEPTH: usize = 48;
/// Bytes of a span's input and of its output; the rest is cut.
const MAX_SPAN_TEXT_BYTES: usize = 32 * 1024;
/// Bytes of a span's attributes as stored; larger attributes are left out and marked.
const MAX_SPAN_ATTRIBUTES_BYTES: usize = 16 * 1024;
/// Bytes of a trace id, a span id and a parent id; a span with a longer one is rejected.
const MAX_SPAN_ID_BYTES: usize = 128;
/// Bytes of a span's name, of its resource's agent name and of a score's name; the rest is cut.
const MAX_SPAN_NAME_BYTES: usize = 256;
/// Score attributes read from one span, and scores of one trace; further ones are left out.
const MAX_SPAN_SCORES: usize = 16;
const MAX_TRACE_SCORES: usize = 1_000;
/// Longest a connection may take nothing of a reply that waits to be written; it is then closed.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest one ingest request may hold the database's write transaction; a request that needs
/// longer is rolled back and answered 503.
const INGEST_BUDGET: Duration = Duration::from_secs(1);
/// The steps (bytes searched and secrets found) masking one ingest request may take: a request past them is
/// refused as one past its time is. The places it keeps are bounded with them.
const INGEST_MASK_STEPS: usize = 1 << 24;
/// Ingest requests being stored or waiting to be: of every tenant (503 beyond) and of one tenant
/// (429 beyond).
const MAX_INGEST_REQUESTS: usize = 4;
const MAX_TENANT_INGEST_REQUESTS: usize = 2;
/// Characters of a trace's prompt and of its output preview in a list of traces (the trace's own
/// route carries the prompt whole).
const TRACE_LIST_PROMPT_CHARS: usize = 1_000;
const TRACE_PREVIEW_CHARS: usize = 500;
/// Bytes of span inputs, outputs and attributes in one `GET /api/traces/{id}` answer; the spans
/// that do not fit are left out and the answer says so.
const MAX_TRACE_READ_BYTES: usize = 8 * 1024 * 1024;
/// Agent names in one list of traces.
const MAX_LISTED_AGENTS: usize = 500;
/// How far below the workspace, and in how many folders, `SKILL.md` files are looked for when the
/// server starts.
const MAX_SKILL_DEPTH: usize = 32;
const MAX_SKILL_FOLDERS: usize = 20_000;
/// Rows one list of the run log (workflow steps and claims, checkpoints, side effects,
/// evaluations, approvals) answers with: the newest.
const MAX_LISTED_ROWS: usize = 500;
/// The scores of a trace, newest first: at most 1,000 in one answer.
const TRACE_SCORES_SQL: &str = "SELECT score_id,name,value,comment,created_at,value_json,source FROM studio_scores WHERE trace_id=?1 ORDER BY created_at DESC LIMIT 1000";

/// A row of [`TRACE_SCORES_SQL`] as the routes list it.
fn trace_score(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let legacy = row.get::<_, Option<f64>>(2)?.map(|value| json!(value));
    let value = row
        .get::<_, Option<String>>(5)?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .or(legacy);
    Ok(json!({
        "score_id": row.get::<_, String>(0)?,
        "name": row.get::<_, String>(1)?,
        "value": value,
        "comment": row.get::<_, Option<String>>(3)?,
        "created_at": row.get::<_, f64>(4)?,
        "source": row.get::<_, Option<String>>(6)?
    }))
}
/// Longest the queries of one audit or trace read may run for a key that is not the system
/// administrator's (their cost depends on what the key's tenant stored); then 503.
const READ_DEADLINE: Duration = Duration::from_secs(5);
/// Audit and trace reads of one tenant's keys running or waiting at once (one more is answered
/// 429), and of all tenants' keys (503): half of the read threads stay with the other routes.
const MAX_TENANT_READS: usize = 2;
const MAX_LIMITED_READS: usize = DB_READ_THREADS / 2;
/// Bytes of the `provider` and of the `model` of a `/api/decide` request.
const MAX_MODEL_NAME_BYTES: usize = 256;
/// Bytes of one audit entry's details; larger details are replaced by a note of their size.
const MAX_AUDIT_DETAILS_BYTES: usize = 8 * 1024;
/// `GET /api/audit` requests a minute for one tenant's keys (the system administrator's are not
/// counted).
const AUDIT_READ_RATE_LIMIT: usize = 30;
/// Trace reads (`GET /api/traces...`) a minute for one tenant's keys.
const TRACE_READ_RATE_LIMIT: usize = 120;
/// `POST /api/policy/test-mask` requests a minute for one tenant's keys.
const MASK_TEST_RATE_LIMIT: usize = 120;
/// Longest provider error text a `/api/decide` reply repeats.
const MAX_REFLECTED_ERROR_CHARS: usize = 512;

#[derive(Clone, Debug)]
struct ServerLimits {
    max_connections: usize,
    max_refusals: usize,
    head_timeout: Duration,
    body_timeout: Duration,
    decide_deadline: Duration,
    max_decide_calls: usize,
    otlp_rate_limit: usize,
    audit_read_rate_limit: usize,
    trace_read_rate_limit: usize,
    mask_test_rate_limit: usize,
    ingest_budget: Duration,
    ingest_mask_budget: Duration,
    ingest_mask_steps: usize,
    write_timeout: Duration,
    max_tenant_decide_calls: usize,
    read_deadline: Duration,
    max_trace_read_bytes: usize,
    max_skill_depth: usize,
    max_skill_folders: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            max_refusals: MAX_REFUSALS,
            head_timeout: HEAD_TIMEOUT,
            body_timeout: BODY_TIMEOUT,
            decide_deadline: DECIDE_DEADLINE,
            max_decide_calls: MAX_DECIDE_CALLS,
            otlp_rate_limit: OTLP_RATE_LIMIT,
            audit_read_rate_limit: AUDIT_READ_RATE_LIMIT,
            trace_read_rate_limit: TRACE_READ_RATE_LIMIT,
            mask_test_rate_limit: MASK_TEST_RATE_LIMIT,
            ingest_budget: INGEST_BUDGET,
            ingest_mask_budget: INGEST_BUDGET,
            ingest_mask_steps: INGEST_MASK_STEPS,
            write_timeout: WRITE_TIMEOUT,
            max_tenant_decide_calls: MAX_TENANT_DECIDE_CALLS,
            read_deadline: READ_DEADLINE,
            max_trace_read_bytes: MAX_TRACE_READ_BYTES,
            max_skill_depth: MAX_SKILL_DEPTH,
            max_skill_folders: MAX_SKILL_FOLDERS,
        }
    }
}

/// File name of the session store, next to the control-plane database.
pub const SESSION_STORE_FILE: &str = "sessions.db";

/// Default per-tenant request limit per minute when rate limiting is on.
pub const DEFAULT_RATE_LIMIT: usize = 10_000;
/// Default `/api/decisions` request limit per tenant per minute.
pub const DEFAULT_DECISIONS_RATE_LIMIT: usize = 60;
/// Default request body limit of the control plane API, in bytes (1 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;

/// Control-plane settings a caller passes in. Every field left unset falls back to its
/// documented environment variable, read once by [`ControlPlaneSettings::resolve`]:
///
/// | field | environment fallback | default |
/// |---|---|---|
/// | `cors_origin` | `ISH_CORS_ORIGIN` | none (no CORS header) |
/// | `rate_limit_enabled` | `ISH_ENABLE_RATE_LIMIT` (`1` or `true`) | off |
/// | `default_rate_limit` | `ISH_DEFAULT_RATE_LIMIT` | [`DEFAULT_RATE_LIMIT`] |
/// | `decisions_rate_limit` | `ISH_DECISIONS_RATE_LIMIT` | [`DEFAULT_DECISIONS_RATE_LIMIT`] |
/// | `blob_dir` | `ISH_BLOB_DIR` | none |
/// | `provider_api_keys[provider]` | `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY` then `GOOGLE_API_KEY`, `TYPESAFE_API_KEY` then `JEV_API_KEY` | none |
///
/// Four operator policies are read from the environment only (see [`ResolvedSettings`]):
/// `ISH_ALLOW_STDIO_MCP`, `ISH_ALLOW_PRIVATE_MCP_URLS`, `ISH_ALLOW_UNCONFINED`, `ISH_ALLOW_SESSION_DELETE` and
/// `ISH_ALLOWED_BASE_URLS`. So are the
/// limits on sessions: `ISH_MAX_SESSIONS` and `ISH_SESSION_IDLE_SECONDS`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlPlaneSettings {
    pub cors_origin: Option<String>,
    pub rate_limit_enabled: Option<bool>,
    pub default_rate_limit: Option<usize>,
    pub decisions_rate_limit: Option<usize>,
    pub blob_dir: Option<PathBuf>,
    /// Server-side provider keys by provider (`openai`, `anthropic`, `gemini`, `typesafe`).
    pub provider_api_keys: HashMap<String, String>,
    /// Request body limit in bytes; None: [`DEFAULT_MAX_BODY_BYTES`].
    pub max_body_bytes: Option<usize>,
}

/// [`ControlPlaneSettings`] with the environment fallbacks and defaults applied.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedSettings {
    pub cors_origin: Option<String>,
    pub rate_limit_enabled: bool,
    pub default_rate_limit: usize,
    pub decisions_rate_limit: usize,
    pub blob_dir: Option<PathBuf>,
    /// Keys by canonical provider name.
    pub provider_api_keys: HashMap<String, String>,
    /// Request body limit in bytes.
    pub max_body_bytes: usize,
    /// Whether a session request (`POST /api/sessions`, `POST /api/sessions/{id}/load`) may name
    /// MCP servers with the `stdio` transport, which run a command on this host, and may change
    /// which folders are trusted (`PUT /api/sessions/{id}/trust`), whose settings can do the same.
    /// `ISH_ALLOW_STDIO_MCP` (`1` or `true`); off by default.
    pub allow_stdio_mcp: bool,
    /// Whether a session's MCP server over HTTP may be at a non-public address (loopback,
    /// private, link-local, ...). `ISH_ALLOW_PRIVATE_MCP_URLS` (`1` or `true`); off by default,
    /// so the server connects only to public addresses, as the webhook sender does.
    pub allow_private_mcp_urls: bool,
    /// Whether a session request may turn the sandbox off or let a command run outside it.
    /// `ISH_ALLOW_UNCONFINED` (`1` or `true`); off by default.
    pub allow_unconfined: bool,
    /// Whether a session request may delete a stored session (`DELETE
    /// /api/sessions/{id}?stored=true`). `ISH_ALLOW_SESSION_DELETE` (`1` or `true`); off by
    /// default.
    pub allow_session_delete: bool,
    /// The model endpoints a request may name as `base_url` while it uses a server-side provider
    /// key. `ISH_ALLOWED_BASE_URLS`, comma-separated; empty by default, so a request that uses a
    /// server-side key keeps the provider's own endpoint.
    pub allowed_base_urls: Vec<String>,
    /// Sessions that may be live at once; one more is answered 503. `ISH_MAX_SESSIONS` (a number
    /// above 0); [`ish_engine::http_api::DEFAULT_MAX_SESSIONS`] by default.
    pub max_sessions: usize,
    /// Seconds a session may stay idle (no turn, no event stream, no request) before the server
    /// closes it; it stays stored and can be loaded again. `ISH_SESSION_IDLE_SECONDS`, 0 for
    /// never; [`ish_engine::http_api::DEFAULT_IDLE_TIMEOUT`] by default.
    pub session_idle_seconds: u64,
}

impl ResolvedSettings {
    /// What the server lets its session clients do: its own limits, stated here and nowhere else.
    /// `stdio` MCP servers and working directories are the session factory's policy (`admit`);
    /// HTTP MCP servers at non-public addresses follow `ISH_ALLOW_PRIVATE_MCP_URLS`, in the
    /// session API, which connects only to addresses it has checked.
    pub fn session_limits(&self) -> ish_engine::http_api::ClientLimits {
        ish_engine::http_api::ClientLimits {
            max_sessions: self.max_sessions,
            idle_timeout: (self.session_idle_seconds > 0)
                .then(|| Duration::from_secs(self.session_idle_seconds)),
            allow_stdio_mcp_servers: true,
            allow_private_mcp_servers: self.allow_private_mcp_urls,
            allow_cwd: true,
            allow_trust: self.allow_stdio_mcp,
            allow_unconfined: self.allow_unconfined,
            allow_session_delete: self.allow_session_delete,
        }
    }
}

/// The canonical provider of a provider name, or None for one with no server-side key.
pub fn canonical_provider(provider: &str) -> &'static str {
    match provider {
        "anthropic" | "claude" => "anthropic",
        "gemini" | "google" => "gemini",
        "jev" | "typesafe" => "typesafe",
        _ => "openai",
    }
}

impl ControlPlaneSettings {
    /// Apply the environment fallbacks (read once, here) and the defaults.
    pub fn resolve(self) -> ResolvedSettings {
        self.resolve_with(|name| std::env::var(name).ok())
    }

    /// [`ControlPlaneSettings::resolve`] with `env` as the environment.
    pub fn resolve_with(self, env: impl Fn(&str) -> Option<String>) -> ResolvedSettings {
        let text = |name: &str| env(name).filter(|value| !value.trim().is_empty());
        let limit = |name: &str| {
            text(name)
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|value| *value > 0)
        };
        let mut provider_api_keys = HashMap::new();
        for (provider, names) in [
            ("openai", &["OPENAI_API_KEY"][..]),
            ("anthropic", &["ANTHROPIC_API_KEY"][..]),
            ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"][..]),
            ("typesafe", &["TYPESAFE_API_KEY", "JEV_API_KEY"][..]),
        ] {
            if let Some(key) = names.iter().find_map(|name| text(name)) {
                provider_api_keys.insert(provider.to_string(), key);
            }
        }
        for (provider, key) in self.provider_api_keys {
            if !key.trim().is_empty() {
                provider_api_keys.insert(canonical_provider(&provider).to_string(), key);
            }
        }
        ResolvedSettings {
            cors_origin: self
                .cors_origin
                .filter(|value| !value.trim().is_empty())
                .or_else(|| text("ISH_CORS_ORIGIN"))
                .map(|value| value.trim().to_string()),
            rate_limit_enabled: self.rate_limit_enabled.unwrap_or_else(|| {
                text("ISH_ENABLE_RATE_LIMIT")
                    .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            }),
            default_rate_limit: self
                .default_rate_limit
                .filter(|value| *value > 0)
                .or_else(|| limit("ISH_DEFAULT_RATE_LIMIT"))
                .unwrap_or(DEFAULT_RATE_LIMIT),
            decisions_rate_limit: self
                .decisions_rate_limit
                .filter(|value| *value > 0)
                .or_else(|| limit("ISH_DECISIONS_RATE_LIMIT"))
                .unwrap_or(DEFAULT_DECISIONS_RATE_LIMIT),
            blob_dir: self.blob_dir.or_else(|| {
                env("ISH_BLOB_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            }),
            provider_api_keys,
            max_body_bytes: self.max_body_bytes.unwrap_or(DEFAULT_MAX_BODY_BYTES),
            allow_stdio_mcp: text("ISH_ALLOW_STDIO_MCP").is_some_and(|value| {
                value.trim() == "1" || value.trim().eq_ignore_ascii_case("true")
            }),
            allow_private_mcp_urls: text("ISH_ALLOW_PRIVATE_MCP_URLS").is_some_and(|value| {
                value.trim() == "1" || value.trim().eq_ignore_ascii_case("true")
            }),
            allow_unconfined: text("ISH_ALLOW_UNCONFINED").is_some_and(|value| {
                value.trim() == "1" || value.trim().eq_ignore_ascii_case("true")
            }),
            allow_session_delete: text("ISH_ALLOW_SESSION_DELETE").is_some_and(|value| {
                value.trim() == "1" || value.trim().eq_ignore_ascii_case("true")
            }),
            allowed_base_urls: text("ISH_ALLOWED_BASE_URLS")
                .map(|value| {
                    value
                        .split(',')
                        .map(normalize_base_url)
                        .filter(|url| !url.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            max_sessions: limit("ISH_MAX_SESSIONS")
                .unwrap_or(ish_engine::http_api::DEFAULT_MAX_SESSIONS),
            session_idle_seconds: text("ISH_SESSION_IDLE_SECONDS")
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(ish_engine::http_api::DEFAULT_IDLE_TIMEOUT.as_secs()),
        }
    }
}

/// Why [`ResolvedSettings::model_key`] gives a request no key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRefusal {
    /// The request has no key of its own and the caller may not use the server's.
    ServerKeyNotAllowed,
    /// The server's key would go to a `base_url` the operator did not allow (the message).
    BaseUrl(String),
}

impl KeyRefusal {
    pub const SERVER_KEY_NOT_ALLOWED: &'static str =
        "A system administrator credential is required to use the server-configured provider key";

    /// The HTTP status and message of the refusal.
    pub fn status_and_message(&self) -> (StatusCode, String) {
        match self {
            Self::ServerKeyNotAllowed => (
                StatusCode::FORBIDDEN,
                Self::SERVER_KEY_NOT_ALLOWED.to_string(),
            ),
            Self::BaseUrl(message) => (StatusCode::BAD_REQUEST, message.clone()),
        }
    }
}

/// A model endpoint as the allow-list compares it: trimmed, without trailing slashes.
fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

impl ResolvedSettings {
    /// The server-side key of `provider` (any alias), if one is configured.
    pub fn provider_api_key(&self, provider: &str) -> Option<String> {
        self.provider_api_keys
            .get(canonical_provider(provider))
            .cloned()
    }

    /// The provider key for a model built from a request's fields. Every route that builds one
    /// (`/api/chat`, `/api/decide` and the session API's turns) takes its key here:
    ///
    /// * a blank `api_key` is absent;
    /// * the request's own key is used as given, with the request's `base_url`;
    /// * otherwise the key is the server's: the configured one, or (`Ok(None)`, the model layer
    ///   then reads the provider's environment variable) the server's environment. Only a caller
    ///   that `may_use_server_key` gets it, and only for the provider's own endpoint or a
    ///   `base_url` on the operator's allow-list (a blank `base_url` is absent too).
    pub fn model_key(
        &self,
        provider: &str,
        request_key: Option<&str>,
        base_url: Option<&str>,
        may_use_server_key: bool,
    ) -> Result<Option<String>, KeyRefusal> {
        if let Some(own) = request_key.filter(|key| !key.trim().is_empty()) {
            return Ok(Some(own.to_string()));
        }
        if !may_use_server_key {
            return Err(KeyRefusal::ServerKeyNotAllowed);
        }
        if let Some(url) = base_url.filter(|url| !url.trim().is_empty()) {
            self.check_base_url(url).map_err(KeyRefusal::BaseUrl)?;
        }
        Ok(self.provider_api_key(provider))
    }

    /// Check a request's `base_url` that would be sent a server-side provider key: it must be on
    /// the operator's allow-list (`ISH_ALLOWED_BASE_URLS`).
    pub(crate) fn check_base_url(&self, base_url: &str) -> Result<(), String> {
        let wanted = normalize_base_url(base_url);
        if self.allowed_base_urls.contains(&wanted) {
            return Ok(());
        }
        Err(format!(
            "base_url '{base_url}' is not an allowed model endpoint of this server: a request that \
             uses the server's provider key keeps the provider's own endpoint unless the operator \
             lists the URL in ISH_ALLOWED_BASE_URLS (leave base_url unset)"
        ))
    }
}

pub(crate) struct WorkspaceTool {
    pub(crate) name: &'static str,
    pub(crate) sandbox: ish_caps::os_sandbox::LocalSandbox,
    /// Every folder a session works in lies in it.
    pub(crate) workspace: PathBuf,
}

#[async_trait::async_trait]
impl ish_engine::ToolBackend for WorkspaceTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        match self.name {
            "read_file" => "Read a workspace file by relative path",
            "list_dir" => "List entries in a workspace directory",
            "grep" => "Search workspace text files for a literal query",
            _ => "Workspace read tool",
        }
    }
    fn schema_json(&self) -> Option<Value> {
        Some(match self.name {
            "read_file" => {
                json!({"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}},"required":["path"]})
            }
            "list_dir" => json!({"type":"object","properties":{"path":{"type":"string"}}}),
            _ => {
                json!({"type":"object","properties":{"query":{"type":"string"},"path":{"type":"string"},"case_sensitive":{"type":"boolean"}},"required":["query"]})
            }
        })
    }
    async fn call(&self, args: Value) -> Result<String, String> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let mut reach = ish_caps::session_reach::current();
        reach
            .folders
            .retain(|folder| sessions::in_workspace(&self.workspace, folder));
        let (sandbox, path) = reach.sandbox_of(&self.sandbox, path)?;
        let path = path.as_str();
        match self.name {
            "read_file" => sandbox.read_file(
                path,
                args.get("offset").and_then(Value::as_u64).unwrap_or(1) as usize,
                args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize,
            ),
            "list_dir" => sandbox.ls(path),
            _ => sandbox.grep(
                args.get("query").and_then(Value::as_str).unwrap_or(""),
                path,
                args.get("case_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        }
    }
}

fn empty_body() -> http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible> {
    use http_body_util::BodyExt;
    http_body_util::Empty::<hyper::body::Bytes>::new().boxed()
}

fn full_body<T: Into<hyper::body::Bytes>>(
    chunk: T,
) -> http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible> {
    use http_body_util::BodyExt;
    http_body_util::Full::new(chunk.into()).boxed()
}

fn json_response(
    status: StatusCode,
    data: Value,
) -> Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>> {
    let body = ish_data_plane::http_wire::format_json_response_body(&data)
        .unwrap_or_default()
        .into_bytes();
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header(
            "access-control-allow-methods",
            "GET, POST, OPTIONS, PUT, PATCH, DELETE",
        )
        .header(
            "access-control-allow-headers",
            "Content-Type, Authorization, X-Ish-Tenant, X-Ish-Key, Last-Event-ID",
        )
        .body(full_body(body))
        .unwrap()
}

fn text_response(
    status: StatusCode,
    content_type: &str,
    text: String,
) -> Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>> {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(full_body(text))
        .unwrap()
}

fn ui_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

async fn ui_response(
    root: &Path,
    request_path: &str,
) -> Option<Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>>> {
    // Plain file calls, not `tokio::fs`: the UI's few small files must load even when the
    // runtime's blocking pool is full.
    let root = std::fs::canonicalize(root).ok()?;
    let decoded_path = decode_path_segment(request_path);
    let relative = decoded_path.trim_start_matches('/');
    if relative
        .split('/')
        .any(|part| part == ".." || part.contains('\\'))
    {
        return None;
    }
    let mut candidate = root.join(if relative.is_empty() {
        "index.html"
    } else {
        relative
    });
    if let Ok(canonical) = std::fs::canonicalize(&candidate) {
        if !canonical.starts_with(&root) || !canonical.is_file() {
            return None;
        }
        candidate = canonical;
    } else if !relative.is_empty() && !Path::new(relative).extension().is_some() {
        candidate = root.join("index.html");
    } else {
        return None;
    }
    if !candidate.starts_with(&root) {
        return None;
    }
    let bytes = std::fs::read(&candidate).ok()?;
    let content_type = ui_content_type(&candidate);
    Some(
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", content_type)
            .body(full_body(bytes))
            .unwrap(),
    )
}

fn headless_status_response(
    accepts_json: bool,
) -> Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>> {
    if accepts_json {
        json_response(
            StatusCode::OK,
            json!({"service":"ish-server","status":"ok","ui":"not_configured"}),
        )
    } else {
        text_response(StatusCode::OK, "text/html; charset=utf-8", "<!doctype html><html><head><title>ish-server</title></head><body><main><h1>ish-server</h1><p>Control Plane API is running. Configure <code>ISH_STUDIO_UI_DIR</code> to serve the Studio web application.</p><a href=\"/api/status\">API status</a></main></body></html>".into())
    }
}

fn decode_query_component(value: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let source = value.as_bytes();
    let mut decoded = Vec::with_capacity(source.len());
    let mut index = 0;
    while index < source.len() {
        match source[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < source.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(source[index + 1]), hex_value(source[index + 2]))
                {
                    decoded.push((high << 4) | low);
                    index += 3;
                } else {
                    decoded.push(source[index]);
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

/// Percent-decode one URL path segment. Unlike form/query decoding, `+` is
/// preserved as a literal plus sign.
fn decode_path_segment(value: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let source = value.as_bytes();
    let mut decoded = Vec::with_capacity(source.len());
    let mut index = 0;
    while index < source.len() {
        if source[index] == b'%' && index + 2 < source.len() {
            if let (Some(high), Some(low)) =
                (hex_value(source[index + 1]), hex_value(source[index + 2]))
            {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        decoded.push(source[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn decoded_path_segment(path: &str, prefix: &str, suffix: &str) -> String {
    decode_path_segment(
        path.strip_prefix(prefix)
            .and_then(|tail| tail.strip_suffix(suffix))
            .unwrap_or("")
            .trim_end_matches('/'),
    )
}

fn apply_configured_cors(
    response: &mut Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>>,
    origin: Option<&hyper::header::HeaderValue>,
    configured: Option<&str>,
) {
    let Some(configured) = configured else {
        return;
    };
    if origin.and_then(|value| value.to_str().ok()) == Some(configured.trim()) {
        let headers = response.headers_mut();
        headers.insert(
            hyper::header::ACCESS_CONTROL_ALLOW_ORIGIN,
            hyper::header::HeaderValue::from_str(configured.trim()).unwrap(),
        );
        headers.insert(
            hyper::header::VARY,
            hyper::header::HeaderValue::from_static("Origin"),
        );
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (decode_query_component(key), decode_query_component(value))
        })
        .collect()
}

/// The spans of a trace as a tree: each root (a span without a parent) with its `children`, to
/// at most [`MAX_SPAN_DEPTH`] levels. A span at the last level that has children carries
/// `children_truncated`. Built without recursion and in time linear in the number of spans, so
/// neither a deep nor a wide trace costs more than its size. A span whose parent is not among
/// `spans` is not in the tree.
fn span_tree(spans: &[Value]) -> Vec<Value> {
    fn id(span: &Value) -> Option<&str> {
        span.get("span_id").and_then(Value::as_str)
    }
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        match span.get("parent_id").and_then(Value::as_str) {
            Some(parent) => children.entry(parent).or_default().push(index),
            None => roots.push(index),
        }
    }
    // Every span within the depth, parents before children.
    let mut order: Vec<(usize, usize)> = roots.iter().map(|root| (*root, 1)).collect();
    let mut next = 0;
    while let Some((index, depth)) = order.get(next).copied() {
        next += 1;
        if depth == MAX_SPAN_DEPTH {
            continue;
        }
        if let Some(below) = id(&spans[index]).and_then(|id| children.get(id)) {
            order.extend(below.iter().map(|child| (*child, depth + 1)));
        }
    }
    // Children are finished before their parents, which then take them.
    let mut nodes: Vec<Option<Value>> = vec![None; spans.len()];
    for (index, depth) in order.into_iter().rev() {
        let below = id(&spans[index])
            .and_then(|id| children.get(id))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut node = spans[index].clone();
        if depth == MAX_SPAN_DEPTH {
            node["children"] = json!([]);
            if !below.is_empty() {
                node["children_truncated"] = json!(true);
            }
        } else {
            let taken: Vec<Value> = below
                .iter()
                .filter_map(|child| nodes[*child].take())
                .collect();
            node["children"] = Value::Array(taken);
        }
        nodes[index] = Some(node);
    }
    roots
        .into_iter()
        .filter_map(|root| nodes[root].take())
        .collect()
}

/// The filter of a list of traces (parameters 1 to 8: search text, agent, status, start after,
/// start before, least duration, least tokens, tenant). A query for one tenant names the tenant
/// outright and looks for the search text in each of its traces' spans, so it is answered from
/// that tenant's traces (`idx_traces_tenant`, `idx_spans_trace_id`) and reads no other's.
fn trace_list_filter(one_tenant: bool) -> String {
    let scope_sql = if one_tenant {
        "tenant=?8"
    } else {
        "?8 IS NULL"
    };
    let trace_tokens_sql = "COALESCE(tokens, json_extract(CASE WHEN json_valid(output_json) THEN output_json END,'$.usage.total_tokens'), json_extract(CASE WHEN json_valid(output_json) THEN output_json END,'$.total_tokens'), 0)";
    format!(
        "(?1='' OR trace_id LIKE '%'||?1||'%' OR COALESCE(agent_name,'') LIKE '%'||?1||'%' OR COALESCE(input_prompt,'') LIKE '%'||?1||'%' OR EXISTS (SELECT 1 FROM spans s WHERE s.trace_id=traces.trace_id AND (COALESCE(s.input,'') LIKE '%'||?1||'%' OR COALESCE(s.output,'') LIKE '%'||?1||'%'))) AND (?2='' OR agent_name=?2) AND (?3='' OR lower(status)=lower(?3)) AND (?4 IS NULL OR start_time>=?4) AND (?5 IS NULL OR start_time<=?5) AND (COALESCE(end_time-start_time,0)*1000)>=?6 AND COALESCE((SELECT SUM(MIN(MAX(CAST({trace_tokens_sql} AS INTEGER),0),1000000000)) FROM spans s WHERE s.trace_id=traces.trace_id),0)>=?7 AND {scope_sql}"
    )
}

thread_local! {
    /// On a database thread: when the queries of the job it is running must have ended (None:
    /// no limit), and whether one of them was ended for it.
    static READ_UNTIL: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static READ_ENDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `work` on this database thread with every query it makes ended once `limit` has passed
/// (None: no limit). When a query was ended, the answer is 503 whatever `work` made of the error.
fn with_read_deadline(limit: Option<Duration>, work: impl FnOnce() -> ApiResponse) -> ApiResponse {
    READ_UNTIL.set(limit.map(|limit| Instant::now() + limit));
    READ_ENDED.set(false);
    let response = work();
    READ_UNTIL.set(None);
    if READ_ENDED.replace(false) {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "The query took too long; narrow it or retry later"}),
        );
    }
    response
}

/// What the span `s` cost, in USD: its own column, or else what its output says. Every query
/// that adds up costs reads it so.
macro_rules! span_cost {
    () => {
        "MIN(MAX(CAST(COALESCE(s.cost_usd,json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.cost_usd'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.estimated_cost_usd'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.estimated_cost_usd'),0) AS REAL),0),1e15)"
    };
}

fn otlp_attribute(attributes: &Value, key: &str) -> Option<Value> {
    let item = attributes
        .as_array()?
        .iter()
        .find(|entry| entry.get("key").and_then(Value::as_str) == Some(key))?;
    let value = item.get("value")?;
    ["stringValue", "intValue", "doubleValue", "boolValue"]
        .iter()
        .find_map(|field| value.get(*field).cloned())
}

/// The control-state database file of the `--db` value `database`: a path, or a SQLite `file:` URI read as
/// SQLite reads it (`ish_storage::private_fs::database_file`); a relative file is in `workspace`. An
/// in-memory store is refused: the control plane keeps its state in a file.
pub fn control_plane_database_file(database: &Path, workspace: &Path) -> Result<PathBuf, String> {
    let file = ish_storage::private_fs::database_file(database)
        .map_err(|error| format!("invalid database path '{}': {error}", database.display()))?
        .ok_or_else(|| {
            format!(
                "the control plane keeps its state in a database file; '{}' is an in-memory store",
                database.display()
            )
        })?;
    Ok(if file.is_absolute() {
        file
    } else {
        workspace.join(file)
    })
}

fn get_db_conn(state: &AppState) -> Option<Connection> {
    ish_storage::private_fs::create_database_parent(&state.db_path).ok()?;
    ish_storage::private_fs::prepare_private_database(&state.db_path).ok()?;
    let mut conn = Connection::open(&state.db_path).ok()?;
    // The wait of the trace and session log, which writes this database at the same time.
    conn.busy_timeout(Duration::from_millis(
        ish_storage::wal::DEFAULT_WAL_SQLITE_BUSY_TIMEOUT_MS,
    ))
    .ok()?;
    if let Some(until) = READ_UNTIL.get() {
        // The job this thread runs has a deadline ([`with_read_deadline`]): SQLite asks every
        // hundred steps of a query whether to give it up.
        conn.progress_handler(
            100,
            Some(move || {
                let over = Instant::now() >= until;
                if over {
                    READ_ENDED.set(true);
                }
                over
            }),
        )
        .ok()?;
    }
    Some(conn)
}

/// Keep the database in write-ahead-log mode, where a read, however long, does not stop a
/// write from committing. The mode is stored in the database file. A file system that cannot
/// provide it (some network ones) leaves the old mode: the server still starts, and says so.
fn use_write_ahead_log(conn: &Connection) -> Option<Warning> {
    let mode =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0));
    let on = matches!(&mode, Ok(mode) if mode.eq_ignore_ascii_case("wal"));
    (!on).then(|| {
        Warning::new(
            "database_not_wal",
            format!(
                "the control database is not in write-ahead-log mode ({mode:?}): a long read can \
                 make writes fail"
            ),
        )
    })
}

/// Create the server's tables, or bring those of an earlier release up to date: once, when the
/// server starts. The first statement that fails ends it, with its error.
fn init_sqlite_audit_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS audit_merkle_chain (
            sequence INTEGER PRIMARY KEY,
            timestamp REAL NOT NULL,
            event_type TEXT NOT NULL,
            prev_hash TEXT NOT NULL,
            entry_hash TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            hash_version INTEGER NOT NULL DEFAULT 1
        )",
        [],
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS issued_api_keys (key_hash TEXT PRIMARY KEY, tenant TEXT NOT NULL, role TEXT NOT NULL, name TEXT NOT NULL, created_at REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS studio_blackboard (key TEXT PRIMARY KEY, author TEXT NOT NULL, preview TEXT NOT NULL, revision INTEGER NOT NULL, timestamp REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS studio_skills (id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL, description TEXT NOT NULL, prompt TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS traces (trace_id TEXT PRIMARY KEY, agent_name TEXT, input_prompt TEXT, start_time REAL, end_time REAL, status TEXT);
         CREATE TABLE IF NOT EXISTS spans (span_id TEXT PRIMARY KEY, trace_id TEXT, parent_id TEXT, name TEXT, entity_type TEXT, input TEXT, output TEXT, output_json TEXT, duration_ms REAL, tokens INTEGER);
         CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id);
         CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);",
    )?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS studio_scores (score_id TEXT PRIMARY KEY, trace_id TEXT NOT NULL, name TEXT NOT NULL, value REAL, comment TEXT, created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_scores_trace_id ON studio_scores(trace_id);")?;
    key_spans_by_trace(conn)?;
    add_column(
        conn,
        "audit_merkle_chain",
        "hash_version",
        "INTEGER NOT NULL DEFAULT 1",
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS tenant_quotas (
            tenant TEXT PRIMARY KEY,
            req_per_min INTEGER NOT NULL,
            updated_at REAL NOT NULL
        )",
        [],
    )?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS studio_skill_revisions(revision_id TEXT PRIMARY KEY,skill_id TEXT NOT NULL,name TEXT NOT NULL,version TEXT NOT NULL,description TEXT NOT NULL,prompt TEXT NOT NULL,created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_skill_revisions ON studio_skill_revisions(skill_id,created_at DESC); CREATE TABLE IF NOT EXISTS studio_scores(score_id TEXT PRIMARY KEY,trace_id TEXT NOT NULL,name TEXT NOT NULL,value REAL,value_json TEXT,comment TEXT,created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_scores_trace_id ON studio_scores(trace_id); CREATE TABLE IF NOT EXISTS studio_trace_sessions(trace_id TEXT PRIMARY KEY,session_id TEXT NOT NULL); CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id); CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);")?;
    add_column(conn, "studio_scores", "value_json", "TEXT")?;
    add_column(conn, "studio_scores", "source", "TEXT")?;
    add_column(conn, "spans", "start_time", "REAL")?;
    // The tenant whose key ingested a trace over OTLP (none: the server's own runs).
    add_column(conn, "traces", "tenant", "TEXT")?;
    // A span's cost has its own column, so that a list of traces adds it up without parsing
    // every span's attributes (spans written before 0.2.1 have none and are still parsed).
    add_column(conn, "spans", "cost_usd", "REAL")?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_scores_trace_id ON studio_scores(trace_id);
         CREATE INDEX IF NOT EXISTS idx_traces_tenant ON traces(tenant, start_time DESC);",
    )
}

/// A span id is unique within its trace only, so spans are keyed by both: a `spans` table keyed
/// by the span id alone (that of an earlier release, or one just created) is rebuilt.
fn key_spans_by_trace(conn: &Connection) -> rusqlite::Result<()> {
    let keyed = conn
        .prepare("SELECT 1 FROM pragma_table_info('spans') WHERE name='trace_id' AND pk>0")?
        .exists([])?;
    if keyed {
        return Ok(());
    }
    let columns = conn
        .prepare("SELECT name, type FROM pragma_table_info('spans')")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let names: Vec<_> = columns.iter().map(|(name, _)| quoted(name)).collect();
    let names = names.join(",");
    let defined: Vec<_> = columns
        .iter()
        .map(|(name, kind)| format!("{} {kind}", quoted(name)))
        .collect();
    let defined = defined.join(",");
    // the row ids are kept: they are the order the run log reads spans in
    conn.execute_batch(&format!(
        "CREATE TABLE spans_keyed ({defined}, PRIMARY KEY (trace_id, span_id));
         INSERT INTO spans_keyed (rowid,{names}) SELECT rowid,{names} FROM spans;
         DROP TABLE spans;
         ALTER TABLE spans_keyed RENAME TO spans;
         CREATE INDEX idx_spans_trace_id ON spans(trace_id);"
    ))
}

/// Add `column` to `table` unless it has it.
fn add_column(conn: &Connection, table: &str, column: &str, kind: &str) -> rusqlite::Result<()> {
    let present = conn
        .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name=?2")?
        .exists([table, column])?;
    if !present {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind};"))?;
    }
    Ok(())
}

/// Read what the database keeps of the control plane's state into `state`. A row that cannot be
/// read is an error: the server must not run without a key, a quota or an entry it stored.
fn load_persisted_control_state(state: &AppState) -> rusqlite::Result<Option<Warning>> {
    let Some(conn) = get_db_conn(state) else {
        return Err(rusqlite::Error::InvalidPath(state.db_path.clone()));
    };
    for skill in state.skills.read().values() {
        conn.execute("INSERT OR IGNORE INTO studio_skills (id,name,version,description,prompt) VALUES (?1,?2,?3,?4,?5)", params![skill.id, skill.name, skill.version, skill.description, skill.prompt])?;
    }
    let mut statement =
        conn.prepare("SELECT id,name,version,description,prompt FROM studio_skills")?;
    let skills = statement
        .query_map([], |row| {
            Ok(SkillRegistryEntry {
                id: row.get(0)?,
                name: row.get(1)?,
                version: row.get(2)?,
                description: row.get(3)?,
                prompt: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for skill in skills {
        state.skills.write().insert(skill.id.clone(), skill);
    }
    let mut statement =
        conn.prepare("SELECT key,author,preview,revision,timestamp FROM studio_blackboard")?;
    let entries = statement
        .query_map([], |row| {
            Ok(BlackboardEntry {
                key: row.get(0)?,
                author: row.get(1)?,
                preview: row.get(2)?,
                revision: row.get::<_, i64>(3)?.max(0) as u64,
                timestamp: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for entry in entries {
        state.blackboard.write().insert(entry.key.clone(), entry);
    }
    let mut statement = conn.prepare("SELECT tenant, req_per_min FROM tenant_quotas")?;
    let quotas = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    state.tenant_quotas.write().extend(quotas);
    let mut statement = conn.prepare("SELECT key_hash,tenant,role FROM issued_api_keys")?;
    let issued = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut disabled = 0;
    let mut keys = state.api_keys.write();
    // a key an earlier version issued in the administrator's tenant is not loaded
    for (hash, tenant, role) in issued {
        if tenant == "default" {
            disabled += 1;
        } else {
            keys.insert(hash, (tenant, UserRole::from_str(&role)));
        }
    }
    Ok((disabled > 0).then(|| {
        Warning::new(
            "api_keys_disabled",
            format!(
                "{disabled} API key(s) issued in the tenant 'default' by an earlier version no \
                 longer authenticate; delete them and issue keys for a named tenant"
            ),
        )
    }))
}

/// Register the `SKILL.md` files of the workspace. Links are not followed: what they lead to is
/// not the workspace's, and a warning names each link that would have brought a skill from
/// outside it. A skill that was changed through the server since it was discovered
/// (its version is no longer `workspace`) stays as it is stored.
///
/// The search is breadth first and ends at the limits' depth and number of folders
/// ([`MAX_SKILL_DEPTH`], [`MAX_SKILL_FOLDERS`]); a warning says that it did.
fn discover_workspace_skills(state: &AppState) -> rusqlite::Result<Vec<Warning>> {
    let Some(conn) = get_db_conn(state) else {
        return Err(rusqlite::Error::InvalidPath(state.db_path.clone()));
    };
    let limits = &state.limits;
    let root = ish_data_plane::paths::canonicalize(&state.workspace).ok();
    let mut warnings = Vec::new();
    let mut pending = VecDeque::from([(state.workspace.clone(), 0)]);
    let mut folders = 1;
    let mut cut_short = false;
    while let Some((directory, depth)) = pending.pop_front() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // of the entry itself, not of what a link leads to
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                if let Some(warning) = root.as_deref().and_then(|root| skill_left_out(root, &path))
                {
                    warnings.push(warning);
                }
            } else if kind.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') && name != "target" && name != "node_modules" {
                    if depth < limits.max_skill_depth && folders < limits.max_skill_folders {
                        pending.push_back((path, depth + 1));
                        folders += 1;
                    } else {
                        cut_short = true;
                    }
                }
            } else if kind.is_file() && entry.file_name() == "SKILL.md" {
                let prompt = match workspace_skill_text(&state.workspace, &path) {
                    Ok(Some(prompt)) => prompt,
                    Ok(None) => continue,
                    Err(warning) => {
                        warnings.push(warning);
                        continue;
                    }
                };
                let id = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "workspace-skill".into());
                let mut name = id.clone();
                let mut description = String::from("Discovered from workspace SKILL.md");
                for line in prompt.lines().take(24) {
                    if let Some(value) = line
                        .strip_prefix("name:")
                        .or_else(|| line.strip_prefix("title:"))
                    {
                        name = value.trim().trim_matches(['"', '\'']).to_string();
                    }
                    if let Some(value) = line.strip_prefix("description:") {
                        description = value.trim().trim_matches(['"', '\'']).to_string();
                    }
                }
                let skill = SkillRegistryEntry {
                    id: id.clone(),
                    name,
                    version: "workspace".into(),
                    description,
                    prompt,
                };
                conn.execute("INSERT INTO studio_skills (id,name,version,description,prompt) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET name=?2,version=?3,description=?4,prompt=?5 WHERE studio_skills.version=?3", params![skill.id, skill.name, skill.version, skill.description, skill.prompt])?;
                state.skills.write().insert(id, skill);
            }
        }
    }
    if cut_short {
        warnings.push(Warning::new(
            "skill_discovery_incomplete",
            format!(
                "not every folder of the workspace was searched for SKILL.md files: the search \
                 ends {} folders deep and after {} folders",
                limits.max_skill_depth, limits.max_skill_folders
            ),
        ));
    }
    Ok(warnings)
}

/// The text of the `SKILL.md` at `path`, of a regular file in the workspace that is read without a wait; `None`
/// for one that cannot be read or is not text, and a warning for one that is too large to be a skill.
fn workspace_skill_text(workspace: &Path, path: &Path) -> Result<Option<String>, Warning> {
    use ish_context::skills::MAX_SKILL_MANIFEST_BYTES as MOST;
    let Ok(name) = path.strip_prefix(workspace) else {
        return Ok(None);
    };
    match ish_data_plane::folder_file::read_in(workspace, name, MOST) {
        Ok((bytes, false)) => Ok(String::from_utf8(bytes).ok()),
        Ok((_, true)) => {
            let diagnostic = (
                path.to_string_lossy().into_owned(),
                format!("it is larger than {MOST} bytes"),
            );
            Err(ish_engine::presets::skill_warnings(&[diagnostic]).remove(0))
        }
        Err(_) => Ok(None),
    }
}

/// The warning for the link at `path`, when it leads out of the workspace (`root`, canonical) to a
/// skill: a `SKILL.md`, a skill folder, or a folder of skill folders.
fn skill_left_out(root: &Path, path: &Path) -> Option<Warning> {
    let real = ish_data_plane::paths::canonicalize(path).ok()?;
    if ish_data_plane::paths::strip_canonical_prefix(&real, root).is_some() {
        return None;
    }
    let has_manifest = |folder: &Path| folder.join("SKILL.md").is_file();
    let skill = if real.is_dir() {
        has_manifest(path)
            || std::fs::read_dir(path)
                .is_ok_and(|entries| entries.flatten().any(|entry| has_manifest(&entry.path())))
    } else {
        path.file_name().is_some_and(|name| name == "SKILL.md")
    };
    skill.then(|| {
        let diagnostic = (
            path.to_string_lossy().into_owned(),
            "it is a link that leads out of the workspace".to_string(),
        );
        ish_engine::presets::skill_warnings(&[diagnostic]).remove(0)
    })
}

fn upsert_skill(conn: &Connection, skill: &SkillRegistryEntry) -> rusqlite::Result<usize> {
    conn.execute("INSERT INTO studio_skills (id,name,version,description,prompt) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET name=?2,version=?3,description=?4,prompt=?5", params![skill.id, skill.name, skill.version, skill.description, skill.prompt])
}

/// An audit entry's details as stored and hashed. Details over [`MAX_AUDIT_DETAILS_BYTES`] are
/// not kept: the entry then says whose they were and how large, so no caller sets the size of
/// the chain that every verification reads.
fn audit_details_text(details: &Value) -> String {
    let text = ish_data_plane::canonical_json::to_string(details);
    if text.len() <= MAX_AUDIT_DETAILS_BYTES {
        return text;
    }
    let tenant = details
        .get("tenant")
        .and_then(Value::as_str)
        .filter(|tenant| tenant.len() <= MAX_MODEL_NAME_BYTES);
    ish_data_plane::canonical_json::to_string(
        &json!({"tenant": tenant, "details_truncated": true, "details_bytes": text.len()}),
    )
}

const AUDIT_GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The answer of a route whose [`audited_change`] changed nothing.
fn refused_reply(refused: Refused) -> ApiResponse {
    json_response(
        refused.status(),
        json!({"ok": false, "error": refused.message()}),
    )
}

fn append_persistent_audit_event(state: &AppState, event_type: &str, details: Value) -> bool {
    audited_change(state, event_type, |_| Ok(details)).is_ok()
}

/// Why [`audited_change`] changed nothing.
enum Refused {
    NotFound(&'static str),
    Conflict(&'static str),
    Database,
    Audit,
}

impl Refused {
    fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Database | Self::Audit => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::NotFound(message) | Self::Conflict(message) => message,
            Self::Database => "Database unavailable",
            Self::Audit => "Audit storage unavailable",
        }
    }
}

impl From<rusqlite::Error> for Refused {
    fn from(_: rusqlite::Error) -> Self {
        Self::Database
    }
}

/// Whether the database has `table`: the trace and session log creates its own tables, so a
/// database no run has written has none of them.
fn has_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

/// Make `change` and append its audit entry (`event_type`, with the details `change` returns) in
/// one transaction: neither is kept without the other.
fn audited_change(
    state: &AppState,
    event_type: &str,
    change: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<Value, Refused>,
) -> Result<(), Refused> {
    let Some(mut conn) = get_db_conn(state) else {
        return Err(Refused::Database);
    };
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let details = change(&tx)?;
    // Verify only what was appended since this server's head (by another server on the same
    // database): the whole chain is verified at start and by `GET /api/audit`.
    let mut head = state.audit_head.lock();
    let start = head.clone().unwrap_or((0, AUDIT_GENESIS_HASH.to_string()));
    let Ok((last_seq, last_hash)) = verify_audit_chain_from(&tx, start.0, &start.1) else {
        return Err(Refused::Audit);
    };

    let seq = last_seq + 1;
    let now = chrono::Utc::now().timestamp() as f64;

    let mut hasher = Sha256::new();
    hasher.update(last_hash.as_bytes());
    hasher.update(seq.to_be_bytes());
    hasher.update(event_type.as_bytes());
    hasher.update(now.to_bits().to_be_bytes());
    let details_text = audit_details_text(&details);
    hasher.update(details_text.as_bytes());
    let entry_hash = hex::encode(hasher.finalize());

    let inserted = tx.execute(
        "INSERT INTO audit_merkle_chain (sequence, timestamp, event_type, prev_hash, entry_hash, payload_json, hash_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 2)",
        params![seq, now, event_type, last_hash, entry_hash, details_text],
    );
    if inserted.is_ok() && tx.commit().is_ok() {
        *head = Some((seq, entry_hash));
        return Ok(());
    }
    Err(Refused::Audit)
}

/// The verification of the whole audit chain for `GET /api/audit`, and when it was made (Unix
/// time). It re-hashes every entry, so one runs at a time, on a database read thread: a caller
/// that arrives while one runs waits for it and takes its result. However many callers ask, one
/// thread at most is verifying.
fn audit_chain_check(state: &AppState) -> (Result<(), String>, f64) {
    let ended_before = state.audit_checks.load(Ordering::SeqCst);
    state.audit_check_waiters.fetch_add(1, Ordering::SeqCst);
    let mut last = state.audit_check.lock();
    state.audit_check_waiters.fetch_sub(1, Ordering::SeqCst);
    if state.audit_checks.load(Ordering::SeqCst) != ended_before {
        if let Some((when, result)) = last.as_ref() {
            return (result.clone(), *when);
        }
    }
    // Not under the caller's read deadline: the result is also that of the callers waiting.
    let deadline = READ_UNTIL.replace(None);
    let conn = get_db_conn(state);
    READ_UNTIL.set(deadline);
    let result = match conn {
        Some(conn) => verify_persistent_audit_chain(&conn),
        None => Err("the database is unavailable".to_string()),
    };
    let when = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    *last = Some((when, result.clone()));
    state.audit_checks.fetch_add(1, Ordering::SeqCst);
    (result, when)
}

/// Verify the whole audit chain.
fn verify_persistent_audit_chain(conn: &Connection) -> Result<(), String> {
    verify_audit_chain_from(conn, 0, AUDIT_GENESIS_HASH).map(|_| ())
}

type AuditRow = (u64, f64, String, String, String, String, i64);

const AUDIT_COLUMNS: &str =
    "sequence, timestamp, event_type, prev_hash, entry_hash, payload_json, hash_version";

#[cfg(test)]
thread_local! {
    /// Audit entries this thread has read from the table (a test counts what an append reads).
    static AUDIT_ROWS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn audit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditRow> {
    #[cfg(test)]
    AUDIT_ROWS_READ.with(|count| count.set(count.get() + 1));
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

/// Check that an audit row's `entry_hash` is the hash of its contents.
fn check_audit_row(row: &AuditRow) -> Result<(), String> {
    let (sequence, timestamp, event_type, prev_hash, entry_hash, payload, version) = row;
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(sequence.to_be_bytes());
    hasher.update(event_type.as_bytes());
    match version {
        1 => {}
        2 => hasher.update(timestamp.to_bits().to_be_bytes()),
        _ => {
            return Err(format!(
                "unsupported audit hash version {version} at sequence {sequence}"
            ))
        }
    }
    hasher.update(payload.as_bytes());
    if hex::encode(hasher.finalize()) != *entry_hash {
        return Err(format!("audit entry hash mismatch at sequence {sequence}"));
    }
    Ok(())
}

/// Verify the audit chain from entry `sequence` on: that entry must still have `hash` and match
/// its contents, and every later entry must link to the one before it (0 and the genesis hash:
/// the whole chain). Returns the last entry's sequence and hash.
fn verify_audit_chain_from(
    conn: &Connection,
    sequence: u64,
    hash: &str,
) -> Result<(u64, String), String> {
    if sequence > 0 {
        let head = conn
            .query_row(
                &format!("SELECT {AUDIT_COLUMNS} FROM audit_merkle_chain WHERE sequence = ?1"),
                [sequence],
                audit_row,
            )
            .map_err(|_| format!("audit entry {sequence} is missing"))?;
        if head.4 != hash {
            return Err(format!(
                "audit entry {sequence} changed since it was verified"
            ));
        }
        check_audit_row(&head)?;
    }
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {AUDIT_COLUMNS} FROM audit_merkle_chain WHERE sequence > ?1 ORDER BY sequence ASC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([sequence], audit_row)
        .map_err(|e| e.to_string())?;
    let mut last = (sequence, hash.to_string());
    for row in rows {
        let row = row.map_err(|e| e.to_string())?;
        if row.0 != last.0 + 1 || row.3 != last.1 {
            return Err(format!("audit chain link mismatch at sequence {}", row.0));
        }
        check_audit_row(&row)?;
        last = (row.0, row.4);
    }
    Ok(last)
}

fn authenticate_request(headers: &HeaderMap, state: &AppState) -> Result<AuthIdentity, StatusCode> {
    let raw_key = if let Some(key_hdr) = headers.get("x-ish-key").and_then(|v| v.to_str().ok()) {
        Some(key_hdr.trim().to_string())
    } else if let Some(auth_hdr) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        auth_hdr
            .strip_prefix("Bearer ")
            .map(|token| token.trim().to_string())
    } else {
        None
    };

    if let Some(key) = raw_key {
        let mut hasher = Sha256::new();
        hasher.update(key.as_bytes());
        let hash = hex::encode(hasher.finalize());

        let keys = state.api_keys.read();
        if let Some((bound_tenant, role)) = keys.get(&hash) {
            return Ok(AuthIdentity {
                key_prefix: hash[..12].to_string(),
                tenant: bound_tenant.clone(),
                role: role.clone(),
            });
        }
    }

    Err(StatusCode::UNAUTHORIZED)
}

fn is_system_admin(auth: &AuthIdentity) -> bool {
    auth.role == UserRole::Admin && auth.tenant == "default"
}

/// Whether a caller's model call may be made with the server's provider key (`/api/chat`,
/// `/api/decide`, the turn a session prompt starts): a system administrator.
fn may_use_server_key(auth: &AuthIdentity) -> bool {
    is_system_admin(auth)
}

/// Whether a key may send work to models or write trace data (`/api/decide`, OTLP ingest): an
/// administrator or a developer. An auditor only reads.
fn may_write(auth: &AuthIdentity) -> bool {
    matches!(auth.role, UserRole::Admin | UserRole::Developer)
}

/// Whether a key may read the audit log: a system administrator (every entry) or an auditor (the
/// entries of its tenant).
fn may_read_audit(auth: &AuthIdentity) -> bool {
    is_system_admin(auth) || auth.role == UserRole::Auditor
}

/// Whether a key may read traces: a system administrator (every trace) or an auditor (the traces
/// its tenant ingested).
fn may_read_traces(auth: &AuthIdentity) -> bool {
    is_system_admin(auth) || auth.role == UserRole::Auditor
}

/// Refuse a request that its key's role may not make (403), or that is over a per-tenant limit
/// of its route (429). Decided from the request line alone, so a refused request has no body
/// read and no work queued for it.
///
/// A developer writes and spends (`/api/decide`, trace ingest); an auditor reads (the audit log,
/// traces); both may test a masking policy; everything else is the system administrator's.
fn refuse_route(
    state: &AppState,
    auth: &AuthIdentity,
    method: &Method,
    path: &str,
) -> Option<ApiResponse> {
    let admin = is_system_admin(auth);
    let limits = &state.limits;
    // (the role may call it, the refusal, its bucket: name, requests a minute, the 429 text)
    let (open, refusal, bucket) = if path == "/api/decide" {
        let limit = state.settings.decisions_rate_limit;
        (
            may_write(auth),
            "An administrator or developer key is required",
            Some(("decide", limit, "Decision request rate limit exceeded")),
        )
    } else if path == "/api/otel/v1/traces" || path == "/api/public/otel/v1/traces" {
        let bucket = (
            "otlp",
            limits.otlp_rate_limit,
            "Trace ingest rate limit exceeded",
        );
        (
            may_write(auth),
            "An administrator or developer key is required",
            (!admin).then_some(bucket),
        )
    } else if path == "/api/audit" && method == Method::GET {
        let bucket = (
            "audit",
            limits.audit_read_rate_limit,
            "Audit read rate limit exceeded",
        );
        (
            may_read_audit(auth),
            "A system administrator or auditor key is required",
            (!admin).then_some(bucket),
        )
    } else if (path == "/api/traces" || path.starts_with("/api/traces/")) && method == Method::GET {
        let bucket = (
            "traces",
            limits.trace_read_rate_limit,
            "Trace read rate limit exceeded",
        );
        (
            may_read_traces(auth),
            "A system administrator or auditor key is required",
            (!admin).then_some(bucket),
        )
    } else if path == "/api/policy/test-mask" && method == Method::POST {
        let bucket = (
            "mask",
            limits.mask_test_rate_limit,
            "Policy test rate limit exceeded",
        );
        (true, "", (!admin).then_some(bucket))
    } else {
        (admin, "System administrator access required", None)
    };
    if !open {
        return Some(forbidden(refusal));
    }
    let (name, limit, error) = bucket?;
    if state
        .route_limiter
        .write()
        .check_and_record(&format!("{name}:{}", auth.tenant), limit)
    {
        return None;
    }
    Some(json_response(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"ok": false, "error": error, "limit_per_minute": limit}),
    ))
}

/// The tenant whose traces `auth` reads (None: every trace, for a system administrator).
fn trace_scope(auth: &AuthIdentity) -> Option<String> {
    (!is_system_admin(auth)).then(|| auth.tenant.clone())
}

/// Whether trace `trace_id` is one `scope` reads ([`trace_scope`]).
fn trace_in_scope(
    conn: &Connection,
    trace_id: &str,
    scope: Option<&str>,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM traces WHERE trace_id=?1 AND (?2 IS NULL OR tenant=?2))",
        params![trace_id, scope],
        |row| row.get(0),
    )
}

type ApiResponse = Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>>;

/// A request body of at most `limit` bytes, or the error response.
async fn read_body(mut incoming: Incoming, limit: usize) -> Result<Vec<u8>, Box<ApiResponse>> {
    use http_body_util::BodyExt;
    let too_large = || {
        Box::new(json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"ok": false, "error": format!("Request body exceeds the {limit} byte limit"), "max_body_bytes": limit}),
        ))
    };
    // A declared length over the limit is refused before any of the body is read.
    if hyper::body::Body::size_hint(&incoming).lower() > limit as u64 {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(frame) = incoming.frame().await {
        let Ok(frame) = frame else {
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Failed to read request body"}),
            )));
        };
        if let Some(data) = frame.data_ref() {
            if body.len().saturating_add(data.len()) > limit {
                return Err(too_large());
            }
            body.extend_from_slice(data);
        }
    }
    Ok(body)
}

fn forbidden(message: &str) -> ApiResponse {
    json_response(
        StatusCode::FORBIDDEN,
        json!({"ok": false, "error": message}),
    )
}

/// Give each caller-set timing and retry field of a `/api/decide` request the server's maximum
/// when it is absent or larger ([`DECIDE_BOUNDS`]). A value of the wrong type is refused here (the
/// error message): the model layer would use its own default for it, which can be larger.
fn bound_decide_payload(payload: &mut serde_json::Map<String, Value>) -> Result<(), String> {
    for (name, max) in DECIDE_BOUNDS {
        let whole = *name == "retry_attempts";
        let given = match payload.get(*name) {
            None | Some(Value::Null) => None,
            Some(value) if whole => Some(
                value
                    .as_u64()
                    .map(|count| count as f64)
                    .ok_or_else(|| format!("{name} must be a non-negative integer"))?,
            ),
            Some(value) => Some(
                value
                    .as_f64()
                    .ok_or_else(|| format!("{name} must be a number"))?,
            ),
        };
        if given.is_none_or(|value| value > *max) {
            let value = if whole {
                json!(*max as u64)
            } else {
                json!(*max)
            };
            payload.insert((*name).to_string(), value);
        }
    }
    Ok(())
}

/// A model request's `base_url`; a blank one is absent, as a blank key is.
fn request_base_url(request: &Value) -> Option<&str> {
    request
        .get("base_url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
}

/// The model configuration of a `/api/chat` request for `provider` (the model layer's name) and
/// `key`. A sampling override is sent only when the request sets one.
fn chat_model_config(request: &Value, provider: &str, model: &str, key: &str) -> Value {
    let mut config = json!({
        "provider": provider,
        "model": model,
        "api_key": key,
        "base_url": request_base_url(request),
        "max_output_tokens": request.get("max_output_tokens"),
        "extra_headers": request.get("extra_headers"),
    });
    if let Some(temperature) = request.get("temperature").and_then(Value::as_f64) {
        config["temperature"] = json!(temperature);
    }
    config
}

/// Whether a model request names headers of its own (`extra_headers`, not null and not empty).
fn has_extra_headers(extra_headers: Option<&Value>) -> bool {
    match extra_headers {
        None | Some(Value::Null) => false,
        Some(Value::Object(headers)) => !headers.is_empty(),
        Some(_) => true,
    }
}

/// A `/api/decide` or `/api/chat` request refused for what it asks, in the project's error shape:
/// `{"ok": false, "code", "error", "details": {"kind"}}`.
fn model_request_refused(
    status: StatusCode,
    code: UiErrorCode,
    kind: &str,
    message: impl Into<String>,
) -> ApiResponse {
    let mut body = UiError::new(code, message)
        .with_details(json!({"kind": kind}))
        .to_body();
    body["ok"] = json!(false);
    json_response(status, body)
}

/// The reply to `extra_headers` on a request that would be sent with the server's provider key.
fn extra_headers_refused() -> ApiResponse {
    model_request_refused(
        StatusCode::BAD_REQUEST,
        UiErrorCode::InvalidRequest,
        "extra_headers",
        "extra_headers are not accepted on a request that uses the server's provider key; send your own api_key to set headers",
    )
}

fn key_refused(refusal: &KeyRefusal) -> ApiResponse {
    let (status, message) = refusal.status_and_message();
    let (code, kind) = match refusal {
        KeyRefusal::ServerKeyNotAllowed => (UiErrorCode::AuthRequired, "server_key_not_allowed"),
        KeyRefusal::BaseUrl(_) => (UiErrorCode::InvalidRequest, "base_url"),
    };
    model_request_refused(status, code, kind, message)
}

/// `text` cut to [`MAX_REFLECTED_ERROR_CHARS`] characters.
fn truncate_reflected(text: &str) -> String {
    match text.char_indices().nth(MAX_REFLECTED_ERROR_CHARS) {
        None => text.to_string(),
        Some((cut, _)) => format!("{}... (truncated)", &text[..cut]),
    }
}

/// `POST /api/decide`. The call runs on its own thread (never on the runtime's blocking pool,
/// which the status route and the UI files also use), at most [`MAX_DECIDE_CALLS`] at once, with
/// its timing fields bounded and the reply awaited for at most [`DECIDE_DEADLINE`].
async fn decide(state: &Arc<AppState>, auth: &AuthIdentity, body: &RequestBody) -> ApiResponse {
    let mut payload = match body.coded_members(ish_models::MODEL_DECIDE_MEMBERS) {
        Ok(members) => members,
        Err(refused) => return *refused,
    };
    // The provider and the model go into the audit entry: short strings, or the request is
    // refused before anything is recorded.
    for name in ["provider", "model"] {
        match payload.get(name) {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) if text.len() <= MAX_MODEL_NAME_BYTES => {}
            Some(_) => {
                return model_request_refused(
                    StatusCode::BAD_REQUEST,
                    UiErrorCode::InvalidRequest,
                    "field",
                    format!("{name} must be a string of at most {MAX_MODEL_NAME_BYTES} bytes"),
                )
            }
        }
    }
    // A blank base_url is absent, as a blank key is.
    if payload
        .get("base_url")
        .and_then(Value::as_str)
        .is_some_and(|url| url.trim().is_empty())
    {
        payload.remove("base_url");
    }
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai")
        .to_string();
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Only a system administrator chooses any endpoint; another caller's request goes to the
    // provider's own endpoint or one the operator listed, whoever's key it carries.
    if let (Some(url), false) = (&base_url, is_system_admin(auth)) {
        if state.settings.check_base_url(url).is_err() {
            return model_request_refused(
                StatusCode::BAD_REQUEST,
                UiErrorCode::InvalidRequest,
                "base_url",
                "base_url is not an allowed model endpoint of this server: only a system administrator may name an endpoint the operator did not list in ISH_ALLOWED_BASE_URLS (leave base_url unset to use the provider's own endpoint)",
            );
        }
    }
    if provider != "mock" {
        let own_key = payload
            .get("api_key")
            .and_then(Value::as_str)
            .is_some_and(|key| !key.trim().is_empty());
        if !own_key && has_extra_headers(payload.get("extra_headers")) {
            return extra_headers_refused();
        }
        match state.settings.model_key(
            &provider,
            payload.get("api_key").and_then(Value::as_str),
            base_url.as_deref(),
            may_use_server_key(auth),
        ) {
            Ok(Some(key)) => {
                payload.insert("api_key".into(), Value::String(key));
            }
            // the server's environment key, read by the model layer for the endpoint checked
            Ok(None) => {
                payload.remove("api_key");
            }
            Err(refusal) => return key_refused(&refusal),
        }
    }
    if let Err(error) = bound_decide_payload(&mut payload) {
        return model_request_refused(
            StatusCode::BAD_REQUEST,
            UiErrorCode::InvalidRequest,
            "field",
            error,
        );
    }
    // The slot is taken before the request is recorded and stays with the call's thread until
    // the core returns, whether or not the client is still waiting.
    let tenant_key = format!("decide:{}", auth.tenant);
    let tenant_max = state.limits.max_tenant_decide_calls;
    let Some(tenant_place) = state.in_flight.enter(tenant_key, tenant_max) else {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "error": "Too many decision requests of this tenant are running; retry later", "max_in_flight": tenant_max}),
        );
    };
    let Ok(permit) = Arc::clone(&state.decide_slots).try_acquire_owned() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "Too many decision requests are running; retry later", "max_in_flight": state.limits.max_decide_calls}),
        );
    };
    let details = json!({"tenant": auth.tenant, "provider": payload.get("provider"), "model": payload.get("model")});
    let recorded = db_write(state, move |state| {
        append_persistent_audit_event(state, "DECISION_REQUESTED", details)
    });
    match recorded.await {
        Ok(true) => {}
        Ok(false) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Audit storage is unavailable; decision request was not sent"}),
            )
        }
        Err(db_threads::Busy) => return busy_response(),
    }
    let request = Value::Object(payload).to_string();
    let core = Arc::clone(&state.core);
    let (sender, receiver) = oneshot::channel();
    let worker = std::thread::Builder::new()
        .name("ish-decide".into())
        .spawn(move || {
            let result = core
                .invoke("model.decide", request.as_bytes())
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    String::from_utf8(bytes).map_err(|_| "Core returned invalid UTF-8".to_string())
                });
            // The slot is free before the reply is, so the caller's next request finds it.
            drop((permit, tenant_place));
            let _ = sender.send(result);
        });
    if worker.is_err() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "Unable to start the decision call; retry later"}),
        );
    }
    let reply = match tokio::time::timeout(state.limits.decide_deadline, receiver).await {
        Err(_) => {
            return json_response(
                StatusCode::GATEWAY_TIMEOUT,
                json!({"ok": false, "error": format!("The decision call did not finish within {} s", state.limits.decide_deadline.as_secs_f64())}),
            )
        }
        Ok(Err(_)) => Err("Decision worker ended without a result".to_string()),
        Ok(Ok(result)) => result,
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": truncate_reflected(&error)}),
            );
        }
    };
    let mut parsed: Value = match serde_json::from_str(&reply) {
        Ok(value) => value,
        Err(_) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                json!({"ok": false, "error": "Core returned invalid JSON"}),
            )
        }
    };
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        if let Some(error) = parsed.get("error").and_then(Value::as_str) {
            parsed["error"] = Value::String(truncate_reflected(error));
        }
        return json_response(StatusCode::UNPROCESSABLE_ENTITY, parsed);
    }
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) || parsed.get("data").is_none() {
        return json_response(
            StatusCode::BAD_GATEWAY,
            json!({"ok": false, "error": "Core returned an invalid Decisions API response"}),
        );
    }
    json_response(StatusCode::OK, parsed)
}

/// One OTLP span as the trace tables store it.
struct IngestSpan {
    trace_id: String,
    span_id: String,
    parent: Option<String>,
    name: String,
    entity_type: &'static str,
    input: Option<String>,
    output: Option<String>,
    output_json: String,
    start: f64,
    end: f64,
    total_tokens: u64,
    cost: f64,
    status: &'static str,
    scores: Vec<(String, f64)>,
}

/// `text` cut to at most `max` bytes, at a character boundary.
fn cut_to_bytes(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn parse_otlp_span(
    span: &Value,
    ordinal: usize,
    secrets: &Redactor,
    budget: &MaskBudget,
) -> Result<Option<IngestSpan>, OverBudget> {
    Ok(match read_otlp_span(span, ordinal) {
        Some(read) => Some(masked_otlp_span(span, read, secrets, budget)?),
        None => None,
    })
}

/// What of a span is read as it came: its ids and its times.
struct ReadSpan<'a> {
    trace_id: &'a str,
    start: f64,
    end: f64,
    span_id: String,
}

fn read_otlp_span(span: &Value, ordinal: usize) -> Option<ReadSpan<'_>> {
    let trace_id = span
        .get("traceId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let start = span
        .get("startTimeUnixNano")
        .and_then(Value::as_str)
        .and_then(|v| v.parse::<f64>().ok())
        .map(|n| n / 1e9)
        .filter(|seconds| (0.0..=MAX_SPAN_SECONDS).contains(seconds))
        .unwrap_or(chrono::Utc::now().timestamp() as f64);
    let end = span
        .get("endTimeUnixNano")
        .and_then(Value::as_str)
        .and_then(|v| v.parse::<f64>().ok())
        .map(|n| n / 1e9)
        .filter(|seconds| (0.0..=MAX_SPAN_SECONDS).contains(seconds))
        .unwrap_or(start);
    let span_id = span
        .get("spanId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{trace_id}-{ordinal}"));
    Some(ReadSpan {
        trace_id,
        start,
        end,
        span_id,
    })
}

fn masked_otlp_span(
    span: &Value,
    read: ReadSpan<'_>,
    secrets: &Redactor,
    budget: &MaskBudget,
) -> Result<IngestSpan, OverBudget> {
    let ReadSpan {
        trace_id,
        start,
        end,
        span_id,
    } = read;
    // Masked before it is cut: a cut could divide a secret.
    let name = cut_to_bytes(
        secrets.mask_within(
            span.get("name").and_then(Value::as_str).unwrap_or("span"),
            budget,
        )?,
        MAX_SPAN_NAME_BYTES,
    );
    let parent = span
        .get("parentSpanId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // Everything stored of the span but its ids is read from these.
    let mut attrs = span.get("attributes").cloned().unwrap_or(json!([]));
    secrets.mask_value_within(&mut attrs, budget)?;
    let text = |value: Value| {
        let text = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        cut_to_bytes(text, MAX_SPAN_TEXT_BYTES)
    };
    let input = otlp_attribute(&attrs, "gen_ai.prompt")
        .or_else(|| otlp_attribute(&attrs, "gen_ai.input.messages"))
        .map(text);
    let output = otlp_attribute(&attrs, "gen_ai.completion")
        .or_else(|| otlp_attribute(&attrs, "gen_ai.output.messages"))
        .map(text);
    let numeric = |key: &str| {
        otlp_attribute(&attrs, key)
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0)
            .min(MAX_SPAN_TOKENS)
    };
    let prompt_tokens = numeric("gen_ai.usage.input_tokens");
    let completion_tokens = numeric("gen_ai.usage.output_tokens");
    let cached_tokens = numeric("gen_ai.usage.cache_read_input_tokens");
    let reasoning_tokens = numeric("gen_ai.usage.reasoning_tokens");
    let total_tokens = prompt_tokens.saturating_add(completion_tokens);
    let model = otlp_attribute(&attrs, "gen_ai.request.model")
        .or_else(|| otlp_attribute(&attrs, "gen_ai.response.model"));
    let provider = otlp_attribute(&attrs, "gen_ai.system");
    let cost = otlp_attribute(&attrs, "ish.estimated_cost_usd").and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .filter(|cost: &f64| cost.is_finite() && *cost >= 0.0)
    });
    let is_tool = name.to_ascii_lowercase().contains("tool")
        || otlp_attribute(&attrs, "gen_ai.operation.name")
            .and_then(|v| v.as_str().map(str::to_owned))
            .as_deref()
            == Some("execute_tool");
    let mut scores = Vec::new();
    for attribute in attrs.as_array().into_iter().flatten() {
        let score_name = attribute.get("key").and_then(Value::as_str).unwrap_or("");
        if !(score_name.starts_with("ish.score.") || score_name == "gen_ai.evaluation.score") {
            continue;
        }
        let value = attribute.get("value").and_then(|v| {
            v.get("doubleValue")
                .or_else(|| v.get("intValue"))
                .or_else(|| v.get("boolValue"))
        });
        let score = value.and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_u64().map(|n| n as f64))
                .or_else(|| value.as_bool().map(|b| if b { 1.0 } else { 0.0 }))
        });
        if let Some(score) = score {
            scores.push((
                cut_to_bytes(score_name.to_string(), MAX_SPAN_NAME_BYTES),
                score,
            ));
            if scores.len() == MAX_SPAN_SCORES {
                break;
            }
        }
    }
    let mut summary = json!({"model":model,"provider":provider,"prompt_tokens":prompt_tokens,"completion_tokens":completion_tokens,"cached_prompt_tokens":cached_tokens,"reasoning_tokens":reasoning_tokens,"total_tokens":total_tokens,"cost_usd":cost,"attributes":attrs});
    let mut output_json = summary.to_string();
    if output_json.len() > MAX_SPAN_ATTRIBUTES_BYTES {
        // too large to keep: the counts stay, the attributes (and the names read from them) go
        for member in ["attributes", "model", "provider"] {
            summary[member] = Value::Null;
        }
        summary["attributes_truncated"] = json!(true);
        output_json = summary.to_string();
    }
    Ok(IngestSpan {
        trace_id: trace_id.to_string(),
        span_id,
        parent,
        name,
        entity_type: if is_tool { "tool" } else { "model" },
        input,
        output,
        output_json,
        start,
        end,
        total_tokens,
        cost: cost.unwrap_or(0.0),
        status: if span.pointer("/status/code").and_then(Value::as_i64) == Some(2) {
            "error"
        } else {
            "completed"
        },
        scores,
    })
}

/// What one ingest request has learnt about the traces it writes to, so that each limit costs one
/// query a trace and not one a span.
#[derive(Default)]
struct IngestTally {
    /// Spans of a trace: the stored ones and this request's.
    spans: HashMap<String, usize>,
    /// Scores of a trace.
    scores: HashMap<String, usize>,
    /// Depth of the spans this request stored (a root is 1), by trace and span id.
    depths: HashMap<(String, String), usize>,
    /// Spans this request sent that lie too deep: what hangs below them is rejected with them.
    too_deep: std::collections::HashSet<(String, String)>,
}

/// The depth `span` gets below its trace's root (a root is 1), or None when that is over
/// [`MAX_SPAN_DEPTH`] or its parents form a ring. A parent that is not stored counts as a root.
fn ingest_span_depth(
    tx: &rusqlite::Transaction<'_>,
    tally: &IngestTally,
    span: &IngestSpan,
) -> rusqlite::Result<Option<usize>> {
    use rusqlite::OptionalExtension;
    let mut above = 0_usize;
    let mut next = span.parent.clone();
    while let Some(id) = next {
        let key = (span.trace_id.clone(), id.clone());
        if let Some(depth) = tally.depths.get(&key) {
            above += depth;
            break;
        }
        if above >= MAX_SPAN_DEPTH || id == span.span_id || tally.too_deep.contains(&key) {
            return Ok(None);
        }
        above += 1;
        next = tx
            .query_row(
                "SELECT parent_id FROM spans WHERE span_id=?1 AND trace_id=?2",
                params![id, span.trace_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
    }
    Ok((above < MAX_SPAN_DEPTH).then_some(above + 1))
}

/// Store one span for `tenant` inside the request's transaction: false (nothing written) when the
/// trace belongs to another tenant, an id is longer than [`MAX_SPAN_ID_BYTES`], the trace has [`MAX_TRACE_SPANS`] spans, or the span would
/// lie deeper than [`MAX_SPAN_DEPTH`]. A trace a request creates belongs to the request's tenant;
/// a trace with no tenant (written by the server's own runs) belongs to the system administrator.
fn store_otlp_span(
    tx: &rusqlite::Transaction<'_>,
    agent: &str,
    tenant: &str,
    system_admin: bool,
    span: &IngestSpan,
    tally: &mut IngestTally,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let ids = [
        Some(&span.trace_id),
        Some(&span.span_id),
        span.parent.as_ref(),
    ];
    if ids
        .into_iter()
        .flatten()
        .any(|id| id.len() > MAX_SPAN_ID_BYTES)
    {
        return Ok(false);
    }
    let owner: Option<Option<String>> = tx
        .query_row(
            "SELECT tenant FROM traces WHERE trace_id=?1",
            [&span.trace_id],
            |row| row.get(0),
        )
        .optional()?;
    if owner
        .as_ref()
        .is_some_and(|owner| !system_admin && owner.as_deref() != Some(tenant))
    {
        return Ok(false);
    }
    let stored = match tally.spans.get(&span.trace_id) {
        Some(count) => *count,
        None => tx.query_row(
            "SELECT COUNT(*) FROM spans WHERE trace_id=?1",
            [&span.trace_id],
            |row| row.get::<_, usize>(0),
        )?,
    };
    // a span's id names it within its trace only
    let replaces = tx
        .prepare_cached("SELECT 1 FROM spans WHERE trace_id=?1 AND span_id=?2")?
        .exists([&span.trace_id, &span.span_id])?;
    if !replaces && stored >= MAX_TRACE_SPANS {
        return Ok(false);
    }
    let Some(depth) = ingest_span_depth(tx, tally, span)? else {
        let key = (span.trace_id.clone(), span.span_id.clone());
        tally.too_deep.insert(key);
        return Ok(false);
    };
    if owner.is_none() {
        tx.execute(
            "INSERT INTO traces(trace_id,agent_name,input_prompt,start_time,end_time,status,tenant) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![span.trace_id, agent, span.input, span.start, span.end, span.status, tenant],
        )?;
    }
    tx.execute(
        "UPDATE traces SET start_time=MIN(COALESCE(start_time,?1),?1), end_time=MAX(COALESCE(end_time,?2),?2) WHERE trace_id=?3",
        params![span.start, span.end, span.trace_id],
    )?;
    // One failed span fails the trace, whichever of them came first. (A trace without a tenant
    // is a run of the server's own: its run says how it ended.)
    if span.status == "error" {
        tx.execute(
            "UPDATE traces SET status='error' WHERE trace_id=?1 AND tenant IS NOT NULL",
            [&span.trace_id],
        )?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO spans(span_id,trace_id,parent_id,name,entity_type,input,output,output_json,duration_ms,tokens,start_time,cost_usd) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![span.span_id, span.trace_id, span.parent, span.name, span.entity_type, span.input, span.output, span.output_json, (span.end - span.start) * 1000.0, span.total_tokens as i64, span.start, span.cost],
    )?;
    tally
        .spans
        .insert(span.trace_id.clone(), stored + usize::from(!replaces));
    let key = (span.trace_id.clone(), span.span_id.clone());
    tally.depths.insert(key, depth);
    if span.scores.is_empty() {
        return Ok(true);
    }
    let mut scored = match tally.scores.get(&span.trace_id) {
        Some(count) => *count,
        None => tx.query_row(
            "SELECT COUNT(*) FROM studio_scores WHERE trace_id=?1",
            [&span.trace_id],
            |row| row.get::<_, usize>(0),
        )?,
    };
    for (name, score) in &span.scores {
        if scored >= MAX_TRACE_SCORES {
            break;
        }
        tx.execute(
            "INSERT INTO studio_scores(score_id,trace_id,name,value,comment,created_at) VALUES(?1,?2,?3,?4,'OTLP annotation',?5)",
            params![uuid::Uuid::new_v4().to_string(), span.trace_id, name, score, chrono::Utc::now().timestamp() as f64],
        )?;
        scored += 1;
    }
    tally.scores.insert(span.trace_id.clone(), scored);
    Ok(true)
}

/// `POST /api/otel/v1/traces` and `/api/public/otel/v1/traces`: OTLP JSON spans of an
/// administrator or a developer (a developer writes only into its own tenant's traces).
///
/// A request is parsed on a database read thread and stored on the write thread in one
/// transaction, so it is stored whole or not at all. It is bounded before and while it runs: at
/// most [`MAX_INGEST_SPANS`] spans, at most [`MAX_TENANT_INGEST_REQUESTS`] requests of one tenant
/// and [`MAX_INGEST_REQUESTS`] of all being stored or waiting, and a transaction that is rolled
/// back when it has held the database longer than its budget ([`INGEST_BUDGET`]).
async fn ingest_otlp(
    state: &Arc<AppState>,
    auth: &AuthIdentity,
    method: &Method,
    body: Vec<u8>,
) -> ApiResponse {
    if *method != Method::POST {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"ok":false,"error":"POST required"}),
        );
    }
    let in_flight = &state.in_flight;
    let Some(tenant_place) = in_flight.enter(
        format!("ingest:{}", auth.tenant),
        MAX_TENANT_INGEST_REQUESTS,
    ) else {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "error": "Too many ingest requests of this tenant are being stored; retry later", "max_in_flight": MAX_TENANT_INGEST_REQUESTS}),
        );
    };
    let Some(place) = in_flight.enter("ingest".to_string(), MAX_INGEST_REQUESTS) else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "Too many ingest requests are being stored; retry later", "max_in_flight": MAX_INGEST_REQUESTS}),
        );
    };
    // Spans are stored without their secrets, as the run log stores a run's: the forms of a
    // secret and the server's own provider keys. Parsing and masking read no database, so they
    // take no database thread from another tenant.
    let secrets = Redactor::new(state.settings.provider_api_keys.values().cloned());
    let (steps, time) = (
        state.limits.ingest_mask_steps,
        state.limits.ingest_mask_budget,
    );
    let parse = tokio::task::spawn_blocking(move || {
        let budget = MaskBudget::new(steps, Instant::now().checked_add(time));
        let parsed = parse_otlp_request(&body, &secrets, &budget);
        // The places are held for as long as the work runs, also when the caller has gone.
        (parsed, tenant_place, place)
    });
    let Ok((parsed, tenant_place, place)) = parse.await else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok":false,"error":"The request could not be read"}),
        );
    };
    let request = match parsed {
        Ok(request) => request,
        Err(IngestRefusal::NotJson) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"Invalid OTLP JSON"}),
            )
        }
        Err(IngestRefusal::TooManySpans) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"ok": false, "error": format!("An ingest request carries at most {MAX_INGEST_SPANS} spans"), "max_spans": MAX_INGEST_SPANS}),
            )
        }
        Err(IngestRefusal::OverBudget) => return ingest_over_budget(),
    };
    let system_admin = is_system_admin(auth);
    let tenant = auth.tenant.clone();
    let stored = db_write(state, move |state| {
        // The places are given back when the transaction has ended, also when the caller has
        // gone by then.
        let _places = (tenant_place, place);
        store_otlp_request(state, &tenant, system_admin, &request)
    });
    stored
        .await
        .unwrap_or_else(|db_threads::Busy| busy_response())
}

/// The spans of an OTLP request, each with its resource's agent name.
struct IngestRequest {
    spans: Vec<(String, IngestSpan)>,
}

/// Why an ingest request is refused before anything is stored.
enum IngestRefusal {
    NotJson,
    TooManySpans,
    OverBudget,
}

impl From<OverBudget> for IngestRefusal {
    fn from(_: OverBudget) -> Self {
        Self::OverBudget
    }
}

/// The answer to an ingest request that could not be handled within its budget.
fn ingest_over_budget() -> ApiResponse {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"ok": false, "error": "Storing the request took too long and nothing was stored; send fewer spans in a request"}),
    )
}

/// Parse an OTLP JSON request. More than [`MAX_INGEST_SPANS`] spans are refused here, before
/// anything is stored.
fn parse_otlp_request(
    body: &[u8],
    secrets: &Redactor,
    budget: &MaskBudget,
) -> Result<IngestRequest, IngestRefusal> {
    let payload: Value = serde_json::from_slice(body).map_err(|_| IngestRefusal::NotJson)?;
    let mut spans = Vec::new();
    for resource in payload
        .get("resourceSpans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let agent = resource
            .pointer("/resource/attributes")
            .and_then(|attributes| otlp_attribute(attributes, "service.name"));
        let agent = agent.as_ref().and_then(Value::as_str).unwrap_or("otel");
        let agent = cut_to_bytes(secrets.mask_within(agent, budget)?, MAX_SPAN_NAME_BYTES);
        let scopes = resource
            .get("scopeSpans")
            .or_else(|| resource.get("instrumentationLibrarySpans"))
            .and_then(Value::as_array);
        for scope in scopes.into_iter().flatten() {
            for span in scope
                .get("spans")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if spans.len() == MAX_INGEST_SPANS {
                    return Err(IngestRefusal::TooManySpans);
                }
                if let Some(span) = parse_otlp_span(span, spans.len(), secrets, budget)? {
                    spans.push((agent.clone(), span));
                }
            }
        }
    }
    Ok(IngestRequest { spans })
}

/// Store a parsed request's spans for `tenant` in one transaction on the write thread.
fn store_otlp_request(
    state: &AppState,
    tenant: &str,
    system_admin: bool,
    request: &IngestRequest,
) -> ApiResponse {
    let unavailable = || {
        json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok":false,"error":"Database unavailable"}),
        )
    };
    let Some(mut conn) = get_db_conn(state) else {
        return unavailable();
    };
    let budget = state.limits.ingest_budget;
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return unavailable();
    };
    // from here the transaction holds the database
    let started = Instant::now();
    let (mut ingested, mut rejected) = (0_u64, 0_u64);
    let mut tally = IngestTally::default();
    for (agent, span) in &request.spans {
        // Other writers wait behind this transaction: over its budget it is given up (dropping
        // it rolls it back), so the request is stored whole or not at all.
        if started.elapsed() >= budget {
            return ingest_over_budget();
        }
        match store_otlp_span(&tx, agent, tenant, system_admin, span, &mut tally) {
            Ok(true) => ingested += 1,
            Ok(false) => rejected += 1,
            Err(_) => return unavailable(),
        }
    }
    if tx.commit().is_err() {
        return unavailable();
    }
    json_response(
        StatusCode::ACCEPTED,
        json!({"ok":true,"spans_ingested":ingested,"spans_rejected":rejected}),
    )
}

/// Requests in flight, counted by key.
#[derive(Default)]
struct InFlight {
    counts: parking_lot::Mutex<HashMap<String, usize>>,
}

impl InFlight {
    /// Count one more request under `key` unless `max` are in flight; the place is given back
    /// when the guard is dropped.
    fn enter(self: &Arc<Self>, key: String, max: usize) -> Option<InFlightGuard> {
        let mut counts = self.counts.lock();
        let count = counts.entry(key.clone()).or_insert(0);
        if *count >= max {
            if *count == 0 {
                counts.remove(&key);
            }
            return None;
        }
        *count += 1;
        Some(InFlightGuard {
            counted: Arc::clone(self),
            key,
        })
    }
}

struct InFlightGuard {
    counted: Arc<InFlight>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut counts = self.counted.counts.lock();
        if let Some(count) = counts.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// Run `job` on a database read thread ([`db_threads`]).
fn db_read<R: Send + 'static>(
    state: &Arc<AppState>,
    job: impl FnOnce(&Arc<AppState>) -> R + Send + 'static,
) -> impl std::future::Future<Output = Result<R, db_threads::Busy>> + Send + 'static {
    let owned = Arc::clone(state);
    state.db.run(false, move || job(&owned))
}

/// Run `job` on the database write thread, behind the writes queued before it.
fn db_write<R: Send + 'static>(
    state: &Arc<AppState>,
    job: impl FnOnce(&Arc<AppState>) -> R + Send + 'static,
) -> impl std::future::Future<Output = Result<R, db_threads::Busy>> + Send + 'static {
    let owned = Arc::clone(state);
    state.db.run(true, move || job(&owned))
}

/// The Prometheus text of `GET /metrics`: counts read from the database.
fn metrics_text(state: &Arc<AppState>) -> String {
    let (trace_count, span_count) = if let Some(conn) = get_db_conn(state) {
        let tc: i64 = conn
            .query_row("SELECT COUNT(*) FROM traces", [], |r| r.get(0))
            .unwrap_or(0);
        let sc: i64 = conn
            .query_row("SELECT COUNT(*) FROM spans", [], |r| r.get(0))
            .unwrap_or(0);
        (tc, sc)
    } else {
        (0, 0)
    };
    let bb_count = state.blackboard.read().len();
    let audit_count = if let Some(conn) = get_db_conn(state) {
        conn.query_row("SELECT COUNT(*) FROM audit_merkle_chain", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0)
    } else {
        0
    };

    format!(
        "# HELP ish_server_status System online status (1 = online)\n\
         # TYPE ish_server_status gauge\n\
         ish_server_status 1\n\
         # HELP ish_traces_total Total execution traces recorded in WAL\n\
         # TYPE ish_traces_total counter\n\
         ish_traces_total {}\n\
         # HELP ish_spans_total Total spans recorded in WAL\n\
         # TYPE ish_spans_total counter\n\
         ish_spans_total {}\n\
         # HELP ish_blackboard_entries Active shared working memory keys\n\
         # TYPE ish_blackboard_entries gauge\n\
         ish_blackboard_entries {}\n\
         # HELP ish_audit_events_total Cryptographically chained audit events in WAL\n\
         # TYPE ish_audit_events_total counter\n\
         ish_audit_events_total {}\n",
        trace_count, span_count, bb_count, audit_count
    )
}

pub async fn handle_request(
    req: Request<Incoming>,
    state: Arc<AppState>,
) -> Result<
    Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>>,
    Infallible,
> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let uri_query = req.uri().query().unwrap_or("").to_string();
    let headers = req.headers().clone();

    if method == Method::OPTIONS {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(
                "access-control-allow-methods",
                "GET, POST, OPTIONS, PUT, PATCH, DELETE",
            )
            .header(
                "access-control-allow-headers",
                "Content-Type, Authorization, X-Ish-Tenant, X-Ish-Key, Last-Event-ID",
            )
            .body(empty_body())
            .unwrap());
    }

    if path == "/" || path == "/index.html" {
        if let Some(ui_dir) = &state.ui_dir {
            if let Some(response) = ui_response(ui_dir, "/").await {
                return Ok(response);
            }
        }
        let accepts_json = headers
            .get(hyper::header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("application/json"));
        return Ok(headless_status_response(accepts_json));
    }
    if let Some(ui_dir) = &state.ui_dir {
        if !path.starts_with("/api/") && path != "/metrics" {
            if let Some(response) = ui_response(ui_dir, &path).await {
                return Ok(response);
            }
            return Ok(json_response(
                StatusCode::NOT_FOUND,
                json!({"ok":false,"error":"UI asset not found"}),
            ));
        }
    }

    if path == "/metrics" && method == Method::GET {
        match authenticate_request(&headers, &state) {
            Ok(identity) if is_system_admin(&identity) => {}
            Ok(_) => {
                return Ok(json_response(
                    StatusCode::FORBIDDEN,
                    json!({"ok": false, "error": "System administrator access required"}),
                ))
            }
            Err(status) => {
                return Ok(json_response(
                    status,
                    json!({"ok": false, "error": "Unauthorized"}),
                ))
            }
        }
        return Ok(match db_read(&state, metrics_text).await {
            Ok(text) => text_response(
                StatusCode::OK,
                "text/plain; version=0.0.4; charset=utf-8",
                text,
            ),
            Err(db_threads::Busy) => busy_response(),
        });
    }

    let auth = match authenticate_request(&headers, &state) {
        Ok(identity) => identity,
        Err(status) => {
            return Ok(json_response(
                status,
                json!({"ok": false, "error": "Unauthorized: Invalid or missing bearer token/API key."}),
            ));
        }
    };

    let tenant_key = auth.tenant.as_str();
    let rate_limit_enabled = state.settings.rate_limit_enabled;
    let custom_limit = state.tenant_quotas.read().get(tenant_key).copied();
    if custom_limit.is_some() || rate_limit_enabled {
        let limit = custom_limit.unwrap_or(state.settings.default_rate_limit);
        if !state
            .rate_limiter
            .write()
            .check_and_record(tenant_key, limit)
        {
            return Ok(json_response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"ok": false, "error": "Tenant rate limit exceeded", "tenant": tenant_key, "limit_per_minute": limit}),
            ));
        }
    }
    if let Some(refusal) = refuse_route(&state, &auth, &method, &path) {
        return Ok(refusal);
    }
    let session_route = path == "/api/sessions" || path.starts_with("/api/sessions/");
    // A session prompt takes image parts, as on ish-core's session server.
    let max_body_bytes = if session_route && sessions::is_prompt(&state.sessions, &method, &path) {
        state.settings.max_body_bytes.max(PROMPT_BODY_BYTES)
    } else {
        state.settings.max_body_bytes
    };
    let body_timeout = state.limits.body_timeout;
    let body_bytes = match tokio::time::timeout(
        body_timeout,
        read_body(req.into_body(), max_body_bytes),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(response)) => return Ok(*response),
        Err(_) => {
            return Ok(json_response(
                StatusCode::REQUEST_TIMEOUT,
                json!({"ok": false, "error": format!("The request body did not arrive within {} s", body_timeout.as_secs())}),
            ))
        }
    };

    let body = RequestBody::new(body_bytes);
    if session_route {
        if let Some(response) = sessions::handle(
            &state,
            &auth,
            &method,
            &path,
            &uri_query,
            &headers,
            body.session(),
        )
        .await
        {
            return Ok(response);
        }
    }

    if path == "/api/decide" && method == Method::POST {
        return Ok(decide(&state, &auth, &body).await);
    }
    if path == "/api/otel/v1/traces" || path == "/api/public/otel/v1/traces" {
        return Ok(ingest_otlp(&state, &auth, &method, body.otlp()).await);
    }
    if path == "/api/chat" && method == Method::POST {
        return chat(state, auth, body).await;
    }
    // Every other route is synchronous and reads or writes the database, so it runs on the
    // database threads: a route that writes on the write thread, behind the writes before it.
    // What an audit or trace read costs depends on what the caller's tenant stored, so for a key
    // that is not the system administrator's it has a deadline and a place to take.
    let limited_read = !is_system_admin(&auth)
        && method == Method::GET
        && (path == "/api/audit" || path == "/api/traces" || path.starts_with("/api/traces/"));
    let read_place = if limited_read {
        let key = format!("reads:{}", auth.tenant);
        let Some(tenant_place) = state.in_flight.enter(key, MAX_TENANT_READS) else {
            return Ok(json_response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"ok": false, "error": "Too many reads of this tenant are running; retry later", "max_in_flight": MAX_TENANT_READS}),
            ));
        };
        let Some(place) = state
            .in_flight
            .enter("reads".to_string(), MAX_LIMITED_READS)
        else {
            return Ok(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ok": false, "error": "Too many audit and trace reads are running; retry later", "max_in_flight": MAX_LIMITED_READS}),
            ));
        };
        Some((tenant_place, place))
    } else {
        None
    };
    let deadline = limited_read.then_some(state.limits.read_deadline);
    let writes = route_writes(&method, &path);
    let job = {
        let state = Arc::clone(&state);
        move || {
            let (tenant_place, place) = read_place.unzip();
            let response = with_read_deadline(deadline, || {
                match database_routes(state, auth, method, path, uri_query, body) {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            });
            // The server's place is given back when the read has ended, the tenant's when the
            // answer has been written or dropped.
            drop(place);
            match tenant_place {
                Some(place) => hold_until_sent(response, place),
                None => response,
            }
        }
    };
    Ok(state
        .db
        .run(writes, job)
        .await
        .unwrap_or_else(|db_threads::Busy| busy_response()))
}

/// `response`, with `place` kept for as long as the bytes of its body exist: until they are
/// written to the client or dropped with its connection. So a tenant that does not read its
/// answers holds no more of them than it has places.
fn hold_until_sent(response: ApiResponse, place: InFlightGuard) -> ApiResponse {
    struct Held {
        bytes: hyper::body::Bytes,
        _place: InFlightGuard,
    }
    impl AsRef<[u8]> for Held {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }
    let (parts, body) = response.into_parts();
    // Every answer of these routes is whole in memory, so collecting it does not wait.
    let bytes = match futures::FutureExt::now_or_never(http_body_util::BodyExt::collect(body)) {
        Some(Ok(collected)) => collected.to_bytes(),
        Some(Err(never)) => match never {},
        None => hyper::body::Bytes::new(),
    };
    let held = hyper::body::Bytes::from_owner(Held {
        bytes,
        _place: place,
    });
    let body = http_body_util::Full::new(held);
    Response::from_parts(parts, http_body_util::BodyExt::boxed(body))
}

/// Whether a route of [`database_routes`] writes to the database: every method but GET, except
/// `POST /api/policy/test-mask`, which only computes.
fn route_writes(method: &Method, path: &str) -> bool {
    *method != Method::GET && path != "/api/policy/test-mask"
}

/// The answer when what is stored cannot be read: an error, never a shorter answer.
fn unreadable() -> ApiResponse {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"ok": false, "error": "Stored data could not be read"}),
    )
}

/// The rows of `sql` (one JSON value of each): every row is read or the error is returned.
fn query_rows(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
) -> rusqlite::Result<Vec<Value>> {
    conn.prepare(sql)?.query_map(params, row)?.collect()
}

/// [`query_rows`] of a list of the run log, from `table`: at most [`MAX_LISTED_ROWS`] rows, and
/// whether there are more. A database no run has written has no such table, and lists nothing.
fn run_log_rows(
    conn: &Connection,
    table: &str,
    sql: &str,
    params: impl rusqlite::Params,
    row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
) -> rusqlite::Result<(Vec<Value>, bool)> {
    if !has_table(conn, table)? {
        return Ok((Vec::new(), false));
    }
    let sql = format!("{sql} LIMIT {}", MAX_LISTED_ROWS + 1);
    let mut rows = query_rows(conn, &sql, params, row)?;
    let more = rows.len() > MAX_LISTED_ROWS;
    rows.truncate(MAX_LISTED_ROWS);
    Ok((rows, more))
}

/// The blob `handle` names in the store in `folder`, and that store. Reading creates nothing: a
/// folder that is not there holds no blob.
fn find_blob(
    state: &AppState,
    folder: PathBuf,
    handle: &str,
) -> Option<(ish_data_plane::BlobTable, Vec<u8>)> {
    let mut tables = state.blob_tables.lock();
    if let Some(blobs) = tables.get(&folder) {
        if let Some(bytes) = blobs.get(handle) {
            return Some((blobs.clone(), bytes));
        }
    }
    if !folder.is_dir() {
        return None;
    }
    // no payload is kept in memory: a blob that was deleted is not served
    let blobs = ish_data_plane::BlobTable::with_cache_capacity(Some(&folder), 0);
    tables.insert(folder, blobs.clone());
    blobs.get(handle).map(|bytes| (blobs, bytes))
}

/// The answer when the database threads have no room for another job.
fn busy_response() -> ApiResponse {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"ok": false, "error": "The server is busy; retry later"}),
    )
}

/// The routes that are answered from the database without waiting for anything else. Runs on a
/// database thread ([`db_threads`]), never on an async worker.
fn database_routes(
    state: Arc<AppState>,
    auth: AuthIdentity,
    method: Method,
    path: String,
    uri_query: String,
    body: RequestBody,
) -> Result<ApiResponse, Infallible> {
    if path == "/api/status" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let counts = get_db_conn(&state).map(|conn| -> rusqlite::Result<(i64, i64)> {
            let count = |sql| conn.query_row(sql, [], |row| row.get(0));
            Ok((
                count("SELECT COUNT(*) FROM traces")?,
                count("SELECT COUNT(*) FROM spans")?,
            ))
        });
        let Some(Ok((trace_count, span_count))) = counts else {
            return Ok(unreadable());
        };

        // A quick, local operation, answered here rather than on the blocking pool, so a full
        // pool cannot hold up the status route.
        let crypto_val: Value = state
            .core
            .invoke("crypto.info", b"{}")
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(json!({}));

        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "status": "online",
                "version": env!("CARGO_PKG_VERSION"),
                "abi_version": state.core.abi_version(),
                "workspace": state.workspace.to_string_lossy(),
                "db_active": true,
                "tier": "local_control_plane",
                "tenant": auth.tenant,
                "role": match auth.role {
                    UserRole::Admin => "admin",
                    UserRole::Developer => "developer",
                    UserRole::Auditor => "auditor",
                },
                "stats": {
                    "traces": trace_count,
                    "spans": span_count
                },
                "crypto": crypto_val.get("data").unwrap_or(&json!({})),
                "polyglot_sdks": ["rust", "python", "typescript", "csharp", "java", "go", "c"]
            }),
        ));
    }

    if path == "/api/analytics" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let query: HashMap<String, String> = uri_query
            .split('&')
            .filter_map(|p| {
                let mut it = p.splitn(2, '=');
                Some((
                    it.next()?.to_owned(),
                    it.next()
                        .unwrap_or("")
                        .replace('+', " ")
                        .replace("%20", " "),
                ))
            })
            .collect();
        let after = query.get("start_after").and_then(|v| v.parse::<f64>().ok());
        let before = query
            .get("start_before")
            .and_then(|v| v.parse::<f64>().ok());
        let figures = get_db_conn(&state).and_then(|conn| {
            let read = || -> rusqlite::Result<_> {
                let traces=conn.query_row("SELECT COUNT(*) FROM traces WHERE (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0))?;
                let passed=conn.query_row("SELECT COUNT(*) FROM traces WHERE lower(COALESCE(status,'')) IN ('passed','completed') AND (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0))?;
                let failed=conn.query_row("SELECT COUNT(*) FROM traces WHERE lower(COALESCE(status,'')) IN ('error','failed') AND (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0))?;
                let tokens=conn.query_row("SELECT COALESCE(SUM(MIN(MAX(CAST(COALESCE(s.tokens,CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.total_tokens') AS INTEGER)) AS INTEGER),0),1000000000)),0) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0))?.max(0) as u64;
                let cost=conn.query_row(concat!("SELECT COALESCE(SUM(", span_cost!(), "),0) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2)"),params![after,before],|r|r.get::<_,f64>(0))?;
                let usage=conn.query_row("SELECT COALESCE(SUM(MIN(MAX(CAST(CAST(COALESCE(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.prompt_tokens'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.prompt_tokens')) AS INTEGER) AS INTEGER),0),1000000000)),0),COALESCE(SUM(MIN(MAX(CAST(CAST(COALESCE(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.completion_tokens'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.completion_tokens')) AS INTEGER) AS INTEGER),0),1000000000)),0),COALESCE(SUM(MIN(MAX(CAST(CAST(COALESCE(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.cached_prompt_tokens'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.cached_prompt_tokens')) AS INTEGER) AS INTEGER),0),1000000000)),0),COALESCE(SUM(MIN(MAX(CAST(CAST(COALESCE(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.reasoning_tokens'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.reasoning_tokens')) AS INTEGER) AS INTEGER),0),1000000000)),0) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2)",params![after,before],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?)))?;
                let models=conn.prepare(concat!("SELECT CAST(COALESCE(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.model'),json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.model'),'unknown') AS TEXT),SUM(MIN(MAX(CAST(COALESCE(s.tokens,CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.total_tokens') AS INTEGER),0) AS INTEGER),0),1000000000)),SUM(", span_cost!(), ") FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2) GROUP BY 1 ORDER BY 2 DESC"))?.query_map(params![after,before],|r|Ok(json!({"model":r.get::<_,String>(0)?,"tokens":r.get::<_,i64>(1)?,"cost_usd":r.get::<_,f64>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
                let agents=conn.prepare(concat!("WITH per_trace AS (SELECT t.trace_id,COALESCE(t.agent_name,'unknown') agent,lower(COALESCE(t.status,'')) status,MIN(MAX(COALESCE(t.end_time-t.start_time,0)*1000,0),1e15) latency,COALESCE(SUM(MIN(MAX(CAST(COALESCE(s.tokens,CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.total_tokens') AS INTEGER),0) AS INTEGER),0),1000000000)),0) tokens,COALESCE(SUM(", span_cost!(), "),0) cost FROM traces t LEFT JOIN spans s USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2) GROUP BY t.trace_id) SELECT agent,COUNT(*),SUM(CASE WHEN status IN ('passed','completed') THEN 1 ELSE 0 END),SUM(CASE WHEN status IN ('failed','error') THEN 1 ELSE 0 END),AVG(latency),SUM(tokens),SUM(cost) FROM per_trace GROUP BY agent ORDER BY COUNT(*) DESC"))?.query_map(params![after,before],|r|Ok(json!({"agent_name":r.get::<_,String>(0)?,"traces":r.get::<_,i64>(1)?,"passed":r.get::<_,i64>(2)?,"failed":r.get::<_,i64>(3)?,"mean_latency_ms":r.get::<_,f64>(4)?,"tokens":r.get::<_,i64>(5)?,"cost_usd":r.get::<_,f64>(6)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
                let volume=conn.prepare("SELECT CAST(MIN(MAX(start_time,0),1e12)/3600 AS INTEGER)*3600,COUNT(*),COALESCE(SUM((SELECT SUM(MIN(MAX(CAST(COALESCE(s.tokens,CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.total_tokens') AS INTEGER),0) AS INTEGER),0),1000000000)) FROM spans s WHERE s.trace_id=t.trace_id)),0) FROM traces t WHERE start_time IS NOT NULL AND (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2) GROUP BY 1 ORDER BY 1")?.query_map(params![after,before],|r|Ok(json!({"bucket_start":r.get::<_,i64>(0)?,"traces":r.get::<_,i64>(1)?,"tokens":r.get::<_,i64>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
                let scores=conn.prepare("SELECT COALESCE(t.agent_name,'unknown'),COUNT(*),AVG(sc.value) FROM studio_scores sc JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2) GROUP BY 1 ORDER BY 2 DESC")?.query_map(params![after,before],|r|Ok(json!({"agent_name":r.get::<_,String>(0)?,"score_count":r.get::<_,i64>(1)?,"mean_score":r.get::<_,Option<f64>>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((tokens, traces, passed, failed, cost, usage, models, agents, volume, scores))
            };
            read().ok()
        });
        let Some((tokens, traces, passed, failed, cost, usage, models, agents, volume, scores)) =
            figures
        else {
            return Ok(unreadable());
        };
        let prompt = usage.0.max(0);
        let cached = usage.2.max(0);
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"tenant":auth.tenant,"total_traces":traces,"passed_traces":passed,"pass_rate":if traces>0{passed as f64/traces as f64}else{0.0},"failed_traces":failed,"error_rate":if traces>0{failed as f64/traces as f64}else{0.0},"total_cost_usd":cost,"tokens_processed":tokens,"prompt_tokens":prompt,"completion_tokens":usage.1.max(0),"cached_tokens":cached,"reasoning_tokens":usage.3.max(0),"prompt_cache_hit_ratio":if prompt>0{Some(cached as f64/prompt as f64)}else{None},"models":models,"agents":agents,"volume":volume,"score_aggregates":scores,"start_after":after,"start_before":before}),
        ));
    }

    if path.starts_with("/api/auth/keys/") && method == Method::DELETE {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let hash = decoded_path_segment(&path, "/api/auth/keys/", "");
        if hash.len() < 12 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"Key hash prefix must contain at least 12 hexadecimal characters"}),
            ));
        }
        let mut revoked = String::new();
        let outcome = audited_change(&state, "API_KEY_REVOKED", |tx| {
            let matching: i64 = tx.query_row(
                "SELECT COUNT(*) FROM issued_api_keys WHERE substr(key_hash,1,length(?1))=?1",
                [hash.as_str()],
                |row| row.get(0),
            )?;
            let ambiguous = "Key prefix must match exactly one issued key";
            match matching {
                0 => return Err(Refused::NotFound(ambiguous)),
                1 => {}
                _ => return Err(Refused::Conflict(ambiguous)),
            }
            revoked = tx.query_row(
                "DELETE FROM issued_api_keys WHERE substr(key_hash,1,length(?1))=?1 RETURNING key_hash",
                [hash.as_str()],
                |row| row.get(0),
            )?;
            Ok(json!({"key_hash":hash,"tenant":auth.tenant}))
        });
        return Ok(match outcome {
            Ok(()) => {
                state.api_keys.write().remove(&revoked);
                json_response(StatusCode::OK, json!({"ok":true}))
            }
            Err(refused) => json_response(
                refused.status(),
                json!({"ok":false,"error":refused.message()}),
            ),
        });
    }
    if path == "/api/auth/keys" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let keys = get_db_conn(&state).map(|conn| {
            query_rows(&conn, "SELECT substr(key_hash,1,12),tenant,role,name,created_at FROM issued_api_keys ORDER BY created_at DESC", [], |r|Ok(json!({"key_hash_prefix":r.get::<_,String>(0)?,"tenant":r.get::<_,String>(1)?,"role":r.get::<_,String>(2)?,"name":r.get::<_,String>(3)?,"created_at":r.get::<_,f64>(4)?,"active":r.get::<_,String>(1)?!="default"})))
        });
        let Some(Ok(keys)) = keys else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"keys":keys}),
        ));
    }

    if path == "/api/skills" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let skills = state.skills.read();
        let mut list: Vec<SkillRegistryEntry> = skills.values().cloned().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "skills": list}),
        ));
    }

    if path.starts_with("/api/skills/") && path.ends_with("/rollback") && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/skills/", "/rollback");
        let val = match body.object(&["revision_id"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let revision = val.get("revision_id").and_then(Value::as_str).unwrap_or("");
        let mut restored = None;
        let outcome = audited_change(&state, "SKILL_ROLLED_BACK", |tx| {
            let mut skill = tx
                .query_row(
                    "SELECT name,version,description,prompt FROM studio_skill_revisions WHERE revision_id=?1 AND skill_id=?2",
                    params![revision, id.as_str()],
                    |r| {
                        Ok(SkillRegistryEntry {
                            id: id.clone(),
                            name: r.get(0)?,
                            version: r.get(1)?,
                            description: r.get(2)?,
                            prompt: r.get(3)?,
                        })
                    },
                )
                .optional()?
                .ok_or(Refused::NotFound("Skill revision not found"))?;
            if let Some(current) = state.skills.read().get(&id).cloned() {
                tx.execute(
                    "INSERT INTO studio_skill_revisions(revision_id,skill_id,name,version,description,prompt,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![uuid::Uuid::new_v4().to_string(), id, current.name, current.version, current.description, current.prompt, chrono::Utc::now().timestamp() as f64],
                )?;
                skill.version = format!("{}-rollback", skill.version);
            }
            upsert_skill(tx, &skill)?;
            restored = Some(skill);
            Ok(json!({"skill_id":id,"revision_id":revision,"tenant":auth.tenant}))
        });
        return Ok(match outcome {
            Ok(()) => {
                if let Some(skill) = &restored {
                    state.skills.write().insert(id.clone(), skill.clone());
                }
                json_response(StatusCode::OK, json!({"ok":true,"skill":restored}))
            }
            Err(refused) => json_response(
                refused.status(),
                json!({"ok":false,"error":refused.message()}),
            ),
        });
    }

    if path == "/api/skills" && matches!(method, Method::POST | Method::PUT)
        || path.starts_with("/api/skills/") && matches!(method, Method::PUT | Method::DELETE)
    {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id_from_path = decoded_path_segment(&path, "/api/skills/", "");
        if method == Method::DELETE {
            let outcome = audited_change(&state, "SKILL_DELETED", |tx| {
                tx.execute(
                    "DELETE FROM studio_skills WHERE id=?1",
                    [id_from_path.as_str()],
                )?;
                Ok(json!({"id":id_from_path,"tenant":auth.tenant}))
            });
            return Ok(match outcome {
                Ok(()) => {
                    state.skills.write().remove(&id_from_path);
                    json_response(StatusCode::OK, json!({"ok":true,"id":id_from_path}))
                }
                Err(refused) => refused_reply(refused),
            });
        }
        let val = match body.object(&["id", "name", "version", "description", "prompt"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let id = if id_from_path.is_empty() {
            val.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            id_from_path
        };
        if id.is_empty() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"Skill id is required"}),
            ));
        }
        let mut skill = SkillRegistryEntry {
            id: id.clone(),
            name: val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .into(),
            version: val
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("v1")
                .into(),
            description: val
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            prompt: val
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
        };
        let outcome = audited_change(&state, "SKILL_SAVED", |tx| {
            if let Some(old) = state.skills.read().get(&id) {
                tx.execute("INSERT INTO studio_skill_revisions(revision_id,skill_id,name,version,description,prompt,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![uuid::Uuid::new_v4().to_string(),id,old.name,old.version,old.description,old.prompt,chrono::Utc::now().timestamp() as f64])?;
                if val.get("version").is_none() {
                    skill.version = format!("{}+1", old.version);
                }
            }
            upsert_skill(tx, &skill)?;
            Ok(json!({"id":id,"tenant":auth.tenant}))
        });
        return Ok(match outcome {
            Ok(()) => {
                state.skills.write().insert(id.clone(), skill.clone());
                json_response(StatusCode::OK, json!({"ok":true,"skill":skill}))
            }
            Err(refused) => refused_reply(refused),
        });
    }
    if path.starts_with("/api/skills/") && path.ends_with("/revisions") && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/skills/", "/revisions");
        let revisions = get_db_conn(&state).map(|conn| {
            query_rows(&conn, "SELECT revision_id,version,prompt,created_at FROM studio_skill_revisions WHERE skill_id=?1 ORDER BY created_at DESC", [id.as_str()], |r|Ok(json!({"revision_id":r.get::<_,String>(0)?,"version":r.get::<_,String>(1)?,"prompt":r.get::<_,String>(2)?,"created_at":r.get::<_,f64>(3)?})))
        });
        let Some(Ok(revisions)) = revisions else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"revisions":revisions}),
        ));
    }
    if path == "/api/skills/commit" && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required."}),
            ));
        }

        let val = match body.object(&["id", "content"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let id = val.get("id").and_then(Value::as_str).unwrap_or("");
        let content = val.get("content").and_then(Value::as_str).unwrap_or("");

        if id.is_empty() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Missing skill id"}),
            ));
        }

        let mut committed = None;
        let outcome = audited_change(&state, "SKILL_PROMPT_COMMIT_REQUESTED", |tx| {
            let found = state.skills.read().get(id).cloned();
            let mut skill = found.ok_or(Refused::NotFound("Unknown skill id"))?;
            skill.prompt = content.to_string();
            let rev_num: u32 = skill
                .version
                .trim_start_matches('v')
                .split('.')
                .next_back()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            skill.version = format!("v1.0.{}", rev_num.saturating_add(1));
            upsert_skill(tx, &skill)?;
            committed = Some(skill);
            Ok(json!({"skill_id": id, "tenant": auth.tenant, "bytes": content.len()}))
        });
        return Ok(match outcome {
            Ok(()) => {
                if let Some(skill) = committed {
                    state.skills.write().insert(id.to_string(), skill);
                }
                json_response(
                    StatusCode::OK,
                    json!({"ok": true, "id": id, "action": "committed"}),
                )
            }
            Err(refused) => refused_reply(refused),
        });
    }

    if path == "/api/audit" && method == Method::GET {
        if !may_read_audit(&auth) {
            return Ok(forbidden(
                "A system administrator or auditor key is required",
            ));
        }
        // A system administrator reads every entry; an auditor the entries of its own tenant.
        // Either gets the verification of the whole chain.
        let tenant = (!is_system_admin(&auth)).then(|| auth.tenant.clone());
        let (verification, checked_at) = audit_chain_check(&state);
        // The verification is not the caller's query: its deadline for reading starts now.
        if READ_UNTIL.get().is_some() {
            READ_UNTIL.set(Some(Instant::now() + state.limits.read_deadline));
        }
        let entries = get_db_conn(&state).and_then(|conn| {
            let mut statement = conn
                .prepare("SELECT sequence, timestamp, event_type, prev_hash, entry_hash, payload_json FROM (SELECT sequence, timestamp, event_type, prev_hash, entry_hash, payload_json FROM audit_merkle_chain WHERE ?1 IS NULL OR json_extract(payload_json, '$.tenant') = ?1 ORDER BY sequence DESC LIMIT 100) ORDER BY sequence ASC")
                .ok()?;
            let rows = statement
                .query_map([tenant], |row| {
                    let raw_payload: String = row.get(5)?;
                    let parsed: Value = serde_json::from_str(&raw_payload).unwrap_or(Value::Null);
                    Ok(AuditEntry {
                        sequence: row.get(0)?,
                        timestamp: row.get(1)?,
                        event_type: row.get(2)?,
                        prev_hash: row.get(3)?,
                        entry_hash: row.get(4)?,
                        details: parsed,
                    })
                })
                .ok()?;
            rows.collect::<Result<Vec<_>, _>>().ok()
        });
        let Some(chain) = entries else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Database unavailable"}),
            ));
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "chain": chain, "integrity_valid": verification.is_ok(), "integrity_error": verification.err(), "integrity_checked_at": checked_at}),
        ));
    }

    if path == "/api/tenants/quotas" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let quotas_map: std::collections::BTreeMap<String, usize> =
            state.tenant_quotas.read().clone().into_iter().collect();
        let default_limit = state.settings.default_rate_limit;

        let limiter = state.rate_limiter.read();
        let mut quotas = Vec::new();
        for (tenant, limit) in &quotas_map {
            let active_reqs = limiter.requests.get(tenant).map(|v| v.len()).unwrap_or(0);
            quotas.push(json!({
                "tenant": tenant,
                "req_per_min": limit,
                "current_usage_last_minute": active_reqs,
                "is_custom": true
            }));
        }

        // Include calling tenant or default if not in custom quotas
        if !quotas_map.contains_key(&auth.tenant) {
            let active_reqs = limiter
                .requests
                .get(&auth.tenant)
                .map(|v| v.len())
                .unwrap_or(0);
            quotas.push(json!({
                "tenant": auth.tenant,
                "req_per_min": default_limit,
                "current_usage_last_minute": active_reqs,
                "is_custom": false
            }));
        }

        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "default_limit_per_min": default_limit,
                "quotas": quotas
            }),
        ));
    }

    if path == "/api/tenants/quotas" && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required."}),
            ));
        }

        let val = match body.object(&["tenant", "req_per_min"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let tenant = match val.get("tenant").and_then(Value::as_str) {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Missing 'tenant' parameter"}),
                ))
            }
        };

        let req_per_min = match val.get("req_per_min").and_then(Value::as_u64) {
            Some(l) if l > 0 && l <= 1_000_000 => l as usize,
            _ => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid 'req_per_min' (must be between 1 and 1,000,000)"}),
                ))
            }
        };

        // Persist before exposing the updated in-memory quota.
        let outcome = audited_change(&state, "TENANT_QUOTA_CHANGE_REQUESTED", |tx| {
            tx.execute(
                "INSERT INTO tenant_quotas (tenant, req_per_min, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(tenant) DO UPDATE SET req_per_min = ?2, updated_at = ?3",
                params![tenant, req_per_min as i64, chrono::Utc::now().timestamp() as f64],
            )?;
            Ok(
                json!({"configured_by": auth.key_prefix, "target_tenant": tenant, "new_req_per_min": req_per_min}),
            )
        });
        if let Err(refused) = outcome {
            return Ok(refused_reply(refused));
        }

        // Update in-memory state
        {
            let mut q = state.tenant_quotas.write();
            q.insert(tenant.clone(), req_per_min);
        }

        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "tenant": tenant,
                "req_per_min": req_per_min,
                "message": format!("Configured rate limit for tenant '{}' to {} req/min", tenant, req_per_min)
            }),
        ));
    }

    if path == "/api/auth/keys" && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required."}),
            ));
        }

        let val = match body.object(&["name", "role", "tenant"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let name = val.get("name").and_then(Value::as_str).unwrap_or("api_key");
        let role_str = val
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("developer");
        if !matches!(
            role_str.to_ascii_lowercase().as_str(),
            "developer" | "auditor"
        ) {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Role must be 'developer' or 'auditor'; system administrator access is configured separately"}),
            ));
        }
        let assigned_role = UserRole::from_str(role_str);
        // Never the administrator's tenant: a key of it would share the administrator's rate
        // limits and, for an auditor, read its audit entries.
        let Some(tenant) = val
            .get("tenant")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tenant| !tenant.is_empty() && *tenant != "default")
            .map(str::to_string)
        else {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "'tenant' is required and must not be 'default', the system administrator's tenant"}),
            ));
        };
        let new_key = format!("ish_live_{}_{}", role_str, uuid::Uuid::new_v4().simple());

        let mut hasher = Sha256::new();
        hasher.update(new_key.as_bytes());
        let hash = hex::encode(hasher.finalize());

        let outcome = audited_change(&state, "API_KEY_ISSUE_REQUESTED", |tx| {
            tx.execute(
                "INSERT INTO issued_api_keys (key_hash,tenant,role,name,created_at) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(key_hash) DO UPDATE SET tenant=?2,role=?3,name=?4",
                params![hash, tenant, role_str, name, chrono::Utc::now().timestamp() as f64],
            )?;
            Ok(
                json!({"name": name, "tenant": tenant, "role": role_str, "key_hash_prefix": &hash[..12]}),
            )
        });
        if let Err(refused) = outcome {
            return Ok(refused_reply(refused));
        }
        state
            .api_keys
            .write()
            .insert(hash.clone(), (tenant.clone(), assigned_role));

        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "name": name, "role": role_str, "key": new_key}),
        ));
    }

    if path == "/api/traces" && method == Method::GET {
        if !may_read_traces(&auth) {
            return Ok(forbidden(
                "A system administrator or auditor key is required",
            ));
        }
        let scope = trace_scope(&auth);
        if let Some(conn) = get_db_conn(&state) {
            let query = uri_query.as_str();
            let params = parse_query(query);
            let limit = params
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(50)
                .clamp(1, 500);
            let offset = params
                .get("offset")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let cursor = params.get("cursor").cloned().unwrap_or_default();
            let search = params.get("search").cloned().unwrap_or_default();
            let agent = params.get("agent_name").cloned().unwrap_or_default();
            let status = params.get("status").cloned().unwrap_or_default();
            let start_after = params
                .get("start_after")
                .and_then(|v| v.parse::<f64>().ok());
            let start_before = params
                .get("start_before")
                .and_then(|v| v.parse::<f64>().ok());
            let duration = params
                .get("min_duration_ms")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
            let tokens = params
                .get("min_tokens")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let sort = match params.get("sort").map(String::as_str) {
                Some("duration") => "duration",
                Some("tokens") => "tokens",
                _ => "start_time",
            };
            let where_sql = trace_list_filter(scope.is_some());
            let Ok(total) = conn.query_row(
                &format!("SELECT COUNT(*) FROM traces WHERE {where_sql}"),
                params![
                    search,
                    agent,
                    status,
                    start_after,
                    start_before,
                    duration,
                    tokens,
                    scope
                ],
                |r| r.get::<_, i64>(0),
            ) else {
                return Ok(unreadable());
            };
            let order = match sort { "duration"=>"(COALESCE(end_time-start_time,0)) DESC", "tokens"=>"(SELECT COALESCE(SUM(MIN(MAX(CAST(COALESCE(tokens,json_extract(CASE WHEN json_valid(output_json) THEN output_json END,'$.usage.total_tokens'),json_extract(CASE WHEN json_valid(output_json) THEN output_json END,'$.total_tokens'),0) AS INTEGER),0),1000000000)),0) FROM spans s WHERE s.trace_id=traces.trace_id) DESC", _=>"start_time DESC" };
            let mut stmt = match conn.prepare(&format!("SELECT trace_id, agent_name, substr(input_prompt,1,{TRACE_LIST_PROMPT_CHARS}), start_time, end_time, status, (SELECT COUNT(*) FROM spans s WHERE s.trace_id=traces.trace_id), COALESCE((SELECT SUM(MIN(MAX(CAST(COALESCE(tokens,json_extract(CASE WHEN json_valid(output_json) THEN output_json END,'$.usage.total_tokens'),json_extract(CASE WHEN json_valid(output_json) THEN output_json END,'$.total_tokens'),0) AS INTEGER),0),1000000000)) FROM spans s WHERE s.trace_id=traces.trace_id),0), (SELECT substr(output,1,{TRACE_PREVIEW_CHARS}) FROM spans s WHERE s.trace_id=traces.trace_id ORDER BY duration_ms DESC LIMIT 1), (SELECT COUNT(*) FROM spans s WHERE s.trace_id=traces.trace_id AND lower(COALESCE(entity_type,''))='model'), (SELECT COUNT(*) FROM spans s WHERE s.trace_id=traces.trace_id AND lower(COALESCE(entity_type,''))='tool'), COALESCE((SELECT SUM({cost}) FROM spans s WHERE s.trace_id=traces.trace_id),0) FROM traces WHERE {where_sql} AND (?9='' OR start_time < (SELECT start_time FROM traces WHERE trace_id=?9 AND (?8 IS NULL OR tenant=?8))) ORDER BY {order} LIMIT ?10 OFFSET ?11", cost = span_cost!())) {
                Ok(stmt) => stmt,
                Err(_) => return Ok(unreadable()),
            };
            let rows = match stmt.query_map(params![search,agent,status,start_after,start_before,duration,tokens,scope,cursor,limit as i64,offset as i64], |row| {
                Ok(json!({
                    "trace_id": row.get::<_, String>(0)?,
                    "agent_name": row.get::<_, Option<String>>(1)?,
                    "input_prompt": row.get::<_, Option<String>>(2)?,
                    "start_time": row.get::<_, Option<f64>>(3)?,
                    "end_time": row.get::<_, Option<f64>>(4)?,
                    "status": row.get::<_, Option<String>>(5)?, "span_count":row.get::<_,i64>(6)?, "total_tokens":row.get::<_,i64>(7)?, "root_output_preview":row.get::<_,Option<String>>(8)?, "model_call_count":row.get::<_,i64>(9)?, "tool_call_count":row.get::<_,i64>(10)?, "estimated_cost_usd":row.get::<_,f64>(11)?, "duration_ms": row.get::<_,Option<f64>>(4)?.zip(row.get::<_,Option<f64>>(3)?).map(|(e,s)|(e-s)*1000.0)
                }))
            }) {
                Ok(rows) => rows,
                Err(_) => return Ok(unreadable()),
            };
            let Ok(traces) = rows.collect::<Result<Vec<_>, _>>() else {
                return Ok(unreadable());
            };
            let agents = conn
                .prepare(&format!("SELECT DISTINCT agent_name FROM traces WHERE agent_name IS NOT NULL AND agent_name<>'' AND {} ORDER BY agent_name LIMIT {MAX_LISTED_AGENTS}", if scope.is_some() { "tenant=?1" } else { "?1 IS NULL" }))
                .and_then(|mut statement| {
                    statement
                        .query_map([&scope], |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()
                });
            let Ok(agents) = agents else {
                return Ok(unreadable());
            };
            return Ok(json_response(
                StatusCode::OK,
                json!({"ok": true, "traces": traces, "agents":agents, "total_count":total, "limit":limit, "offset":offset}),
            ));
        }
        return Ok(unreadable());
    }

    if path.starts_with("/api/traces/") && path.ends_with("/scores") && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let trace_id = decoded_path_segment(&path, "/api/traces/", "/scores");
        let val = match body.object(&["name", "value", "comment", "source"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let name = val.get("name").and_then(Value::as_str).unwrap_or("");
        let score_value = val.get("value");
        let score = score_value.and_then(Value::as_f64).or_else(|| {
            score_value
                .and_then(Value::as_bool)
                .map(|value| if value { 1.0 } else { 0.0 })
        });
        if name.is_empty()
            || score.is_none()
            || !score_value.is_some_and(|value| value.is_number() || value.is_boolean())
        {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"name and numeric or boolean value are required"}),
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let comment = val.get("comment").and_then(Value::as_str).unwrap_or("");
        let source = match val.get("source") {
            None | Some(Value::Null) => None,
            Some(Value::String(source)) => Some(source.as_str()),
            Some(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":"source must be a string"}),
                ));
            }
        };
        let value_json =
            serde_json::to_string(score_value.unwrap()).unwrap_or_else(|_| "null".into());
        let outcome = audited_change(&state, "TRACE_SCORED", |tx| {
            let exists = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM traces WHERE trace_id=?1)",
                [trace_id.as_str()],
                |r| r.get::<_, bool>(0),
            )?;
            if !exists {
                return Err(Refused::NotFound("Trace not found"));
            }
            tx.execute("INSERT INTO studio_scores(score_id,trace_id,name,value,value_json,comment,created_at,source) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",params![id,trace_id,name,score,value_json,comment,chrono::Utc::now().timestamp() as f64,source])?;
            Ok(json!({"trace_id":trace_id,"score":name,"value":score_value,"tenant":auth.tenant}))
        });
        return Ok(match outcome {
            Ok(()) => json_response(StatusCode::CREATED, json!({"ok":true,"score_id":id})),
            Err(refused) => refused_reply(refused),
        });
    }
    if path.starts_with("/api/traces/") && path.ends_with("/scores") && method == Method::GET {
        if !may_read_traces(&auth) {
            return Ok(forbidden(
                "A system administrator or auditor key is required",
            ));
        }
        let trace_id = decoded_path_segment(&path, "/api/traces/", "/scores");
        let scope = trace_scope(&auth);
        let Some(conn) = get_db_conn(&state) else {
            return Ok(unreadable());
        };
        // an auditor reads the scores of its own tenant's traces only
        if scope.is_some() {
            match trace_in_scope(&conn, &trace_id, scope.as_deref()) {
                Ok(true) => {}
                Ok(false) => {
                    return Ok(json_response(
                        StatusCode::NOT_FOUND,
                        json!({"ok": false, "error": format!("Trace {} not found", trace_id)}),
                    ));
                }
                Err(_) => return Ok(unreadable()),
            }
        }
        let scores = conn.prepare(TRACE_SCORES_SQL).and_then(|mut statement| {
            statement
                .query_map([trace_id.as_str()], trace_score)?
                .collect::<Result<Vec<Value>, _>>()
        });
        let Ok(scores) = scores else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"scores":scores}),
        ));
    }
    if path.starts_with("/api/traces/") && method == Method::GET {
        if !may_read_traces(&auth) {
            return Ok(forbidden(
                "A system administrator or auditor key is required",
            ));
        }
        let trace_id = decoded_path_segment(&path, "/api/traces/", "");
        let scope = trace_scope(&auth);
        if let Some(conn) = get_db_conn(&state) {
            let t_res = conn.query_row(
                "SELECT trace_id, agent_name, input_prompt, start_time, end_time, status FROM traces WHERE trace_id = ?1 AND (?2 IS NULL OR tenant = ?2)",
                params![trace_id.as_str(), scope],
                |row| {
                    Ok(json!({
                        "trace_id": row.get::<_, String>(0)?,
                        "agent_name": row.get::<_, Option<String>>(1)?,
                        "input_prompt": row.get::<_, Option<String>>(2)?,
                        "start_time": row.get::<_, Option<f64>>(3)?,
                        "end_time": row.get::<_, Option<f64>>(4)?,
                        "status": row.get::<_, Option<String>>(5)?
                    }))
                },
            );

            if let Ok(mut trace_obj) = t_res {
                let mut span_stmt = match conn.prepare(&format!("SELECT span_id, trace_id, parent_id, name, entity_type, input, output, output_json, duration_ms, tokens, start_time FROM spans WHERE trace_id = ? ORDER BY span_id ASC LIMIT {}", MAX_TRACE_SPANS + 1)) {
                    Ok(stmt) => stmt,
                    Err(_) => return Ok(unreadable()),
                };
                let span_rows = match span_stmt.query_map([trace_id.as_str()], |row| {
                    Ok(json!({
                        "span_id": row.get::<_, Option<String>>(0)?,
                        "trace_id": row.get::<_, Option<String>>(1)?,
                        "parent_id": row.get::<_, Option<String>>(2)?,
                        "name": row.get::<_, Option<String>>(3)?,
                        "entity_type": row.get::<_, Option<String>>(4)?,
                        "input": row.get::<_, Option<String>>(5)?,
                        "output": row.get::<_, Option<String>>(6)?,
                        "output_json": row.get::<_, Option<String>>(7)?,
                        "duration_ms": row.get::<_, Option<f64>>(8)?,
                        "tokens": row.get::<_, Option<i64>>(9)?,
                        "start_time": row.get::<_, Option<f64>>(10)?,
                        "output_parsed": row.get::<_, Option<String>>(7)?.and_then(|v|serde_json::from_str::<Value>(&v).ok())
                    }))
                }) {
                    Ok(rows) => rows,
                    Err(_) => return Ok(unreadable()),
                };

                // Spans are taken until the answer's limit in spans ([`MAX_TRACE_SPANS`], which a
                // trace stored before the limit can exceed) or in bytes; the rest is left out and
                // the answer says so.
                let mut spans = Vec::new();
                let mut bytes = 0_usize;
                let mut truncated = false;
                for sr in span_rows {
                    let Ok(sr) = sr else {
                        return Ok(unreadable());
                    };
                    bytes += ["input", "output", "output_json"]
                        .iter()
                        .filter_map(|member| sr.get(*member).and_then(Value::as_str))
                        .map(str::len)
                        .sum::<usize>();
                    if spans.len() == MAX_TRACE_SPANS
                        || (!spans.is_empty() && bytes > state.limits.max_trace_read_bytes)
                    {
                        truncated = true;
                        break;
                    }
                    spans.push(sr);
                }
                trace_obj["spans"] = json!(spans);
                trace_obj["spans_truncated"] = json!(truncated);
                let trace_start = trace_obj
                    .get("start_time")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                if let Some(list) = trace_obj["spans"].as_array_mut() {
                    for span in list {
                        let offset = span
                            .get("start_time")
                            .and_then(Value::as_f64)
                            .map(|t| (t - trace_start) * 1000.0);
                        span["start_offset_ms"] = json!(offset);
                    }
                }
                trace_obj["span_tree"] = json!(span_tree(
                    trace_obj["spans"].as_array().unwrap_or(&Vec::new())
                ));
                let scores = conn.prepare(TRACE_SCORES_SQL).and_then(|mut s| {
                    s.query_map([trace_id.as_str()], trace_score)?
                        .collect::<Result<Vec<Value>, _>>()
                });
                let Ok(scores) = scores else {
                    return Ok(unreadable());
                };
                trace_obj["scores"] = json!(scores);
                // A run's checkpoint is the server's own state: only the system administrator
                // reads it, whatever trace id a tenant's spans were ingested under.
                let checkpoint = if scope.is_none() {
                    conn.query_row("SELECT revision,sequence,status,state_json,state_sha256,updated_at FROM runner_checkpoints WHERE run_id=?1",[trace_id],|r|Ok(json!({"revision":r.get::<_,i64>(0)?,"sequence":r.get::<_,i64>(1)?,"status":r.get::<_,String>(2)?,"state":r.get::<_,String>(3)?,"state_sha256":r.get::<_,String>(4)?,"updated_at":r.get::<_,f64>(5)?}))).ok()
                } else {
                    None
                };
                trace_obj["checkpoint"] = json!(checkpoint);
                trace_obj["final_output"] = trace_obj["spans"]
                    .as_array()
                    .and_then(|spans| {
                        spans
                            .iter()
                            .find(|span| span.get("parent_id").is_none_or(Value::is_null))
                    })
                    .and_then(|span| span.get("output"))
                    .cloned()
                    .unwrap_or(Value::Null);
                return Ok(json_response(
                    StatusCode::OK,
                    json!({"ok": true, "trace": trace_obj}),
                ));
            } else if !matches!(t_res, Err(rusqlite::Error::QueryReturnedNoRows)) {
                return Ok(unreadable());
            }
        } else {
            return Ok(unreadable());
        }
        return Ok(json_response(
            StatusCode::NOT_FOUND,
            json!({"ok": false, "error": format!("Trace {} not found", trace_id)}),
        ));
    }

    if path == "/api/blackboard" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let bb = state.blackboard.read();
        let needle = parse_query(&uri_query).remove("search").unwrap_or_default();
        let mut sorted: Vec<_> = bb.values().collect();
        sorted.sort_by(|a, b| a.key.cmp(&b.key));
        let entries: Vec<Value> = sorted.into_iter().filter(|entry|needle.is_empty()||entry.key.contains(&needle)||entry.preview.contains(&needle)).map(|e|json!({"key":e.key,"author":e.author,"value":serde_json::from_str::<Value>(&e.preview).unwrap_or(Value::String(e.preview.clone())),"preview":e.preview,"revision":e.revision,"timestamp":e.timestamp})).collect();
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "entries": entries}),
        ));
    }

    if path == "/api/blackboard" && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required."}),
            ));
        }

        let val = match body.object(&["key", "value", "author", "expected_rev"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let key = val.get("key").and_then(Value::as_str).unwrap_or("");
        let author = val
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or("studio");
        let preview = val.get("value").map(|v| v.to_string()).unwrap_or_default();

        if key.is_empty() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Missing key"}),
            ));
        }

        // Writes run one at a time (the database write thread), so what is read here still
        // holds when it is changed below; no lock is held across the database work, as
        // `/api/chat` reads the blackboard on an async worker.
        let current = state.blackboard.read().get(key).map(|e| e.revision);
        if let Some(expected) = val.get("expected_rev").and_then(Value::as_u64) {
            let current = current.unwrap_or(0);
            if current != expected {
                return Ok(json_response(
                    StatusCode::CONFLICT,
                    json!({"ok":false,"error":"Revision conflict","current_rev":current}),
                ));
            }
        }
        let rev = current.map_or(1, |revision| revision + 1);
        let now = chrono::Utc::now().timestamp() as f64;
        let entry = BlackboardEntry {
            key: key.to_string(),
            author: author.to_string(),
            preview,
            revision: rev,
            timestamp: now,
        };
        let outcome = audited_change(&state, "BLACKBOARD_WRITE_REQUESTED", |tx| {
            tx.execute("INSERT INTO studio_blackboard (key,author,preview,revision,timestamp) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(key) DO UPDATE SET author=excluded.author,preview=excluded.preview,revision=excluded.revision,timestamp=excluded.timestamp WHERE excluded.revision > studio_blackboard.revision", params![entry.key, entry.author, entry.preview, entry.revision as i64, entry.timestamp])?;
            Ok(json!({"key": key, "author": author, "rev": rev, "tenant": auth.tenant}))
        });
        if let Err(refused) = outcome {
            return Ok(refused_reply(refused));
        }
        state.blackboard.write().insert(key.to_string(), entry);

        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "key": key, "revision": rev}),
        ));
    }

    if path == "/api/blackboard" && method == Method::DELETE {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let key = parse_query(&uri_query).remove("key").unwrap_or_default();
        if key.is_empty() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"key query parameter is required"}),
            ));
        }
        let outcome = audited_change(&state, "BLACKBOARD_DELETED", |tx| {
            tx.execute("DELETE FROM studio_blackboard WHERE key=?1", [&key])?;
            Ok(json!({"key":key,"tenant":auth.tenant}))
        });
        if let Err(refused) = outcome {
            return Ok(refused_reply(refused));
        }
        state.blackboard.write().remove(&key);
        return Ok(json_response(StatusCode::OK, json!({"ok":true,"key":key})));
    }

    if path == "/api/policy/test-mask" && method == Method::POST {
        let val = match body.object(&["text", "patterns"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        // the route masks with the server's own rules and takes none of the caller's
        let asked_patterns = val
            .get("patterns")
            .is_some_and(|patterns| !patterns.is_null() && *patterns != json!([]));
        if asked_patterns {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"`patterns` is not supported: the text is masked with the server's own rules"}),
            ));
        }
        let text = val.get("text").and_then(Value::as_str).unwrap_or("");
        let masker = ish_data_plane::SecretMasker::new(Vec::new());
        let masked = masker.mask(text);
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "masked": masked,
                "has_secret": masked != text
            }),
        ));
    }

    if path == "/api/blobs" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let handle = parse_query(&uri_query).remove("handle").unwrap_or_default();
        if !(handle.starts_with("$DATA:") || handle.starts_with("$BLOB:")) {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"A $DATA: or $BLOB: handle is required"}),
            ));
        }
        let mut blob_dirs = Vec::new();
        if let Some(directory) = &state.settings.blob_dir {
            blob_dirs.push(directory.clone());
        }
        blob_dirs.push(state.workspace.join(".ish").join("blobs"));
        // last the user's own store (no directory named), under the home the platform names
        for directory in blob_dirs.into_iter().map(Some).chain([None]) {
            let folder = ish_data_plane::BlobTable::folder_of(directory.as_deref());
            if let Some((blobs, bytes)) = find_blob(&state, folder, &handle) {
                let text = String::from_utf8(bytes.clone()).ok();
                let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).into_owned();
                let metadata = blobs.metadata(&handle);
                return Ok(json_response(
                    StatusCode::OK,
                    json!({"ok":true,"handle":handle,"content":text,"preview":preview,"size_bytes":bytes.len(),"mime_type":metadata.map(|value|value.mime_type)}),
                ));
            }
        }
        return Ok(json_response(
            StatusCode::NOT_FOUND,
            json!({"ok":false,"error":"Blob handle was not found in the configured stores"}),
        ));
    }
    if path == "/api/workflows" && method == Method::GET
        || path.starts_with("/api/workflows/") && method == Method::GET
    {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let workflow = decoded_path_segment(&path, "/api/workflows/", "");
        let Some(conn) = get_db_conn(&state) else {
            return Ok(unreadable());
        };
        let steps = run_log_rows(&conn, "step_snapshots", "SELECT s.snapshot_id,s.workflow_id,s.step_name,s.step_key,s.status,s.input_payload,s.output_payload,s.error,s.duration_ms,s.created_at,(SELECT COUNT(*) FROM step_snapshots prior WHERE prior.workflow_id=s.workflow_id AND prior.step_name=s.step_name AND COALESCE(prior.step_key,'')=COALESCE(s.step_key,'') AND substr(prior.snapshot_id,1,20)<>'memoized_replay_hit_' AND prior.created_at<=s.created_at),substr(s.snapshot_id,1,20)='memoized_replay_hit_' FROM step_snapshots s WHERE (?1='' OR s.workflow_id=?1) ORDER BY s.created_at DESC", [workflow.as_str()], |r| {
                        Ok(json!({
                            "snapshot_id":r.get::<_,String>(0)?,
                            "workflow_id":r.get::<_,Option<String>>(1)?,
                            "step_name":r.get::<_,Option<String>>(2)?,
                            "step_key":r.get::<_,Option<String>>(3)?,
                            "status":r.get::<_,Option<String>>(4)?,
                            "input":r.get::<_,Option<String>>(5)?,
                            "output":r.get::<_,Option<String>>(6)?,
                            "error":r.get::<_,Option<String>>(7)?,
                            "duration_ms":r.get::<_,Option<f64>>(8)?,
                            "created_at":r.get::<_,Option<f64>>(9)?,
                            "attempt":r.get::<_,i64>(10)?,
                            "memoized_replay_hit":r.get::<_,bool>(11)?,
                        }))
});
        let claims = run_log_rows(&conn, "workflow_step_claims", "SELECT workflow_id,step_name,step_key,input_payload,status,output_payload,error,updated_at FROM workflow_step_claims WHERE (?1='' OR workflow_id=?1) ORDER BY updated_at DESC", [workflow.as_str()], |r|Ok(json!({"workflow_id":r.get::<_,String>(0)?,"step_name":r.get::<_,String>(1)?,"step_key":r.get::<_,String>(2)?,"input":r.get::<_,String>(3)?,"status":r.get::<_,String>(4)?,"output":r.get::<_,Option<String>>(5)?,"error":r.get::<_,Option<String>>(6)?,"updated_at":r.get::<_,f64>(7)?})));
        let (Ok((rows, more_steps)), Ok((claims, more_claims))) = (steps, claims) else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"workflows":rows,"steps":rows,"claims":claims,"truncated":more_steps||more_claims}),
        ));
    }
    if (path == "/api/checkpoints" || path.starts_with("/api/checkpoints/"))
        && method == Method::GET
    {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let run_id = decoded_path_segment(&path, "/api/checkpoints/", "");
        let listed = get_db_conn(&state).map(|conn| {
            run_log_rows(&conn, "runner_checkpoints", "SELECT run_id,revision,sequence,status,state_json,state_sha256,updated_at FROM runner_checkpoints WHERE (?1='' OR run_id=?1) ORDER BY updated_at DESC", [run_id], |r|Ok(json!({"run_id":r.get::<_,String>(0)?,"revision":r.get::<_,i64>(1)?,"sequence":r.get::<_,i64>(2)?,"status":r.get::<_,String>(3)?,"state":r.get::<_,String>(4)?,"state_sha256":r.get::<_,String>(5)? ,"updated_at":r.get::<_,f64>(6)?})))
        });
        let Some(Ok((rows, truncated))) = listed else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"checkpoints":rows,"truncated":truncated}),
        ));
    }
    if path == "/api/side-effects" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let listed = get_db_conn(&state).map(|conn| {
            run_log_rows(&conn, "side_effect_intents", "SELECT intent_id,step_id,idempotency_key,tool_name,arguments_json,capability_tier,status,created_at,updated_at,result_json,error_message FROM side_effect_intents ORDER BY created_at DESC", [], |r|Ok(json!({"intent_id":r.get::<_,String>(0)?,"step_id":r.get::<_,Option<String>>(1)?,"idempotency_key":r.get::<_,Option<String>>(2)?,"tool_name":r.get::<_,Option<String>>(3)?,"arguments":r.get::<_,Option<String>>(4)?,"capability_tier":r.get::<_,Option<String>>(5)?,"status":r.get::<_,Option<String>>(6)?,"created_at":r.get::<_,Option<f64>>(7)?,"updated_at":r.get::<_,Option<f64>>(8)?,"result":r.get::<_,Option<String>>(9)?,"error":r.get::<_,Option<String>>(10)?})))
        });
        let Some(Ok((rows, truncated))) = listed else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"intents":rows,"truncated":truncated}),
        ));
    }
    if path.starts_with("/api/side-effects/")
        && path.ends_with("/reconcile")
        && method == Method::POST
    {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/side-effects/", "/reconcile");
        let val = match body.object(&["status"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let status = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("reconciled");
        let outcome = audited_change(&state, "SIDE_EFFECT_RECONCILED", |tx| {
            let unresolved =
                Refused::Conflict("No side effect awaits reconciliation under this id");
            if !has_table(tx, "side_effect_intents")? {
                return Err(unresolved);
            }
            let changed = tx.execute(
                "UPDATE side_effect_intents SET status=?1,updated_at=?2 WHERE intent_id=?3 AND status IN ('manual_reconciliation_required','uncertain')",
                params![status, chrono::Utc::now().timestamp() as f64, id],
            )?;
            if changed != 1 {
                return Err(unresolved);
            }
            Ok(json!({"intent_id":id,"status":status,"tenant":auth.tenant}))
        });
        return Ok(match outcome {
            Ok(()) => json_response(
                StatusCode::OK,
                json!({"ok":true,"intent_id":id,"status":status}),
            ),
            Err(refused) => json_response(
                refused.status(),
                json!({"ok":false,"intent_id":id,"status":status,"error":refused.message()}),
            ),
        });
    }
    if path == "/api/evaluations" && method == Method::GET
        || path.starts_with("/api/evaluations/") && method == Method::GET
    {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = path.strip_prefix("/api/evaluations/").unwrap_or("");
        let Some(conn) = get_db_conn(&state) else {
            return Ok(unreadable());
        };
        let runs = run_log_rows(&conn, "evaluation_runs", "SELECT run_id,artifact_json,total,passed,failed,input_sha256,report_sha256,created_at FROM evaluation_runs WHERE (?1='' OR run_id=?1) ORDER BY created_at DESC", [id], |r|Ok(json!({"run_id":r.get::<_,String>(0)?,"artifact":r.get::<_,String>(1)?,"total":r.get::<_,i64>(2)?,"passed":r.get::<_,i64>(3)?,"failed":r.get::<_,i64>(4)?,"input_sha256":r.get::<_,String>(5)?,"report_sha256":r.get::<_,String>(6)?,"created_at":r.get::<_,f64>(7)?})));
        let agent_metrics = query_rows(&conn, concat!("WITH per_trace AS (SELECT t.trace_id,COALESCE(t.agent_name,'unknown') agent,MIN(MAX(COALESCE(t.end_time-t.start_time,0)*1000,0),1e15) latency,COALESCE(SUM(MIN(MAX(CAST(COALESCE(s.tokens,CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(CASE WHEN json_valid(s.output_json) THEN s.output_json END,'$.total_tokens') AS INTEGER),0) AS INTEGER),0),1000000000)),0) tokens,COALESCE(SUM(", span_cost!(), "),0) cost FROM traces t LEFT JOIN spans s USING(trace_id) GROUP BY t.trace_id), ranked AS (SELECT *,ROW_NUMBER() OVER(PARTITION BY agent ORDER BY latency) rn,COUNT(*) OVER(PARTITION BY agent) n FROM per_trace) SELECT agent,COUNT(*),AVG(latency),MIN(CASE WHEN rn>=MAX(1,CAST(n*0.50 AS INTEGER)) THEN latency END),MIN(CASE WHEN rn>=MAX(1,CAST(n*0.95 AS INTEGER)) THEN latency END),AVG(tokens),AVG(cost) FROM ranked GROUP BY agent ORDER BY COUNT(*) DESC"), [], |r|Ok(json!({"agent_name":r.get::<_,String>(0)?,"traces":r.get::<_,i64>(1)?,"mean_latency_ms":r.get::<_,f64>(2)?,"p50_latency_ms":r.get::<_,f64>(3)?,"p95_latency_ms":r.get::<_,f64>(4)?,"mean_tokens":r.get::<_,f64>(5)?,"mean_cost_usd":r.get::<_,f64>(6)?})));
        let (Ok((runs, truncated)), Ok(agent_metrics)) = (runs, agent_metrics) else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"runs":runs,"run":runs.first(),"agent_metrics":agent_metrics,"truncated":truncated}),
        ));
    }
    if path == "/api/approvals" && method == Method::GET
        || path.starts_with("/api/approvals/") && method == Method::GET
    {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/approvals/", "");
        let listed = get_db_conn(&state).map(|conn| {
            run_log_rows(&conn, "snapshots", "SELECT s.snapshot_id,s.payload_json,s.updated_at,s.revision,COALESCE(c.status,'pending') FROM snapshots s LEFT JOIN approval_resume_claims c USING(snapshot_id) WHERE (?1='' OR s.snapshot_id=?1) ORDER BY s.updated_at DESC", [id.as_str()], |r|Ok(json!({"snapshot_id":r.get::<_,String>(0)?,"payload":serde_json::from_str::<Value>(&r.get::<_,String>(1)?).unwrap_or(Value::Null),"updated_at":r.get::<_,f64>(2)?,"revision":r.get::<_,i64>(3)?,"status":r.get::<_,String>(4)?})))
        });
        let Some(Ok((rows, truncated))) = listed else {
            return Ok(unreadable());
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"approvals":rows,"approval":rows.first(),"truncated":truncated}),
        ));
    }
    if path.starts_with("/api/approvals/") && path.ends_with("/resolve") && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/approvals/", "/resolve");
        let val = match body.object(&["decision", "note"]) {
            Ok(val) => val,
            Err(refused) => return Ok(*refused),
        };
        let decision = val.get("decision").and_then(Value::as_str).unwrap_or("");
        if !matches!(decision, "approve" | "reject") {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"decision must be approve or reject"}),
            ));
        }
        let outcome = audited_change(&state, "APPROVAL_RESOLVED", |tx| {
            if !has_table(tx, "snapshots")? {
                return Err(Refused::NotFound("Not found"));
            }
            let (raw, revision): (String, i64) = tx
                .query_row(
                    "SELECT payload_json,revision FROM snapshots WHERE snapshot_id=?1",
                    [id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or(Refused::NotFound("Not found"))?;
            let claim: Option<String> = tx
                .query_row(
                    "SELECT status FROM approval_resume_claims WHERE snapshot_id=?1",
                    [id.as_str()],
                    |r| r.get(0),
                )
                .optional()?;
            match claim.as_deref() {
                Some("running") => {
                    return Err(Refused::Conflict("The approved run is being resumed"))
                }
                Some("completed") => {
                    return Err(Refused::Conflict("The approved run was already resumed"))
                }
                // An approval would let it run again before what it did is known.
                Some("uncertain") => {
                    return Err(Refused::Conflict(
                        "The resumed run must be reconciled before it is decided again",
                    ))
                }
                _ => {}
            }
            let now = chrono::Utc::now().timestamp();
            let mut payload: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
            payload["studio_decision"] =
                json!({"decision":decision,"note":val.get("note"),"reviewed_at":now});
            tx.execute(
                "UPDATE snapshots SET payload_json=?1,updated_at=?2,revision=revision+1 WHERE snapshot_id=?3",
                params![payload.to_string(), now as f64, id],
            )?;
            tx.execute(
                "INSERT INTO approval_resume_claims(snapshot_id,snapshot_revision,claim_token,status,updated_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(snapshot_id) DO UPDATE SET snapshot_revision=excluded.snapshot_revision,status=excluded.status,updated_at=excluded.updated_at",
                params![id, revision + 1, uuid::Uuid::new_v4().to_string(), decision, now as f64],
            )?;
            Ok(
                json!({"snapshot_id":id,"decision":decision,"note":val.get("note"),"tenant":auth.tenant}),
            )
        });
        return Ok(match outcome {
            Ok(()) => json_response(
                StatusCode::OK,
                json!({"ok":true,"snapshot_id":id,"decision":decision}),
            ),
            Err(refused) => json_response(
                refused.status(),
                json!({"ok":false,"snapshot_id":id,"decision":decision,"error":refused.message()}),
            ),
        });
    }

    if path == "/api/sandbox" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&state.workspace) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let size = entry.metadata().map(|m| m.len()).ok();
                files.push(json!({
                    "name": name,
                    "is_dir": is_dir,
                    "size": if is_dir { None } else { size }
                }));
            }
        }
        files.sort_by(|a, b| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        });
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "workspace": state.workspace.to_string_lossy(),
                "files": files
            }),
        ));
    }

    Ok(json_response(
        StatusCode::NOT_FOUND,
        json!({"ok": false, "error": format!("Endpoint not found: {}", path)}),
    ))
}

/// The first member of a `/api/chat` request that cannot be read. Such a member is refused: left out, it
/// would lift a budget or change what the run is given.
fn unreadable_chat_member(request: &Value) -> Option<String> {
    type Fits = fn(&Value) -> bool;
    const LIMITS: [(&str, &str, Fits); 2] = [
        ("max_tokens", "a non-negative integer", Value::is_u64),
        ("max_cost_usd", "a non-negative number", |value| {
            value.as_f64().is_some_and(|number| number >= 0.0)
        }),
    ];
    const MEMBERS: [(&str, &str, Fits); 16] = [
        ("message", "a string", Value::is_string),
        ("input", "a string", Value::is_string),
        ("provider", "a string", Value::is_string),
        ("model", "a string", Value::is_string),
        ("system_prompt", "a string", Value::is_string),
        ("session_id", "a string", Value::is_string),
        ("skill_id", "a string", Value::is_string),
        ("base_url", "a string", Value::is_string),
        ("api_key", "a string", Value::is_string),
        ("temperature", "a number", Value::is_number),
        ("max_turns", "a non-negative integer", Value::is_u64),
        ("max_output_tokens", "a non-negative integer", Value::is_u64),
        ("extra_headers", "an object of strings", |value| {
            value
                .as_object()
                .is_some_and(|headers| headers.values().all(Value::is_string))
        }),
        ("attach_blackboard", "a boolean", Value::is_boolean),
        ("workspace_tools", "a boolean", Value::is_boolean),
        ("blackboard_keys", "an array of strings", |value| {
            value
                .as_array()
                .is_some_and(|keys| keys.iter().all(Value::is_string))
        }),
    ];
    let wrong = |object: &Value, at: &str, members: &[(&str, &str, Fits)]| {
        members.iter().find_map(|(name, kind, fits)| {
            let value = object.get(name).filter(|value| !value.is_null())?;
            (!fits(value)).then(|| format!("{at}{name} must be {kind}"))
        })
    };
    let budget = match request.get("budget") {
        None | Some(Value::Null) => None,
        Some(budget @ Value::Object(members)) => {
            if let Some(other) = members
                .keys()
                .find(|name| !LIMITS.iter().any(|(limit, ..)| limit == name))
            {
                return Some(format!("unknown budget member '{other}'"));
            }
            wrong(budget, "budget.", &LIMITS)
        }
        Some(_) => return Some("budget must be an object".into()),
    };
    wrong(request, "", &MEMBERS)
        .or_else(|| wrong(request, "", &LIMITS))
        .or(budget)
}

/// The members of a `/api/chat` request.
const CHAT_MEMBERS: &[&str] = &[
    "message",
    "input",
    "provider",
    "model",
    "api_key",
    "base_url",
    "extra_headers",
    "session_id",
    "system_prompt",
    "skill_id",
    "workspace_tools",
    "attach_blackboard",
    "blackboard_keys",
    "temperature",
    "max_output_tokens",
    "max_turns",
    "max_tokens",
    "max_cost_usd",
    "budget",
];

/// `POST /api/chat`: one run of the Studio chat agent for a system administrator.
async fn chat(
    state: Arc<AppState>,
    auth: AuthIdentity,
    body: RequestBody,
) -> Result<ApiResponse, Infallible> {
    if !is_system_admin(&auth) {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            json!({"ok":false,"error":"System administrator access required"}),
        ));
    }
    let val = match body.coded_members(CHAT_MEMBERS) {
        Ok(members) => Value::Object(members),
        Err(refused) => return Ok(*refused),
    };
    if let Some(error) = unreadable_chat_member(&val) {
        return Ok(model_request_refused(
            StatusCode::BAD_REQUEST,
            UiErrorCode::InvalidRequest,
            "field",
            error,
        ));
    }
    let prompt = val
        .get("message")
        .or_else(|| val.get("input"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if prompt.is_empty() {
        return Ok(json_response(
            StatusCode::BAD_REQUEST,
            json!({"ok":false,"error":"message is required"}),
        ));
    }
    let provider = val
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("mock");
    let model_name = val
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gpt-4o-mini");
    let base_url = request_base_url(&val);
    let api_key = if provider == "mock" {
        None
    } else {
        let own_key = val
            .get("api_key")
            .and_then(Value::as_str)
            .is_some_and(|key| !key.trim().is_empty());
        if !own_key && has_extra_headers(val.get("extra_headers")) {
            return Ok(extra_headers_refused());
        }
        match state.settings.model_key(
            provider,
            val.get("api_key").and_then(Value::as_str),
            base_url,
            may_use_server_key(&auth),
        ) {
            Ok(key) => key,
            Err(refusal) => {
                return Ok(key_refused(&refusal));
            }
        }
    };
    let model: Arc<dyn ish_engine::ModelBackend> = if provider == "mock" {
        Arc::new(ish_models::MockModel::new(vec![]))
    } else {
        let Some(key) = api_key else {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"API key required for selected provider"}),
            ));
        };
        let normalized_provider = match provider {
            "openai" | "openai-compatible" => "openai_chat",
            "anthropic" => "anthropic",
            "gemini" => "gemini",
            _ => "",
        };
        if normalized_provider.is_empty() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"Supported providers: mock, openai-compatible, anthropic, gemini"}),
            ));
        }
        // A header no request can carry is this caller's mistake, not the provider's: refused before a turn.
        if let Err(error) = ish_models::transport::parse_gateway_headers(val.get("extra_headers")) {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":error}),
            ));
        }
        let config = chat_model_config(&val, normalized_provider, model_name, &key);
        match ish_models::model_backend_from_config(&config, None) {
            Ok(backend) => backend,
            Err(error) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":error}),
                ))
            }
        }
    };
    let db = state.db_path.clone();
    let session = val
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let trace = uuid::Uuid::new_v4().to_string();
    // Refused before anything is recorded: no row is left for a trace that never began.
    let skill = match val.get("skill_id").and_then(Value::as_str) {
        Some(id) => match state.skills.read().get(id) {
            Some(skill) => Some(skill.prompt.clone()),
            None => {
                return Ok(json_response(
                    StatusCode::NOT_FOUND,
                    json!({"ok":false,"error":"Selected skill was not found"}),
                ))
            }
        },
        None => None,
    };
    // The run's log is opened and its session recorded on the write thread.
    let opened = {
        let (trace, session) = (trace.clone(), session.clone());
        db_write(&state, move |state| {
            let wal = ish_storage::wal::SqliteWalLogger::new(&db).ok()?;
            let conn = get_db_conn(state)?;
            conn.execute(
                "INSERT OR REPLACE INTO studio_trace_sessions(trace_id,session_id) VALUES(?1,?2)",
                params![trace, session],
            )
            .ok()?;
            Some(wal)
        })
    };
    let wal = match opened.await {
        Ok(Some(wal)) => wal,
        Ok(None) => {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Database unavailable"}),
            ))
        }
        Err(db_threads::Busy) => return Ok(busy_response()),
    };
    let config = ish_engine::RunnerConfig {
        wal_logger: Some(wal),
        agent_name: "studio-chat".into(),
        max_turns: val
            .get("max_turns")
            .and_then(Value::as_u64)
            .unwrap_or(4)
            .clamp(1, 32) as usize,
        max_total_tokens: val
            .get("budget")
            .and_then(|v| v.get("max_tokens"))
            .or_else(|| val.get("max_tokens"))
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        max_cost_usd: val
            .get("budget")
            .and_then(|v| v.get("max_cost_usd"))
            .or_else(|| val.get("max_cost_usd"))
            .and_then(Value::as_f64),
        ..ish_engine::RunnerConfig::default()
    };
    let mut instructions = val
        .get("system_prompt")
        .and_then(Value::as_str)
        .unwrap_or("You are a helpful assistant.")
        .to_owned();
    if let Some(skill) = skill {
        instructions.push_str("\n\n## Selected skill\n");
        instructions.push_str(&skill);
    }
    if val.get("attach_blackboard").and_then(Value::as_bool) == Some(true)
        || val.get("blackboard_keys").is_some()
    {
        let keys: Vec<String> = val
            .get("blackboard_keys")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let bb = state.blackboard.read();
        let context: std::collections::BTreeMap<String, Value> = bb
            .iter()
            .filter(|(key, _)| keys.is_empty() || keys.contains(key))
            .map(|(key, entry)| {
                (
                    key.clone(),
                    serde_json::from_str(&entry.preview)
                        .unwrap_or(Value::String(entry.preview.clone())),
                )
            })
            .collect();
        instructions.push_str("\n\n## Blackboard context\n");
        instructions.push_str(&serde_json::to_string_pretty(&context).unwrap_or_default());
    }
    let mut builder = ish_engine::Agent::builder(model)
        .name("studio-chat")
        .instructions(instructions)
        .config(config);
    if val.get("workspace_tools").and_then(Value::as_bool) == Some(true) {
        let sandbox = ish_caps::os_sandbox::LocalSandbox::new(&state.workspace.to_string_lossy());
        let tools: Vec<Arc<dyn ish_engine::ToolBackend>> = ["read_file", "list_dir", "grep"]
            .into_iter()
            .map(|name| {
                Arc::new(WorkspaceTool {
                    name,
                    sandbox: sandbox.clone(),
                    workspace: state.workspace.clone(),
                }) as Arc<dyn ish_engine::ToolBackend>
            })
            .collect();
        builder = builder.tools(tools);
    }
    let agent = builder.build().map_err(|e| e.to_string());
    let agent = match agent {
        Ok(a) => a,
        Err(e) => {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":e}),
            ))
        }
    };
    let mut events = Vec::new();
    let result = agent
        .runner()
        .run_with_history_streaming_cancellable(
            trace.clone(),
            Some(agent.system_prompt().into()),
            prompt,
            None,
            &mut |event| events.push(event),
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    match result {
        Ok(output) => {
            let body = json!({"ok":true,"session_id":session,"trace_id":trace,"content":output.content,"usage":{"total_tokens":output.total_tokens,"total_cost_usd":output.total_cost_usd},"events":events});
            Ok(json_response(StatusCode::OK, body))
        }
        Err(e) => Ok(json_response(
            StatusCode::BAD_GATEWAY,
            json!({"ok":false,"error":truncate_reflected(&e),"trace_id":trace,"session_id":session}),
        )),
    }
}

/// A running control plane. Dropping the handle stops the server without waiting.
pub struct ServerHandle {
    pub port: u16,
    local_addr: SocketAddr,
    started_at: Instant,
    shutdown_tx: Option<oneshot::Sender<Duration>>,
    finished_rx: Option<std::sync::mpsc::Receiver<bool>>,
    /// Signalled once the live sessions are closed after the listener stopped.
    sessions_closed_rx: Option<std::sync::mpsc::Receiver<()>>,
    is_running: Arc<AtomicBool>,
    warnings: Vec<Warning>,
}

/// Longest the server's stop takes to close its live sessions: the session API's own deadline,
/// then [`SESSION_CALL_WAIT`].
const SESSION_CLOSE_TIMEOUT: Duration =
    ish_engine::http_api::SESSION_CLOSE_DEADLINE.saturating_add(SESSION_CALL_WAIT);
/// Longest the server waits for the connections it ends to be gone.
const ABORT_WAIT: Duration = Duration::from_secs(6);
/// The part of [`SESSION_CLOSE_TIMEOUT`] spent waiting, after the sessions closed, for session
/// calls whose clients have gone.
const SESSION_CALL_WAIT: Duration = Duration::from_secs(5);

impl ServerHandle {
    /// What the start could not do as asked: files that are not readable by their owner only
    /// (`store_not_private`), MCP values an earlier release saved that could not be removed
    /// (`mcp_values_not_erased`), a database without write-ahead logging (`database_not_wal`), API
    /// keys of an earlier version that no longer work (`api_keys_disabled`). Empty when nothing went
    /// wrong.
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Signal the server to stop without waiting; open connections are dropped.
    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(Duration::ZERO);
            self.is_running.store(false, Ordering::SeqCst);
        }
    }

    /// Stop accepting connections, let open connections finish for up to `timeout`, then close
    /// the live sessions (for at most 25 s more) and the session store, and return. Returns true when every connection
    /// drained in time. A handle that was already stopped returns false.
    pub fn shutdown(&mut self, timeout: Duration) -> bool {
        let Some(tx) = self.shutdown_tx.take() else {
            return false;
        };
        let _ = tx.send(timeout);
        let drained = self
            .finished_rx
            .take()
            .and_then(|finished| {
                let wait = timeout.saturating_add(Duration::from_secs(1));
                finished.recv_timeout(wait).ok()
            })
            .unwrap_or(false);
        if let Some(closed) = self.sessions_closed_rx.take() {
            let _ =
                closed.recv_timeout(SESSION_CLOSE_TIMEOUT + ABORT_WAIT + Duration::from_secs(1));
        }
        self.is_running.store(false, Ordering::SeqCst);
        drained
    }

    pub fn is_alive(&self) -> bool {
        self.is_running.load(Ordering::SeqCst)
    }

    /// The address the listener is bound to (the actual port when 0 was requested).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// `http://host:port` for the bound address.
    pub fn url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Time since the server started.
    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }
}

/// Errors from starting the control plane or calling the ISH core.
#[derive(Debug, thiserror::Error)]
pub enum ControlPlaneError {
    /// A start option is missing or invalid.
    #[error("{0}")]
    InvalidArgument(String),
    /// The listener could not bind the requested address.
    #[error("{0}")]
    Bind(String),
    /// The database, audit chain or runtime could not be prepared.
    #[error("{0}")]
    Startup(String),
    /// The core host could not run an operation.
    #[error("{0}")]
    Core(String),
}

/// What the control plane needs from the ISH core. `ish-core` implements it over its C ABI
/// dispatcher (`ish_invoke_json`, `ish_ffi_abi_version`) and passes it to [`start_control_plane`]
/// from its `control_plane.start` operation, so this crate does not depend on ish-core.
pub trait CoreHost: Send + Sync {
    /// Run one ABI operation. `request` is the UTF-8 JSON request object; the result is the
    /// JSON envelope `{"ok":true,"data":...}` or `{"ok":false,"error":...}`.
    fn invoke(&self, operation: &str, request: &[u8]) -> Result<Vec<u8>, ControlPlaneError>;
    /// The encoded C ABI version (major << 16 | minor).
    fn abi_version(&self) -> u32;
}

/// The core host of the standalone `ish-server` binary, which cannot link ish-core (ish-core
/// depends on this crate). It serves the operations the control plane calls (`crypto.info`,
/// `model.decide`) from the same lower-crate functions ish-core's dispatcher uses.
#[derive(Clone, Copy, Debug, Default)]
pub struct StandaloneCoreHost;

impl CoreHost for StandaloneCoreHost {
    fn invoke(&self, operation: &str, request: &[u8]) -> Result<Vec<u8>, ControlPlaneError> {
        let args: Value = serde_json::from_slice(request)
            .map_err(|error| ControlPlaneError::Core(format!("Invalid JSON payload: {error}")))?;
        let result = match operation {
            "crypto.info" => ish_data_plane::crypto::info_from_args(&args),
            "model.decide" => match ish_models::decide_from_args(&args) {
                Ok(data) => Ok(data),
                // coded as ish-core codes it, with what was billed when the reply was
                Err(failure) => {
                    let code = if failure
                        .message
                        .starts_with("Invalid decision questions schema: ")
                    {
                        "invalid_argument"
                    } else {
                        "unclassified_error"
                    };
                    let details = failure
                        .billed
                        .map_or_else(|| json!({}), |billed| json!(billed));
                    let envelope = json!({"ok": false, "error": failure.message,
                        "code": code, "details": details});
                    return Ok(envelope.to_string().into_bytes());
                }
            },
            _ => Err(format!("Unknown operation '{operation}'")),
        };
        let envelope = match result {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(error) => json!({"ok": false, "error": error}),
        };
        Ok(envelope.to_string().into_bytes())
    }

    fn abi_version(&self) -> u32 {
        ish_data_plane::abi::C_ABI_VERSION
    }
}

/// Options for [`start_control_plane`].
#[derive(Clone, Debug)]
pub struct ControlPlaneConfig {
    /// Interface to bind, such as `127.0.0.1`.
    pub host: String,
    /// Port to bind; 0 picks a free port.
    pub port: u16,
    /// SQLite control-state database (created when missing).
    pub database_path: PathBuf,
    /// Workspace the chat tools and skill discovery read.
    pub workspace: PathBuf,
    /// Optional static UI directory served at `/`.
    pub ui_dir: Option<PathBuf>,
    /// Admin API key (at least 32 non-whitespace characters).
    pub admin_api_key: String,
    /// CORS, rate limits, blob directory and provider keys (environment fallbacks per field).
    pub settings: ControlPlaneSettings,
}

/// Start the control plane on a Rust-owned thread and runtime and return its handle.
pub fn start_control_plane(
    config: ControlPlaneConfig,
    core: Arc<dyn CoreHost>,
) -> Result<ServerHandle, ControlPlaneError> {
    start_control_plane_with_state(config, core).map(|(handle, _)| handle)
}

/// [`start_control_plane`], also returning the shared state (the session host and its jobs).
pub fn start_control_plane_with_state(
    config: ControlPlaneConfig,
    core: Arc<dyn CoreHost>,
) -> Result<(ServerHandle, Arc<AppState>), ControlPlaneError> {
    let settings = config.settings.clone().resolve();
    start_control_plane_resolved(config, settings, core)
}

/// [`start_control_plane_with_state`] with settings already resolved (`config.settings` unused).
pub(crate) fn start_control_plane_resolved(
    config: ControlPlaneConfig,
    settings: ResolvedSettings,
    core: Arc<dyn CoreHost>,
) -> Result<(ServerHandle, Arc<AppState>), ControlPlaneError> {
    let database_path = control_plane_database_file(&config.database_path, &config.workspace)
        .map_err(ControlPlaneError::Startup)?;
    let store_path = database_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join(SESSION_STORE_FILE);
    let store = ish_engine::session::SessionStore::open(&store_path).map_err(|error| {
        ControlPlaneError::Startup(format!("Unable to open the session store: {error}"))
    })?;
    // A database that cannot be prepared is reported below, where it is opened.
    let mut warnings = store.warnings().to_vec();
    warnings.extend(
        ish_storage::private_fs::prepare_private_database(&database_path)
            .ok()
            .flatten(),
    );
    // A server session's tools only read the workspace (and its MCP servers are the session's own
    // processes, ended with it): nothing in it starts a background job, so it has no job host.
    let factory = Arc::new(ServerSessionFactory::new(
        config.workspace.clone(),
        database_path.clone(),
        settings.clone(),
    ));
    let store = Arc::new(store);
    let host = ish_engine::session::SessionHost::new(ish_engine::session::SessionHostConfig {
        store: store.clone(),
        factory: factory.clone(),
        jobs: Arc::new(ish_engine::session::NoJobs),
    });
    let limits = ServerLimits::default();
    let state = Arc::new(AppState {
        workspace: config.workspace,
        db_path: database_path,
        ui_dir: config.ui_dir,
        blackboard: RwLock::new(HashMap::new()),
        skills: RwLock::new(HashMap::new()),
        api_keys: RwLock::new(HashMap::new()),
        tenant_quotas: RwLock::new(HashMap::new()),
        rate_limiter: RwLock::new(RateLimiter::default()),
        core,
        sessions: ish_engine::http_api::SessionApi::new(
            host,
            ish_engine::http_api::ApiPolicy {
                allow_agent_options: true,
            },
            settings.session_limits(),
        ),
        session_factory: factory,
        route_limiter: RwLock::new(RateLimiter::default()),
        decide_slots: Arc::new(tokio::sync::Semaphore::new(limits.max_decide_calls)),
        limits,
        audit_head: parking_lot::Mutex::new(None),
        db: db_threads::DbThreads::start(DB_READ_THREADS, DB_QUEUE)
            .map_err(|e| ControlPlaneError::Startup(format!("Database threads: {e}")))?,
        in_flight: Arc::default(),
        event_streams: Arc::new(tokio::sync::Semaphore::new(MAX_EVENT_STREAMS)),
        audit_check: parking_lot::Mutex::new(None),
        audit_checks: Default::default(),
        audit_check_waiters: Default::default(),
        blob_tables: Default::default(),
        settings,
    });

    let Some(conn) = get_db_conn(&state) else {
        return Err(ControlPlaneError::Startup(
            "Unable to create or open the configured SQLite database".into(),
        ));
    };
    warnings.extend(use_write_ahead_log(&conn));
    drop(conn);

    // The tables of this release, with a copy of a database that an earlier release wrote made
    // first; then its sessions.
    let Some(mut conn) = get_db_conn(&state) else {
        return Err(ControlPlaneError::Startup(
            "Unable to create or open the configured SQLite database".into(),
        ));
    };
    ish_storage::upgrade::upgrade(&mut conn, init_sqlite_audit_table)
        .map_err(|error| ControlPlaneError::Startup(format!("The control database: {error}")))?;
    drop(conn);
    let imported = store
        .import_control_database(
            &state.db_path,
            &ish_engine::session::SessionFactory::agent_info(&*state.session_factory).0,
        )
        .map_err(|error| {
            ControlPlaneError::Startup(format!("Import of the sessions of 0.2.0: {error}"))
        })?;
    warnings.extend(
        imported
            .not_imported
            .into_iter()
            .map(|what| Warning::new("session_not_imported", what)),
    );

    let unreadable = |error: rusqlite::Error| {
        ControlPlaneError::Startup(format!("The control database: {error}"))
    };
    warnings.extend(discover_workspace_skills(&state).map_err(unreadable)?);
    warnings.extend(load_persisted_control_state(&state).map_err(unreadable)?);

    // Requests present the key trimmed (`authenticate_request`), so it is stored trimmed: a key
    // read from a file with a trailing newline still authenticates.
    let admin_key = config.admin_api_key.trim();
    if admin_key.chars().filter(|c| !c.is_whitespace()).count() < 32 {
        return Err(ControlPlaneError::InvalidArgument(
            "ISH_ADMIN_API_KEY must contain at least 32 non-whitespace characters".into(),
        ));
    }
    let mut hasher = Sha256::new();
    hasher.update(admin_key.as_bytes());
    state.api_keys.write().insert(
        hex::encode(hasher.finalize()),
        ("default".to_string(), UserRole::Admin),
    );

    let std_listener = std::net::TcpListener::bind((config.host.as_str(), config.port))
        .map_err(|e| ControlPlaneError::Bind(format!("Bind error: {e}")))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| ControlPlaneError::Bind(format!("Nonblocking error: {e}")))?;
    let local_addr = std_listener
        .local_addr()
        .map_err(|e| ControlPlaneError::Bind(format!("Local addr error: {e}")))?;

    if !append_persistent_audit_event(
        &state,
        "CLUSTER_STARTUP",
        json!({"status": "embedded_server_started", "abi_version": state.core.abi_version()}),
    ) {
        return Err(ControlPlaneError::Startup(
            "Unable to verify the audit chain or record server startup".into(),
        ));
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("ish-control-plane")
        .build()
        .map_err(|e| ControlPlaneError::Startup(format!("Runtime error: {e}")))?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let (sessions_closed_tx, sessions_closed_rx) = std::sync::mpsc::channel();
    let is_running = Arc::new(AtomicBool::new(true));
    let is_running_clone = Arc::clone(&is_running);

    let returned_state = Arc::clone(&state);
    std::thread::Builder::new()
        .name("ish-control-plane".into())
        .spawn(move || {
            let sessions = state.sessions.clone();
            let calls = Arc::clone(&state.in_flight);
            let drained = rt.block_on(serve(std_listener, state, shutdown_rx));
            is_running_clone.store(false, Ordering::SeqCst);
            // Report before the sessions are closed and the runtime is torn down. (A
            // model.decide in flight runs on its own thread and is not waited for.)
            let _ = finished_tx.send(drained);
            // End the live sessions (running turns, background jobs, session MCP servers): they
            // close with reason `server_closed`, within the session API's own deadline.
            rt.block_on(async {
                sessions
                    .close_sessions(ish_engine::http_api::SESSION_CLOSE_DEADLINE)
                    .await;
                // then the session calls still running for clients that have gone, so that they
                // can write their entries
                let _ = tokio::time::timeout(SESSION_CALL_WAIT, async {
                    while calls.counts.lock().contains_key(sessions::SESSION_CALLS) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
            });
            // Everything that holds the session store goes before the stop is told it is over: the
            // host may delete the folder as soon as it returns.
            drop(rt);
            drop(sessions);
            let _ = sessions_closed_tx.send(());
        })
        .map_err(|e| ControlPlaneError::Startup(format!("Thread error: {e}")))?;

    Ok((
        ServerHandle {
            port: local_addr.port(),
            local_addr,
            started_at: Instant::now(),
            shutdown_tx: Some(shutdown_tx),
            finished_rx: Some(finished_rx),
            sessions_closed_rx: Some(sessions_closed_rx),
            is_running,
            warnings,
        },
        returned_state,
    ))
}

/// A listener [`serve`] accepts from (a trait so that tests can inject accept errors).
trait Acceptor {
    async fn accept_stream(&self) -> std::io::Result<tokio::net::TcpStream>;
}

impl Acceptor for TcpListener {
    async fn accept_stream(&self) -> std::io::Result<tokio::net::TcpStream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

/// The next accepted connection. A failed accept (for example when the process is out of file
/// descriptors) is retried after [`ACCEPT_BACKOFF`], not at once, so the loop does not spin.
async fn next_connection(listener: &impl Acceptor) -> tokio::net::TcpStream {
    loop {
        match listener.accept_stream().await {
            Ok(stream) => return stream,
            Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
        }
    }
}

/// Answer a connection over the cap with 503 and close it, within a short bound.
async fn refuse_connection(mut stream: tokio::net::TcpStream) {
    use tokio::io::AsyncWriteExt;
    let body = r#"{"ok":false,"error":"Too many connections; retry later"}"#;
    let refusal = format!(
        "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        stream.write_all(refusal.as_bytes()).await?;
        stream.shutdown().await?;
        // Read what the client sent until it closes, so that closing with unread data does not
        // reset the connection before the client has read the refusal.
        use tokio::io::AsyncReadExt;
        let mut sink = [0_u8; 4096];
        while stream.read(&mut sink).await? > 0 {}
        Ok::<_, std::io::Error>(())
    })
    .await;
}

/// Accept connections until the shutdown signal, then drain open connections for the signalled
/// timeout. Returns true when every connection finished in time. HTTP/1.1 only, as the session
/// servers of ish-core: each connection must send a request head within the head timeout (also
/// between requests on a kept-alive connection), at most `max_connections` are served at once.
async fn serve(
    std_listener: std::net::TcpListener,
    state: Arc<AppState>,
    mut shutdown_rx: oneshot::Receiver<Duration>,
) -> bool {
    let Ok(listener) = TcpListener::from_std(std_listener) else {
        return false;
    };
    let limits = state.limits.clone();
    let connections = Arc::new(tokio::sync::Semaphore::new(limits.max_connections));
    let refusals = Arc::new(tokio::sync::Semaphore::new(limits.max_refusals));
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(limits.head_timeout);
    let mut open = tokio::task::JoinSet::new();
    let drain_timeout = loop {
        while open.try_join_next().is_some() {}
        tokio::select! {
            signal = &mut shutdown_rx => break signal.unwrap_or(Duration::ZERO),
            stream = next_connection(&listener) => {
                let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                    if let Ok(refusal) = Arc::clone(&refusals).try_acquire_owned() {
                        tokio::spawn(async move {
                            refuse_connection(stream).await;
                            drop(refusal);
                        });
                    }
                    continue;
                };
                let state = Arc::clone(&state);
                let service = service_fn(move |req| {
                    let state = Arc::clone(&state);
                    async move {
                        let origin = req.headers().get(hyper::header::ORIGIN).cloned();
                        let cors = state.settings.cors_origin.clone();
                        let mut response = handle_request(req, state).await?;
                        apply_configured_cors(&mut response, origin.as_ref(), cors.as_deref());
                        Ok::<_, Infallible>(response)
                    }
                });
                let connection = builder.serve_connection(
                    TokioIo::new(conn::WriteTimeout::new(stream, limits.write_timeout)),
                    service,
                );
                let connection = graceful.watch(connection);
                open.spawn(async move {
                    let _ = connection.await;
                    drop(permit);
                });
            }
        }
    };
    drop(listener);
    let drained = tokio::time::timeout(drain_timeout, graceful.shutdown())
        .await
        .is_ok();
    // End what did not drain before the sessions are closed, so that no request still in
    // flight adds one afterwards.
    let _ = tokio::time::timeout(ABORT_WAIT, open.shutdown()).await;
    drained
}

pub fn spawn_studio_server(
    host: &str,
    port: u16,
    db_path: &str,
    workspace: &str,
) -> Result<ServerHandle, String> {
    let admin_key = std::env::var("ISH_ADMIN_API_KEY").map_err(|_| {
        "ISH_ADMIN_API_KEY must be set to a strong secret before starting the embedded Studio server"
    })?;
    spawn_studio_server_with_admin_key(host, port, db_path, workspace, &admin_key)
}

pub fn spawn_studio_server_with_ui_dir(
    host: &str,
    port: u16,
    db_path: &str,
    workspace: &str,
    ui_dir: Option<&Path>,
) -> Result<ServerHandle, String> {
    let admin_key = std::env::var("ISH_ADMIN_API_KEY").map_err(|_| {
        "ISH_ADMIN_API_KEY must be set to a strong secret before starting the embedded Control Plane server"
    })?;
    spawn_studio_server_with_admin_key_and_ui(host, port, db_path, workspace, &admin_key, ui_dir)
}

fn spawn_studio_server_with_admin_key(
    host: &str,
    port: u16,
    db_path: &str,
    workspace: &str,
    admin_key: &str,
) -> Result<ServerHandle, String> {
    spawn_studio_server_with_admin_key_and_ui(host, port, db_path, workspace, admin_key, None)
}

fn spawn_studio_server_with_admin_key_and_ui(
    host: &str,
    port: u16,
    db_path: &str,
    workspace: &str,
    admin_key: &str,
    ui_dir: Option<&Path>,
) -> Result<ServerHandle, String> {
    start_control_plane(
        ControlPlaneConfig {
            host: host.to_string(),
            port,
            database_path: PathBuf::from(db_path),
            workspace: PathBuf::from(workspace),
            ui_dir: ui_dir.map(Path::to_path_buf),
            admin_api_key: admin_key.to_string(),
            settings: ControlPlaneSettings::default(),
        },
        Arc::new(StandaloneCoreHost),
    )
    .map_err(|error| error.to_string())
}

/// A state over an in-memory session store, for tests that serve or call routes without
/// [`start_control_plane`].
#[cfg(test)]
fn test_state(
    workspace: PathBuf,
    db_path: PathBuf,
    core: Arc<dyn CoreHost>,
    limits: ServerLimits,
) -> AppState {
    if let Ok(conn) = Connection::open(workspace.join(&db_path)) {
        use_write_ahead_log(&conn);
        // a database a test made unusable stays so
        let _ = init_sqlite_audit_table(&conn);
    }
    let (sessions, session_factory) = sessions::in_memory_api();
    AppState {
        workspace,
        db_path,
        ui_dir: None,
        blackboard: RwLock::new(HashMap::new()),
        skills: RwLock::new(HashMap::new()),
        api_keys: RwLock::new(HashMap::new()),
        tenant_quotas: RwLock::new(HashMap::new()),
        rate_limiter: RwLock::new(RateLimiter::default()),
        core,
        settings: ControlPlaneSettings::default().resolve_with(|_| None),
        sessions,
        session_factory,
        route_limiter: RwLock::new(RateLimiter::default()),
        decide_slots: Arc::new(tokio::sync::Semaphore::new(limits.max_decide_calls)),
        limits,
        audit_head: parking_lot::Mutex::new(None),
        db: db_threads::DbThreads::start(DB_READ_THREADS, DB_QUEUE).unwrap(),
        in_flight: Arc::default(),
        event_streams: Arc::new(tokio::sync::Semaphore::new(MAX_EVENT_STREAMS)),
        audit_check: parking_lot::Mutex::new(None),
        audit_checks: Default::default(),
        audit_check_waiters: Default::default(),
        blob_tables: Default::default(),
    }
}

#[cfg(test)]
mod rate_limiter_tests {
    use super::RateLimiter;

    #[test]
    fn rate_limiter_removes_expired_key_buckets_and_does_not_insert_zero_limit() {
        let mut limiter = RateLimiter::default();
        limiter.requests.insert("expired".into(), vec![0.0]);
        limiter.requests.insert(
            "retained".into(),
            vec![chrono::Utc::now().timestamp() as f64],
        );

        assert!(limiter.check_and_record("expired", 2));
        assert_eq!(limiter.requests.get("expired").unwrap().len(), 1);
        assert!(limiter.requests.contains_key("retained"));
        assert!(!limiter.check_and_record("zero-limit", 0));
        assert!(!limiter.requests.contains_key("zero-limit"));

        limiter.requests.insert("stale-only".into(), vec![0.0]);
        assert!(!limiter.check_and_record("stale-only", 0));
        assert!(!limiter.requests.contains_key("stale-only"));
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn request_settings_win_and_environment_variables_are_only_fallbacks() {
        let env = |name: &str| {
            match name {
                "ISH_CORS_ORIGIN" => Some("https://env.example"),
                "ISH_ENABLE_RATE_LIMIT" => Some("true"),
                "ISH_DEFAULT_RATE_LIMIT" => Some("7"),
                "ISH_DECISIONS_RATE_LIMIT" => Some("0"),
                "ISH_BLOB_DIR" => Some("/env/blobs"),
                "GOOGLE_API_KEY" => Some("google-env"),
                "OPENAI_API_KEY" => Some("openai-env"),
                _ => None,
            }
            .map(str::to_string)
        };
        let fallback = ControlPlaneSettings::default().resolve_with(env);
        assert_eq!(fallback.cors_origin.as_deref(), Some("https://env.example"));
        assert!(fallback.rate_limit_enabled);
        assert_eq!(fallback.default_rate_limit, 7);
        assert_eq!(fallback.decisions_rate_limit, DEFAULT_DECISIONS_RATE_LIMIT);
        assert_eq!(fallback.blob_dir, Some(PathBuf::from("/env/blobs")));
        assert_eq!(
            fallback.provider_api_key("google").as_deref(),
            Some("google-env")
        );

        let given = ControlPlaneSettings {
            cors_origin: Some("https://app.example".into()),
            rate_limit_enabled: Some(false),
            default_rate_limit: Some(3),
            decisions_rate_limit: Some(2),
            blob_dir: Some(PathBuf::from("/given")),
            provider_api_keys: HashMap::from([(
                "claude".to_string(),
                "anthropic-given".to_string(),
            )]),
            max_body_bytes: Some(64),
        }
        .resolve_with(env);
        assert_eq!(given.max_body_bytes, 64);
        assert_eq!(given.cors_origin.as_deref(), Some("https://app.example"));
        assert!(!given.rate_limit_enabled);
        assert_eq!(
            (given.default_rate_limit, given.decisions_rate_limit),
            (3, 2)
        );
        assert_eq!(given.blob_dir, Some(PathBuf::from("/given")));
        assert_eq!(
            given.provider_api_key("anthropic").as_deref(),
            Some("anthropic-given")
        );
        assert_eq!(
            given.provider_api_key("openai").as_deref(),
            Some("openai-env")
        );

        let none = ControlPlaneSettings::default().resolve_with(|_| None);
        assert_eq!(none.default_rate_limit, DEFAULT_RATE_LIMIT);
        assert!(
            !none.rate_limit_enabled
                && none.cors_origin.is_none()
                && none.provider_api_keys.is_empty()
        );
    }
}

#[cfg(test)]
mod audit_chain_tests {
    use super::*;

    #[tokio::test]
    async fn headless_control_plane_root_returns_status() {
        let root = std::env::temp_dir().join(format!("ish-headless-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("server.sqlite3");
        let mut server = spawn_studio_server_with_admin_key_and_ui(
            "127.0.0.1",
            0,
            db.to_str().unwrap(),
            root.to_str().unwrap(),
            "headless-test-admin-key-at-least-32-characters",
            None,
        )
        .unwrap();
        let client = reqwest::Client::new();
        let html = client
            .get(format!("http://127.0.0.1:{}/", server.port))
            .send()
            .await
            .unwrap();
        assert!(html
            .text()
            .await
            .unwrap()
            .contains("Configure <code>ISH_STUDIO_UI_DIR</code>"));
        let json_status = client
            .get(format!("http://127.0.0.1:{}/", server.port))
            .header("accept", "application/json")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(json_status["status"], "ok");
        server.stop();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn runtime_ui_dir_serves_static_assets_and_rejects_traversal() {
        let root = std::env::temp_dir().join(format!("ish-ui-dir-{}", uuid::Uuid::new_v4()));
        let ui = root.join("dist");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(ui.join("index.html"), "<html>standalone studio</html>").unwrap();
        std::fs::write(ui.join("studio.js"), "console.log('ui')").unwrap();
        std::fs::write(root.join("secret.txt"), "private").unwrap();
        let mut server = spawn_studio_server_with_admin_key_and_ui(
            "127.0.0.1",
            0,
            root.join("server.sqlite3").to_str().unwrap(),
            root.to_str().unwrap(),
            "ui-test-admin-key-at-least-32-characters",
            Some(&ui),
        )
        .unwrap();
        let base = format!("http://127.0.0.1:{}", server.port);
        let client = reqwest::Client::new();
        let index = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(
            index.text().await.unwrap(),
            "<html>standalone studio</html>"
        );
        let js = client
            .get(format!("{base}/studio.js"))
            .send()
            .await
            .unwrap();
        assert!(js.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript"));
        assert!(ui_response(&ui, "/%2e%2e/secret.txt").await.is_none());
        server.stop();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn studio_http_endpoints_use_sqlite_and_execute_mock_chat() {
        let root =
            std::env::temp_dir().join(format!("ish-control-plane-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("studio.sqlite3");
        let admin = "studio-test-admin-key-at-least-32-characters";
        let mut server = spawn_studio_server_with_admin_key(
            "127.0.0.1",
            0,
            database.to_str().unwrap(),
            root.to_str().unwrap(),
            admin,
        )
        .unwrap();
        let base = format!("http://127.0.0.1:{}", server.port);
        let client = reqwest::Client::new();
        let logger = ish_storage::wal::SqliteWalLogger::new(&database).unwrap();
        drop(logger);
        let conn = Connection::open(&database).unwrap();
        for i in 0..65 {
            conn.execute("INSERT INTO traces(trace_id,agent_name,input_prompt,start_time,end_time,status) VALUES(?1,?2,?3,?4,?5,?6)",params![format!("trace-{i:03}"),"fixture-agent",if i==64{"needle in prompt"}else{"ordinary run"},1000.0+i as f64,1000.1+i as f64,if i%2==0{"completed"}else{"failed"}]).unwrap();
            conn.execute("INSERT INTO spans(span_id,trace_id,parent_id,name,entity_type,input,output,output_json,duration_ms,tokens,start_time) VALUES(?1,?2,NULL,'model','model','{}','answer','{\"prompt_tokens\":4,\"completion_tokens\":2,\"cost_usd\":0.001}',100,?4,?3)",params![format!("span-{i:03}"),format!("trace-{i:03}"),1000.0+i as f64,if i==64{10}else{6}]).unwrap();
        }
        conn.execute(
            "INSERT INTO traces(trace_id,agent_name,input_prompt,start_time,end_time,status) VALUES('trace with + plus','encoded-agent','encoded id',2000,2001,'completed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO traces(trace_id,agent_name,input_prompt,start_time,end_time,status) VALUES('old-agent-trace','old-agent','historic run',500,500.01,'completed')",
            [],
        )
        .unwrap();
        for index in 1..=20 {
            let start = 3000.0 + index as f64;
            conn.execute(
                "INSERT INTO traces(trace_id,agent_name,input_prompt,start_time,end_time,status) VALUES(?1,'latency-suite','latency sample',?2,?3,'completed')",
                params![format!("latency-{index:02}"), start, start + index as f64 / 100.0],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO step_snapshots(snapshot_id,workflow_id,step_name,step_key,status,input_payload,output_payload,error,duration_ms,created_at) VALUES('step-a','flow-a','load','k1','completed','{}','{}',NULL,12,1000)",[]).unwrap();
        conn.execute("INSERT INTO side_effect_intents(intent_id,idempotency_key,tool_name,capability_tier,status,created_at,updated_at) VALUES('intent-a','idem-a','send','neither','manual_reconciliation_required',1000,1000)",[]).unwrap();
        conn.execute("INSERT INTO snapshots(snapshot_id,payload_json,updated_at,revision) VALUES('approval-a','{\"tool\":\"write\"}',1000,1)",[]).unwrap();
        conn.execute("INSERT INTO evaluation_runs(run_id,artifact_json,input_sha256,report_sha256,total,passed,failed,created_at) VALUES('eval-a','{}','in','out',4,3,1,1000)",[]).unwrap();
        drop(conn);
        let list = client
            .get(format!("{base}/api/traces?limit=10&offset=50"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let body: Value = list.json().await.unwrap();
        assert_eq!(body["total_count"], 87);
        assert_eq!(body["traces"].as_array().unwrap().len(), 10);
        assert!(body["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent == "old-agent"));
        let found: Value = client
            .get(format!("{base}/api/traces?search=needle&limit=500"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(found["total_count"], 1);
        let encoded_search: Value = client
            .get(format!("{base}/api/traces?search=trace%2D064&limit=500"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(encoded_search["total_count"], 1);
        let failed: Value = client
            .get(format!("{base}/api/traces?status=failed&limit=500"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(failed["total_count"], 32);
        let timed: Value = client
                .get(format!(
                    "{base}/api/traces?start_after=1060&start_before=1064&min_duration_ms=50&min_tokens=6&sort=tokens"
                ))
                .bearer_auth(admin)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(timed["total_count"], 5);
        assert_eq!(timed["traces"][0]["trace_id"], "trace-064");
        assert_eq!(timed["traces"][0]["model_call_count"], 1);
        assert_eq!(timed["traces"][0]["total_tokens"], 10);
        let min_duration: Value = client
            .get(format!("{base}/api/traces?min_duration_ms=150&limit=500"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(min_duration["total_count"], 7);
        let score = client
            .post(format!("{base}/api/traces/trace-064/scores"))
            .bearer_auth(admin)
            .json(&json!({"name":"quality","value":0.75,"comment":"reviewed"}))
            .send()
            .await
            .unwrap();
        assert_eq!(score.status(), StatusCode::CREATED);
        let boolean_score = client
            .post(format!("{base}/api/traces/trace-064/scores"))
            .bearer_auth(admin)
            .json(&json!({"name":"safe-output","value":true,"comment":"passed review"}))
            .send()
            .await
            .unwrap();
        assert_eq!(boolean_score.status(), StatusCode::CREATED);
        let listed_scores: Value = client
            .get(format!("{base}/api/traces/trace-064/scores"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(listed_scores["scores"]
            .as_array()
            .unwrap()
            .iter()
            .any(|score| score["name"] == "safe-output" && score["value"] == true));
        let detail: Value = client
            .get(format!("{base}/api/traces/trace-064"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["trace"]["span_tree"][0]["name"], "model");
        assert!(detail["trace"]["scores"]
            .as_array()
            .unwrap()
            .iter()
            .any(|score| score["name"] == "quality"));
        let encoded_detail: Value = client
            .get(format!("{base}/api/traces/trace%20with%20%2B%20plus"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(encoded_detail["trace"]["trace_id"], "trace with + plus");
        let blobs = ish_data_plane::BlobTable::new(Some(root.join(".ish").join("blobs")));
        let blob_handle = blobs.store(b"resolved workspace blob").unwrap();
        let resolved_blob: Value = client
            .get(format!("{base}/api/blobs?handle={blob_handle}"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resolved_blob["content"], "resolved workspace blob");
        let otlp_payload = json!({"resourceSpans":[{"resource":{"attributes":[]},"scopeSpans":[{"spans":[{"traceId":"otlp-trace","spanId":"otlp-span","name":"gen_ai.chat","startTimeUnixNano":"1000000000","endTimeUnixNano":"2000000000","attributes":[]}]}]}]});
        let unauthenticated_otlp = client
            .post(format!("{base}/api/public/otel/v1/traces"))
            .json(&otlp_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated_otlp.status(), StatusCode::UNAUTHORIZED);
        let otlp = client
            .post(format!("{base}/api/public/otel/v1/traces"))
            .bearer_auth(admin)
            .json(&otlp_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(otlp.status(), StatusCode::ACCEPTED);
        let later_otlp = json!({"resourceSpans":[{"resource":{"attributes":[]},"scopeSpans":[{"spans":[{"traceId":"otlp-trace","spanId":"otlp-span-later","name":"later","startTimeUnixNano":"500000000","endTimeUnixNano":"2500000000","attributes":[]}]}]}]});
        assert_eq!(
            client
                .post(format!("{base}/api/otel/v1/traces"))
                .bearer_auth(admin)
                .json(&later_otlp)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let otlp_times: (f64, f64) = Connection::open(&database)
            .unwrap()
            .query_row(
                "SELECT start_time,end_time FROM traces WHERE trace_id='otlp-trace'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(otlp_times, (0.5, 2.5));
        let analytics: Value = client
            .get(format!("{base}/api/analytics"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(analytics["tokens_processed"].as_u64().unwrap_or(0) >= 390);
        assert!(analytics["passed_traces"].as_i64().unwrap_or(0) >= 33);
        assert!(analytics["pass_rate"].as_f64().unwrap_or(0.0) > 0.5);
        let evaluation_metrics: Value = client
            .get(format!("{base}/api/evaluations"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let latency = evaluation_metrics["agent_metrics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["agent_name"] == "latency-suite")
            .unwrap();
        assert!((latency["p50_latency_ms"].as_f64().unwrap() - 100.0).abs() < 0.001);
        assert!((latency["p95_latency_ms"].as_f64().unwrap() - 190.0).abs() < 0.001);
        for (url, key) in [
            ("/api/workflows", "workflows"),
            ("/api/checkpoints", "checkpoints"),
            ("/api/side-effects", "intents"),
            ("/api/evaluations", "runs"),
            ("/api/approvals", "approvals"),
        ] {
            let res = client
                .get(format!("{base}{url}"))
                .bearer_auth(admin)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{url}");
            let v: Value = res.json().await.unwrap();
            assert!(v[key].is_array(), "{url}: {v}");
        }
        let resolve = client
            .post(format!("{base}/api/approvals/approval-a/resolve"))
            .bearer_auth(admin)
            .json(&json!({"decision":"approve","note":"reviewed"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resolve.status(), StatusCode::OK);
        let reconcile = client
            .post(format!("{base}/api/side-effects/intent-a/reconcile"))
            .bearer_auth(admin)
            .json(&json!({"status":"reconciled"}))
            .send()
            .await
            .unwrap();
        assert_eq!(reconcile.status(), StatusCode::OK);
        let skill = client
            .post(format!("{base}/api/skills"))
            .bearer_auth(admin)
            .json(&json!({"id":"skill-test","name":"Skill","prompt":"first"}))
            .send()
            .await
            .unwrap();
        assert_eq!(skill.status(), StatusCode::OK);
        client
            .put(format!("{base}/api/skills/skill-test"))
            .bearer_auth(admin)
            .json(&json!({"name":"Skill","prompt":"second"}))
            .send()
            .await
            .unwrap();
        let revisions: Value = client
            .get(format!("{base}/api/skills/skill-test/revisions"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(revisions["revisions"].as_array().unwrap().len(), 1);
        let bb = client
            .post(format!("{base}/api/blackboard"))
            .bearer_auth(admin)
            .json(&json!({"key":"long","value":{"full":"json"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(bb.status(), StatusCode::OK);
        let cas = client
            .post(format!("{base}/api/blackboard"))
            .bearer_auth(admin)
            .json(&json!({"key":"long","value":"updated","expected_rev":1}))
            .send()
            .await
            .unwrap();
        assert_eq!(cas.status(), StatusCode::OK);
        let conflict = client
            .post(format!("{base}/api/blackboard"))
            .bearer_auth(admin)
            .json(&json!({"key":"long","value":"stale","expected_rev":1}))
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mock_model = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_model_addr = mock_model.local_addr().unwrap();
        let mock_model_server = tokio::spawn(async move {
            for _ in 0..1 {
                let (mut socket, _) = mock_model.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0_u8; 2048];
                let (body_start, content_length) = loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(count, 0, "mock OpenAI client closed before sending request");
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let body_start = index + 4;
                        let headers = String::from_utf8_lossy(&request[..index]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .expect("content-length header");
                        break (body_start, content_length);
                    }
                };
                while request.len() < body_start + content_length {
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(count, 0, "mock OpenAI request body was truncated");
                    request.extend_from_slice(&chunk[..count]);
                }
                let request_body: Value =
                    serde_json::from_slice(&request[body_start..body_start + content_length])
                        .expect("valid OpenAI chat completion request");
                assert_eq!(request_body["stream"], true);
                assert!(
                    request_body.get("temperature").is_none(),
                    "no sampling override unless the request sets one: {request_body}"
                );
                let payload = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"local model response\"}}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":4,\"total_tokens\":9}}\n\n",
                    "data: [DONE]\n\n"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let local_model_url = format!("http://{mock_model_addr}/v1");
        let local_chat = client
            .post(format!("{base}/api/chat"))
            .bearer_auth(admin)
            .json(&json!({"message":"local model","provider":"openai","model":"mock-model","api_key":"local-test-key","base_url":local_model_url,"max_turns":1,"session_id":"local-openai-session"}))
            .send()
            .await
            .unwrap();
        assert_eq!(local_chat.status(), StatusCode::OK);
        let local_chat: Value = local_chat.json().await.unwrap();
        assert_eq!(
            local_chat["content"], "local model response",
            "response: {local_chat}"
        );
        assert_eq!(local_chat["usage"]["total_tokens"], 9);
        mock_model_server.await.unwrap();
        let chat = client
            .post(format!("{base}/api/chat"))
            .bearer_auth(admin)
            .json(&json!({"message":"hello","provider":"mock","session_id":"session-test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(chat.status(), StatusCode::OK);
        let chat: Value = chat.json().await.unwrap();
        assert_eq!(chat["ok"], true);
        let chat_traces: Value = client
            .get(format!("{base}/api/traces?search=hello&limit=500"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            chat_traces["traces"][0]["total_tokens"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        assert!(
            chat_traces["traces"][0]["estimated_cost_usd"]
                .as_f64()
                .unwrap_or(0.0)
                > 0.0
        );
        let key: Value = client
            .post(format!("{base}/api/auth/keys"))
            .bearer_auth(admin)
            .json(&json!({"name":"revocable","role":"developer","tenant":"a"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(key["key"].as_str().is_some());
        let keys: Value = client
            .get(format!("{base}/api/auth/keys"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let prefix = keys["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["name"] == "revocable")
            .unwrap()["key_hash_prefix"]
            .as_str()
            .unwrap();
        let developer_key = key["key"].as_str().unwrap();
        let gated = client
            .post(format!("{base}/api/chat"))
            .bearer_auth(developer_key)
            .json(&json!({"message":"must not read sessions or workspace","workspace_tools":true,"attach_blackboard":true,"session_id":"session-test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(gated.status(), StatusCode::FORBIDDEN);
        for (method, path) in [
            (reqwest::Method::GET, "/api/sessions"),
            (reqwest::Method::POST, "/api/sessions"),
            (reqwest::Method::GET, "/api/sessions/any/events"),
            (reqwest::Method::POST, "/api/sessions/any/prompt"),
        ] {
            let gated = client
                .request(method, format!("{base}{path}"))
                .bearer_auth(developer_key)
                .json(&json!({"text":"must not run"}))
                .send()
                .await
                .unwrap();
            assert_eq!(gated.status(), StatusCode::FORBIDDEN, "{path}");
        }
        assert_eq!(
            client
                .delete(format!("{base}/api/auth/keys/abc"))
                .bearer_auth(admin)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .delete(format!("{base}/api/auth/keys/zzzzzzzzzzzz"))
                .bearer_auth(admin)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .delete(format!("{base}/api/auth/keys/{prefix}"))
                .bearer_auth(admin)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let audit: Value = client
            .get(format!("{base}/api/audit"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(audit["integrity_valid"], true);
        server.stop();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn decisions_http_route_authenticates_audits_and_maps_validation_errors() {
        let root =
            std::env::temp_dir().join(format!("ish-decisions-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("studio.sqlite3");
        let admin_key = "test-admin-key-with-at-least-32-characters";
        let mut server = spawn_studio_server_with_admin_key(
            "127.0.0.1",
            0,
            database.to_str().unwrap(),
            root.to_str().unwrap(),
            admin_key,
        )
        .unwrap();
        let base = format!("http://127.0.0.1:{}", server.port);
        let client = reqwest::Client::new();

        let unauthorized = client
            .post(format!("{base}/api/decide"))
            .json(&json!({"text": "validate-only", "questions": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = client
            .post(format!("{base}/api/decide"))
            .bearer_auth(admin_key)
            .json(&json!({"text": "validate-only", "questions": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["ok"], false);
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("questions"),
            "unexpected Decisions response: {body}"
        );

        let audit = client
            .get(format!("{base}/api/audit"))
            .bearer_auth(admin_key)
            .send()
            .await
            .unwrap();
        assert_eq!(audit.status(), StatusCode::OK);
        let audit_body: Value = audit.json().await.unwrap();
        assert_eq!(audit_body["integrity_valid"], true);
        assert!(audit_body["chain"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| { entry["event_type"] == "DECISION_REQUESTED" }));

        server.stop();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn audit_hash_covers_timestamp_and_rejects_tampering() {
        let db_path =
            std::env::temp_dir().join(format!("ish-audit-test-{}.sqlite3", uuid::Uuid::new_v4()));
        let state = test_state(
            std::env::temp_dir(),
            db_path.clone(),
            Arc::new(StandaloneCoreHost),
            ServerLimits::default(),
        );
        assert!(append_persistent_audit_event(
            &state,
            "TEST",
            json!({"value":1})
        ));
        let conn = Connection::open(&db_path).unwrap();
        assert!(verify_persistent_audit_chain(&conn).is_ok());
        conn.execute(
            "UPDATE audit_merkle_chain SET timestamp = timestamp + 1",
            [],
        )
        .unwrap();
        assert!(verify_persistent_audit_chain(&conn).is_err());
        assert!(!append_persistent_audit_event(
            &state,
            "AFTER_TAMPER",
            json!({})
        ));
        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn audit_chain_rejects_unknown_hash_versions() {
        let db_path = std::env::temp_dir().join(format!(
            "ish-audit-version-test-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let state = test_state(
            std::env::temp_dir(),
            db_path.clone(),
            Arc::new(StandaloneCoreHost),
            ServerLimits::default(),
        );
        assert!(append_persistent_audit_event(
            &state,
            "TEST",
            json!({"value":1})
        ));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("UPDATE audit_merkle_chain SET hash_version = 99", [])
            .unwrap();
        assert!(verify_persistent_audit_chain(&conn).is_err());
        assert!(!append_persistent_audit_event(
            &state,
            "AFTER_UNKNOWN_VERSION",
            json!({})
        ));
        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }
}

#[cfg(test)]
mod control_plane_lifecycle_tests {
    use super::*;

    fn config(root: &Path) -> ControlPlaneConfig {
        ControlPlaneConfig {
            host: "127.0.0.1".into(),
            port: 0,
            database_path: root.join("control.sqlite3"),
            workspace: root.to_path_buf(),
            ui_dir: None,
            admin_api_key: "lifecycle-test-admin-key-at-least-32-chars".into(),
            settings: ControlPlaneSettings::default(),
        }
    }

    struct FixedHost;

    impl CoreHost for FixedHost {
        fn invoke(&self, operation: &str, _request: &[u8]) -> Result<Vec<u8>, ControlPlaneError> {
            Ok(
                json!({"ok": true, "data": {"backend": format!("fixed:{operation}")}})
                    .to_string()
                    .into_bytes(),
            )
        }
        fn abi_version(&self) -> u32 {
            0x0007_0009
        }
    }

    /// A `file:` URI as the database names the file it opens: no folder named after the URI is made in
    /// the workspace, and an in-memory store is refused.
    #[tokio::test]
    async fn a_file_uri_database_is_the_file_it_names() {
        struct Removed(PathBuf);
        impl Drop for Removed {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root =
            Removed(std::env::temp_dir().join(format!("ish-db-uri-{}", uuid::Uuid::new_v4())));
        let workspace = root.0.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = root.0.join("state").join("control.sqlite3");
        let text = file.to_string_lossy().replace('\\', "/");
        let uri = if text.starts_with('/') {
            format!("file:{text}")
        } else {
            format!("file:///{text}")
        };
        let mut uri_config = config(&workspace);
        uri_config.database_path = PathBuf::from(uri);
        let (mut server, state) =
            start_control_plane_with_state(uri_config, Arc::new(FixedHost)).unwrap();
        assert_eq!(state.db_path, file);
        assert!(get_db_conn(&state).is_some());
        assert!(file.is_file());
        assert!(
            !workspace.join("file:").exists(),
            "no folder named after the URI"
        );
        server.stop();
        let mut memory = config(&workspace);
        memory.database_path = PathBuf::from(":memory:");
        assert!(start_control_plane(memory, Arc::new(FixedHost)).is_err());
    }

    #[tokio::test]
    async fn shutdown_takes_the_longest_timeout() {
        let root = std::env::temp_dir().join(format!("ish-shutdown-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut server = start_control_plane(config(&root), Arc::new(FixedHost)).unwrap();
        assert!(server.shutdown(Duration::MAX));
        assert!(!server.is_alive());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn port_zero_binds_serves_and_shuts_down_gracefully() {
        let root = std::env::temp_dir().join(format!("ish-lifecycle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut server = start_control_plane(config(&root), Arc::new(FixedHost)).unwrap();
        assert_ne!(server.port, 0);
        assert_eq!(server.local_addr().port(), server.port);
        assert_eq!(server.url(), format!("http://127.0.0.1:{}", server.port));
        assert!(server.is_alive());
        let health = reqwest::Client::new()
            .get(format!("{}/", server.url()))
            .header("accept", "application/json")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");
        let status = reqwest::Client::new()
            .get(format!("{}/api/status", server.url()))
            .bearer_auth("lifecycle-test-admin-key-at-least-32-chars")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        // The status route reports the injected core host's ABI version and crypto info.
        assert_eq!(status["abi_version"], 0x0007_0009);
        assert!(server.uptime() < Duration::from_secs(60));
        assert!(server.shutdown(Duration::from_secs(5)));
        assert!(!server.is_alive());
        // Double shutdown is a no-op that reports false.
        assert!(!server.shutdown(Duration::from_secs(1)));
        assert!(reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}/", server.port))
            .send()
            .await
            .is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn start_rejects_short_admin_key_and_busy_port() {
        let root = std::env::temp_dir().join(format!("ish-lifecycle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut short = config(&root);
        short.admin_api_key = "short".into();
        assert!(matches!(
            start_control_plane(short, Arc::new(StandaloneCoreHost)),
            Err(ControlPlaneError::InvalidArgument(_))
        ));
        let mut first = start_control_plane(config(&root), Arc::new(StandaloneCoreHost)).unwrap();
        let mut busy = config(&root);
        busy.port = first.port;
        assert!(matches!(
            start_control_plane(busy, Arc::new(StandaloneCoreHost)),
            Err(ControlPlaneError::Bind(_))
        ));
        first.stop();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn standalone_host_reports_what_a_failed_decision_was_billed() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let provider = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            // the whole request: the head, then as many bytes as it announces
            loop {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap();
                if body.len() >= length || read == 0 {
                    break;
                }
            }
            let reply = r#"{"content":[],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}"#;
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        });
        let request = json!({"provider": "anthropic", "model": "claude-haiku-4-5",
            "base_url": url, "api_key": "conformance-test-key", "text": "Ticket 418 is open.",
            "questions": [{"type": "predicate", "name": "is_open", "instructions": "Open?"}]});
        let envelope: Value = serde_json::from_slice(
            &StandaloneCoreHost
                .invoke("model.decide", request.to_string().as_bytes())
                .unwrap(),
        )
        .unwrap();
        provider.join().unwrap();
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["code"], "unclassified_error", "{envelope}");
        assert_eq!(
            envelope["details"],
            json!({"input_tokens": 10, "output_tokens": 5}),
            "{envelope}"
        );
    }

    /// The same envelope as ish-core's for a failure that billed nothing.
    #[test]
    fn standalone_host_codes_an_unbilled_decision_failure() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let provider = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut chunk = [0; 4096];
            let _ = stream.read(&mut chunk).unwrap();
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno"
            )
            .unwrap();
        });
        let request = json!({"provider": "anthropic", "model": "claude-haiku-4-5",
            "base_url": url, "api_key": "conformance-test-key", "text": "t",
            "questions": [{"type": "predicate", "name": "q", "instructions": "?"}]});
        let envelope: Value = serde_json::from_slice(
            &StandaloneCoreHost
                .invoke("model.decide", request.to_string().as_bytes())
                .unwrap(),
        )
        .unwrap();
        provider.join().unwrap();
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["code"], "unclassified_error", "{envelope}");
        // the failure is the provider's reply, not a connection that never got one
        assert!(envelope.to_string().contains("401"), "{envelope}");
        assert_eq!(envelope["details"], json!({}), "{envelope}");
    }

    #[test]
    fn standalone_host_serves_crypto_info_and_rejects_other_operations() {
        let host = StandaloneCoreHost;
        let info: Value = serde_json::from_slice(
            &host
                .invoke("crypto.info", b"{\"payload_bytes\":3}")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(info["ok"], true);
        assert_eq!(info["data"]["payload_bytes"], 3);
        let unknown: Value =
            serde_json::from_slice(&host.invoke("agent.run", b"{}").unwrap()).unwrap();
        assert_eq!(unknown["ok"], false);
        assert!(host.invoke("crypto.info", b"not json").is_err());
        assert_eq!(host.abi_version(), ish_data_plane::abi::C_ABI_VERSION);
    }
}

#[cfg(test)]
mod session_tests;

#[cfg(test)]
mod hardening_tests;

#[cfg(test)]
mod chat_member_tests {
    use super::unreadable_chat_member;
    use serde_json::json;

    #[test]
    fn a_chat_member_that_cannot_be_read_is_named() {
        for (request, member) in [
            (json!({"max_tokens": 100000.0}), "max_tokens"),
            (json!({"budget": {"max_tokens": "5"}}), "budget.max_tokens"),
            (json!({"budget": {"max_token": 5}}), "max_token"),
            (json!({"budget": 5}), "budget"),
            (json!({"max_cost_usd": "1"}), "max_cost_usd"),
            (json!({"provider": 3}), "provider"),
            (json!({"blackboard_keys": ["a", 1]}), "blackboard_keys"),
        ] {
            let error = unreadable_chat_member(&request).expect("refused");
            assert!(error.contains(member), "{member}: {error}");
        }
        let fine = json!({"message": "hi", "budget": {"max_cost_usd": 1}, "max_turns": null});
        assert_eq!(unreadable_chat_member(&fine), None);
    }

    #[test]
    fn every_chat_member_of_another_type_is_refused() {
        // `[1]` is of no member's type.
        for member in super::CHAT_MEMBERS {
            let error = unreadable_chat_member(&json!({ *member: [1] }))
                .unwrap_or_else(|| panic!("{member} is not checked"));
            assert!(error.contains(member), "{member}: {error}");
        }
        assert!(unreadable_chat_member(&json!({"extra_headers": {"x-a": 1}})).is_some());
    }

    #[test]
    fn the_headers_and_limits_of_a_chat_request_are_the_model_s() {
        let request = json!({"extra_headers": {"x-team": "a"}, "max_output_tokens": 7});
        assert_eq!(unreadable_chat_member(&request), None);
        let config = super::chat_model_config(&request, "openai_chat", "m", "k");
        assert_eq!(config["extra_headers"], json!({"x-team": "a"}));
        assert_eq!(config["max_output_tokens"], 7);
    }
}

use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use parking_lot::RwLock;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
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
    pub key_prefix: String,
    pub tenant: String,
    pub role: UserRole,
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
}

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
        }
    }
}

impl ResolvedSettings {
    /// The server-side key of `provider` (any alias), if one is configured.
    pub fn provider_api_key(&self, provider: &str) -> Option<String> {
        self.provider_api_keys
            .get(canonical_provider(provider))
            .cloned()
    }
}

struct WorkspaceTool {
    name: &'static str,
    sandbox: ish_caps::os_sandbox::LocalSandbox,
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
        match self.name {
            "read_file" => self.sandbox.read_file(
                path,
                args.get("offset").and_then(Value::as_u64).unwrap_or(1) as usize,
                args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize,
            ),
            "list_dir" => self.sandbox.ls(path),
            _ => self.sandbox.grep(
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
            "GET, POST, OPTIONS, PUT, DELETE",
        )
        .header(
            "access-control-allow-headers",
            "Content-Type, Authorization, X-Ish-Tenant, X-Ish-Key",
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
    let root = tokio::fs::canonicalize(root).await.ok()?;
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
    if let Ok(canonical) = tokio::fs::canonicalize(&candidate).await {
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
    let bytes = tokio::fs::read(&candidate).await.ok()?;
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

fn span_tree(spans: &[Value], parent_id: Option<&str>) -> Vec<Value> {
    spans
        .iter()
        .filter(|span| {
            let parent = span.get("parent_id").and_then(Value::as_str);
            match (parent_id, parent) {
                (None, None) => true,
                (Some(want), Some(got)) => want == got,
                _ => false,
            }
        })
        .map(|span| {
            let mut node = span.clone();
            let id = span.get("span_id").and_then(Value::as_str);
            node["children"] = json!(id.map(|id| span_tree(spans, Some(id))).unwrap_or_default());
            node
        })
        .collect()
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

async fn invoke_core_async(
    state: &AppState,
    operation: &'static str,
    payload: String,
) -> Result<String, String> {
    let core = Arc::clone(&state.core);
    tokio::task::spawn_blocking(move || {
        core.invoke(operation, payload.as_bytes())
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                String::from_utf8(bytes).map_err(|_| "Core returned invalid UTF-8".to_string())
            })
    })
    .await
    .map_err(|error| format!("Core operation task failed: {error}"))?
}

fn get_db_conn(state: &AppState) -> Option<Connection> {
    let path = if state.db_path.is_absolute() {
        state.db_path.clone()
    } else {
        state.workspace.join(&state.db_path)
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return None;
        }
    }
    Connection::open(path).ok()
}

fn init_sqlite_audit_table(conn: &Connection) {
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
    )
    .ok();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS issued_api_keys (key_hash TEXT PRIMARY KEY, tenant TEXT NOT NULL, role TEXT NOT NULL, name TEXT NOT NULL, created_at REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS studio_blackboard (key TEXT PRIMARY KEY, author TEXT NOT NULL, preview TEXT NOT NULL, revision INTEGER NOT NULL, timestamp REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS studio_skills (id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL, description TEXT NOT NULL, prompt TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS traces (trace_id TEXT PRIMARY KEY, agent_name TEXT, input_prompt TEXT, start_time REAL, end_time REAL, status TEXT);
         CREATE TABLE IF NOT EXISTS spans (span_id TEXT PRIMARY KEY, trace_id TEXT, parent_id TEXT, name TEXT, entity_type TEXT, input TEXT, output TEXT, output_json TEXT, duration_ms REAL, tokens INTEGER);
         CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id);
         CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);",
    ).ok();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS studio_scores (score_id TEXT PRIMARY KEY, trace_id TEXT NOT NULL, name TEXT NOT NULL, value REAL, comment TEXT, created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_scores_trace_id ON studio_scores(trace_id);").ok();
    let has_hash_version = (|| -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare("PRAGMA table_info(audit_merkle_chain)")?;
        let columns = stmt.query_map([], |row| row.get::<_, String>(1))?;
        Ok(columns
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "hash_version"))
    })()
    .unwrap_or(false);
    if !has_hash_version {
        conn.execute_batch(
            "ALTER TABLE audit_merkle_chain ADD COLUMN hash_version INTEGER NOT NULL DEFAULT 1;",
        )
        .ok();
    }

    conn.execute(
        "CREATE TABLE IF NOT EXISTS tenant_quotas (
            tenant TEXT PRIMARY KEY,
            req_per_min INTEGER NOT NULL,
            updated_at REAL NOT NULL
        )",
        [],
    )
    .ok();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS studio_skill_revisions(revision_id TEXT PRIMARY KEY,skill_id TEXT NOT NULL,name TEXT NOT NULL,version TEXT NOT NULL,description TEXT NOT NULL,prompt TEXT NOT NULL,created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_skill_revisions ON studio_skill_revisions(skill_id,created_at DESC); CREATE TABLE IF NOT EXISTS studio_scores(score_id TEXT PRIMARY KEY,trace_id TEXT NOT NULL,name TEXT NOT NULL,value REAL,value_json TEXT,comment TEXT,created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_scores_trace_id ON studio_scores(trace_id); CREATE TABLE IF NOT EXISTS studio_trace_sessions(trace_id TEXT PRIMARY KEY,session_id TEXT NOT NULL); CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id); CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);").ok();
    let has_score_value_json = conn
        .prepare("PRAGMA table_info(studio_scores)")
        .ok()
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .ok()
                .map(|rows| rows.flatten().any(|name| name == "value_json"))
        })
        .unwrap_or(false);
    if !has_score_value_json {
        conn.execute_batch("ALTER TABLE studio_scores ADD COLUMN value_json TEXT;")
            .ok();
    }
    let has_span_start = conn
        .prepare("PRAGMA table_info(spans)")
        .ok()
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .ok()
                .map(|rows| rows.flatten().any(|name| name == "start_time"))
        })
        .unwrap_or(false);
    if !has_span_start {
        conn.execute_batch("ALTER TABLE spans ADD COLUMN start_time REAL;")
            .ok();
    }
}

fn load_persisted_control_state(state: &AppState) {
    let Some(conn) = get_db_conn(state) else {
        return;
    };
    init_sqlite_audit_table(&conn);
    for skill in state.skills.read().values() {
        conn.execute("INSERT OR IGNORE INTO studio_skills (id,name,version,description,prompt) VALUES (?1,?2,?3,?4,?5)", params![skill.id, skill.name, skill.version, skill.description, skill.prompt]).ok();
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT id,name,version,description,prompt FROM studio_skills")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok(SkillRegistryEntry {
                id: row.get(0)?,
                name: row.get(1)?,
                version: row.get(2)?,
                description: row.get(3)?,
                prompt: row.get(4)?,
            })
        }) {
            let loaded: Vec<_> = rows.flatten().collect();
            let mut skills = state.skills.write();
            for skill in loaded {
                skills.insert(skill.id.clone(), skill);
            }
        }
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT key,author,preview,revision,timestamp FROM studio_blackboard")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok(BlackboardEntry {
                key: row.get(0)?,
                author: row.get(1)?,
                preview: row.get(2)?,
                revision: row.get::<_, i64>(3)?.max(0) as u64,
                timestamp: row.get(4)?,
            })
        }) {
            let mut blackboard = state.blackboard.write();
            for entry in rows.flatten() {
                blackboard.insert(entry.key.clone(), entry);
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare("SELECT key_hash,tenant,role FROM issued_api_keys") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) {
            let mut keys = state.api_keys.write();
            for (hash, tenant, role) in rows.flatten() {
                keys.insert(hash, (tenant, UserRole::from_str(&role)));
            }
        }
    };
}

fn discover_workspace_skills(state: &AppState) {
    let mut pending = vec![state.workspace.clone()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') && name != "target" && name != "node_modules" {
                    pending.push(path);
                }
            } else if entry.file_name() == "SKILL.md" {
                let Ok(prompt) = std::fs::read_to_string(&path) else {
                    continue;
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
                let _ = persist_skill(state, &skill);
                state.skills.write().insert(id, skill);
            }
        }
    }
}

fn persist_skill(state: &AppState, skill: &SkillRegistryEntry) -> bool {
    if let Some(conn) = get_db_conn(state) {
        init_sqlite_audit_table(&conn);
        return conn.execute("INSERT INTO studio_skills (id,name,version,description,prompt) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET name=?2,version=?3,description=?4,prompt=?5", params![skill.id, skill.name, skill.version, skill.description, skill.prompt]).is_ok();
    }
    false
}

fn persist_blackboard_entry(state: &AppState, entry: &BlackboardEntry) -> bool {
    if let Some(conn) = get_db_conn(state) {
        init_sqlite_audit_table(&conn);
        return conn.execute("INSERT INTO studio_blackboard (key,author,preview,revision,timestamp) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(key) DO UPDATE SET author=excluded.author,preview=excluded.preview,revision=excluded.revision,timestamp=excluded.timestamp WHERE excluded.revision > studio_blackboard.revision", params![entry.key, entry.author, entry.preview, entry.revision as i64, entry.timestamp]).is_ok();
    }
    false
}

fn persist_api_key(state: &AppState, key_hash: &str, tenant: &str, role: &str, name: &str) -> bool {
    if let Some(conn) = get_db_conn(state) {
        init_sqlite_audit_table(&conn);
        return conn.execute("INSERT INTO issued_api_keys (key_hash,tenant,role,name,created_at) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(key_hash) DO UPDATE SET tenant=?2,role=?3,name=?4", params![key_hash, tenant, role, name, chrono::Utc::now().timestamp() as f64]).is_ok();
    }
    false
}

fn append_persistent_audit_event(state: &AppState, event_type: &str, details: Value) -> bool {
    if let Some(mut conn) = get_db_conn(state) {
        init_sqlite_audit_table(&conn);
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(_) => return false,
        };
        if verify_persistent_audit_chain(&tx).is_err() {
            return false;
        }

        let (last_seq, last_hash): (u64, String) = tx
            .query_row(
                "SELECT sequence, entry_hash FROM audit_merkle_chain ORDER BY sequence DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or((0, "0000000000000000000000000000000000000000000000000000000000000000".to_string()));

        let seq = last_seq + 1;
        let now = chrono::Utc::now().timestamp() as f64;

        let mut hasher = Sha256::new();
        hasher.update(last_hash.as_bytes());
        hasher.update(seq.to_be_bytes());
        hasher.update(event_type.as_bytes());
        hasher.update(now.to_bits().to_be_bytes());
        hasher.update(details.to_string().as_bytes());
        let entry_hash = hex::encode(hasher.finalize());

        if tx.execute(
            "INSERT INTO audit_merkle_chain (sequence, timestamp, event_type, prev_hash, entry_hash, payload_json, hash_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 2)",
            params![seq, now, event_type, last_hash, entry_hash, details.to_string()],
        ).is_ok() {
            return tx.commit().is_ok();
        }
    }
    false
}

fn verify_persistent_audit_chain(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT sequence, timestamp, event_type, prev_hash, entry_hash, payload_json, hash_version FROM audit_merkle_chain ORDER BY sequence ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut previous_hash =
        "0000000000000000000000000000000000000000000000000000000000000000".to_string();
    for (expected_sequence, row) in (1_u64..).zip(rows) {
        let (sequence, timestamp, event_type, prev_hash, entry_hash, payload, version) =
            row.map_err(|e| e.to_string())?;
        if sequence != expected_sequence || prev_hash != previous_hash {
            return Err(format!("audit chain link mismatch at sequence {sequence}"));
        }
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
        if hex::encode(hasher.finalize()) != entry_hash {
            return Err(format!("audit entry hash mismatch at sequence {sequence}"));
        }
        previous_hash = entry_hash;
    }
    Ok(())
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
                key_prefix: key.chars().take(12).collect(),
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

pub async fn handle_request(
    req: Request<Incoming>,
    state: Arc<AppState>,
) -> Result<
    Response<http_body_util::combinators::BoxBody<hyper::body::Bytes, Infallible>>,
    Infallible,
> {
    use http_body_util::BodyExt;
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let uri_query = req.uri().query().unwrap_or("").to_string();
    let headers = req.headers().clone();

    if method == Method::OPTIONS {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(
                "access-control-allow-methods",
                "GET, POST, OPTIONS, PUT, DELETE",
            )
            .header(
                "access-control-allow-headers",
                "Content-Type, Authorization, X-Ish-Tenant, X-Ish-Key",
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
        let (trace_count, span_count) = if let Some(conn) = get_db_conn(&state) {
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
        let audit_count = if let Some(conn) = get_db_conn(&state) {
            conn.query_row("SELECT COUNT(*) FROM audit_merkle_chain", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
        } else {
            0
        };

        let prometheus_body = format!(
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
        );
        return Ok(text_response(
            StatusCode::OK,
            "text/plain; version=0.0.4; charset=utf-8",
            prometheus_body,
        ));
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
    let max_body_bytes = state.settings.max_body_bytes;
    let mut incoming = req.into_body();
    let mut body_bytes = Vec::new();
    while let Some(frame) = incoming.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Failed to read request body"}),
                ))
            }
        };
        if let Some(data) = frame.data_ref() {
            if body_bytes.len().saturating_add(data.len()) > max_body_bytes {
                return Ok(json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({"ok": false, "error": format!("Request body exceeds the {max_body_bytes} byte limit"), "max_body_bytes": max_body_bytes}),
                ));
            }
            body_bytes.extend_from_slice(data);
        }
    }

    if path == "/api/status" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let db_active = get_db_conn(&state).is_some();
        let (trace_count, span_count) = if let Some(conn) = get_db_conn(&state) {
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

        let crypto_info_str = invoke_core_async(&state, "crypto.info", "{}".into())
            .await
            .unwrap_or_default();
        let crypto_val: Value = serde_json::from_str(&crypto_info_str).unwrap_or(json!({}));

        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "status": "online",
                "version": env!("CARGO_PKG_VERSION"),
                "abi_version": state.core.abi_version(),
                "workspace": state.workspace.to_string_lossy(),
                "db_active": db_active,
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
        let (tokens, traces, passed, failed, cost, usage, models, agents, volume, scores) =
            if let Some(conn) = get_db_conn(&state) {
                let traces=conn.query_row("SELECT COUNT(*) FROM traces WHERE (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0)).unwrap_or(0);
                let passed=conn.query_row("SELECT COUNT(*) FROM traces WHERE lower(COALESCE(status,'')) IN ('passed','completed') AND (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0)).unwrap_or(0);
                let failed=conn.query_row("SELECT COUNT(*) FROM traces WHERE lower(COALESCE(status,'')) IN ('error','failed') AND (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0)).unwrap_or(0);
                let tokens=conn.query_row("SELECT COALESCE(SUM(COALESCE(s.tokens,CAST(json_extract(s.output_json,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(s.output_json,'$.total_tokens') AS INTEGER))),0) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2)",params![after,before],|r|r.get::<_,i64>(0)).unwrap_or(0).max(0) as u64;
                let cost=conn.query_row("SELECT COALESCE(SUM(COALESCE(CAST(json_extract(s.output_json,'$.cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.estimated_cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.usage.estimated_cost_usd') AS REAL))),0) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2)",params![after,before],|r|r.get::<_,f64>(0)).unwrap_or(0.0);
                let usage=conn.query_row("SELECT COALESCE(SUM(CAST(COALESCE(json_extract(s.output_json,'$.prompt_tokens'),json_extract(s.output_json,'$.usage.prompt_tokens')) AS INTEGER)),0),COALESCE(SUM(CAST(COALESCE(json_extract(s.output_json,'$.completion_tokens'),json_extract(s.output_json,'$.usage.completion_tokens')) AS INTEGER)),0),COALESCE(SUM(CAST(COALESCE(json_extract(s.output_json,'$.cached_prompt_tokens'),json_extract(s.output_json,'$.usage.cached_prompt_tokens')) AS INTEGER)),0),COALESCE(SUM(CAST(COALESCE(json_extract(s.output_json,'$.reasoning_tokens'),json_extract(s.output_json,'$.usage.reasoning_tokens')) AS INTEGER)),0) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2)",params![after,before],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))).unwrap_or((0,0,0,0));
                let models=conn.prepare("SELECT COALESCE(json_extract(s.output_json,'$.model'),json_extract(s.output_json,'$.usage.model'),'unknown'),SUM(COALESCE(s.tokens,CAST(json_extract(s.output_json,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(s.output_json,'$.total_tokens') AS INTEGER),0)),SUM(COALESCE(CAST(json_extract(s.output_json,'$.cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.usage.estimated_cost_usd') AS REAL),0)) FROM spans s JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2) GROUP BY 1 ORDER BY 2 DESC").ok().and_then(|mut q|q.query_map(params![after,before],|r|Ok(json!({"model":r.get::<_,String>(0)?,"tokens":r.get::<_,i64>(1)?,"cost_usd":r.get::<_,f64>(2)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default();
                let agents=conn.prepare("WITH per_trace AS (SELECT t.trace_id,COALESCE(t.agent_name,'unknown') agent,lower(COALESCE(t.status,'')) status,COALESCE(t.end_time-t.start_time,0)*1000 latency,COALESCE(SUM(COALESCE(s.tokens,CAST(json_extract(s.output_json,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(s.output_json,'$.total_tokens') AS INTEGER),0)),0) tokens,COALESCE(SUM(COALESCE(CAST(json_extract(s.output_json,'$.cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.estimated_cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.usage.estimated_cost_usd') AS REAL),0)),0) cost FROM traces t LEFT JOIN spans s USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2) GROUP BY t.trace_id) SELECT agent,COUNT(*),SUM(CASE WHEN status IN ('passed','completed') THEN 1 ELSE 0 END),SUM(CASE WHEN status IN ('failed','error') THEN 1 ELSE 0 END),AVG(latency),SUM(tokens),SUM(cost) FROM per_trace GROUP BY agent ORDER BY COUNT(*) DESC").ok().and_then(|mut q|q.query_map(params![after,before],|r|Ok(json!({"agent_name":r.get::<_,String>(0)?,"traces":r.get::<_,i64>(1)?,"passed":r.get::<_,i64>(2)?,"failed":r.get::<_,i64>(3)?,"mean_latency_ms":r.get::<_,f64>(4)?,"tokens":r.get::<_,i64>(5)?,"cost_usd":r.get::<_,f64>(6)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default();
                let volume=conn.prepare("SELECT CAST(start_time/3600 AS INTEGER)*3600,COUNT(*),COALESCE(SUM((SELECT SUM(COALESCE(s.tokens,CAST(json_extract(s.output_json,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(s.output_json,'$.total_tokens') AS INTEGER),0)) FROM spans s WHERE s.trace_id=t.trace_id)),0) FROM traces t WHERE start_time IS NOT NULL AND (?1 IS NULL OR start_time>=?1) AND (?2 IS NULL OR start_time<=?2) GROUP BY 1 ORDER BY 1").ok().and_then(|mut q|q.query_map(params![after,before],|r|Ok(json!({"bucket_start":r.get::<_,i64>(0)?,"traces":r.get::<_,i64>(1)?,"tokens":r.get::<_,i64>(2)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default();
                let scores=conn.prepare("SELECT COALESCE(t.agent_name,'unknown'),COUNT(*),AVG(sc.value) FROM studio_scores sc JOIN traces t USING(trace_id) WHERE (?1 IS NULL OR t.start_time>=?1) AND (?2 IS NULL OR t.start_time<=?2) GROUP BY 1 ORDER BY 2 DESC").ok().and_then(|mut q|q.query_map(params![after,before],|r|Ok(json!({"agent_name":r.get::<_,String>(0)?,"score_count":r.get::<_,i64>(1)?,"mean_score":r.get::<_,Option<f64>>(2)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default();
                (
                    tokens, traces, passed, failed, cost, usage, models, agents, volume, scores,
                )
            } else {
                (
                    0,
                    0,
                    0,
                    0,
                    0.0,
                    (0, 0, 0, 0),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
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
        let Some(conn) = get_db_conn(&state) else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Database unavailable"}),
            ));
        };
        let matching_keys = conn
            .query_row(
                "SELECT COUNT(*) FROM issued_api_keys WHERE substr(key_hash,1,length(?1))=?1",
                [hash.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0);
        if matching_keys != 1 {
            return Ok(json_response(
                if matching_keys == 0 {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::CONFLICT
                },
                json!({"ok":false,"error":"Key prefix must match exactly one issued key"}),
            ));
        }
        let matching_hash: String = conn
            .query_row(
                "SELECT key_hash FROM issued_api_keys WHERE substr(key_hash,1,length(?1))=?1",
                [hash.as_str()],
                |row| row.get(0),
            )
            .unwrap_or_default();
        if !append_persistent_audit_event(
            &state,
            "API_KEY_REVOKED",
            json!({"key_hash":hash,"tenant":auth.tenant}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Audit storage unavailable"}),
            ));
        }
        let changed = conn
            .execute(
                "DELETE FROM issued_api_keys WHERE substr(key_hash,1,length(?1))=?1",
                [hash.as_str()],
            )
            .unwrap_or(0);
        if changed == 1 {
            state.api_keys.write().remove(&matching_hash);
        }
        return Ok(json_response(
            if changed == 1 {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            },
            json!({"ok":changed==1}),
        ));
    }
    if path == "/api/auth/keys" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let keys = if let Some(conn) = get_db_conn(&state) {
            let mut s=conn.prepare("SELECT substr(key_hash,1,12),tenant,role,name,created_at FROM issued_api_keys ORDER BY created_at DESC").ok();
            s.as_mut().and_then(|s|s.query_map([],|r|Ok(json!({"key_hash_prefix":r.get::<_,String>(0)?,"tenant":r.get::<_,String>(1)?,"role":r.get::<_,String>(2)?,"name":r.get::<_,String>(3)?,"created_at":r.get::<_,f64>(4)?}))).ok().map(|rows|rows.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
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
        let list: Vec<SkillRegistryEntry> = skills.values().cloned().collect();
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
        let val: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
        let revision = val.get("revision_id").and_then(Value::as_str).unwrap_or("");
        let Some(conn) = get_db_conn(&state) else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Database unavailable"}),
            ));
        };
        let old=conn.query_row("SELECT name,version,description,prompt FROM studio_skill_revisions WHERE revision_id=?1 AND skill_id=?2",params![revision,id.as_str()],|r|Ok(SkillRegistryEntry{id:id.clone(),name:r.get(0)?,version:r.get(1)?,description:r.get(2)?,prompt:r.get(3)?}));
        let Ok(mut skill) = old else {
            return Ok(json_response(
                StatusCode::NOT_FOUND,
                json!({"ok":false,"error":"Skill revision not found"}),
            ));
        };
        if let Some(current) = state.skills.read().get(&id).cloned() {
            conn.execute("INSERT INTO studio_skill_revisions(revision_id,skill_id,name,version,description,prompt,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![uuid::Uuid::new_v4().to_string(),id,current.name,current.version,current.description,current.prompt,chrono::Utc::now().timestamp() as f64]).ok();
            skill.version = format!("{}-rollback", skill.version);
        }
        if !persist_skill(&state, &skill) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Failed to persist rollback"}),
            ));
        }
        state.skills.write().insert(id.clone(), skill.clone());
        append_persistent_audit_event(
            &state,
            "SKILL_ROLLED_BACK",
            json!({"skill_id":id,"revision_id":revision,"tenant":auth.tenant}),
        );
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"skill":skill}),
        ));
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
            let Some(conn) = get_db_conn(&state) else {
                return Ok(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"ok":false,"error":"Database unavailable"}),
                ));
            };
            if !append_persistent_audit_event(
                &state,
                "SKILL_DELETED",
                json!({"id":id_from_path,"tenant":auth.tenant}),
            ) {
                return Ok(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"ok":false,"error":"Audit storage unavailable"}),
                ));
            }
            conn.execute(
                "DELETE FROM studio_skills WHERE id=?1",
                [id_from_path.as_str()],
            )
            .ok();
            state.skills.write().remove(&id_from_path);
            return Ok(json_response(
                StatusCode::OK,
                json!({"ok":true,"id":id_from_path}),
            ));
        }
        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":"Invalid JSON body"}),
                ))
            }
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
        let Some(conn) = get_db_conn(&state) else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Database unavailable"}),
            ));
        };
        init_sqlite_audit_table(&conn);
        if let Some(old) = state.skills.read().get(&id).cloned() {
            conn.execute("INSERT INTO studio_skill_revisions(revision_id,skill_id,name,version,description,prompt,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![uuid::Uuid::new_v4().to_string(),id,old.name,old.version,old.description,old.prompt,chrono::Utc::now().timestamp() as f64]).ok();
            if val.get("version").is_none() {
                skill.version = format!("{}+1", old.version);
            }
        }
        if !persist_skill(&state, &skill) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Skill persistence failed"}),
            ));
        }
        state.skills.write().insert(id.clone(), skill.clone());
        append_persistent_audit_event(&state, "SKILL_SAVED", json!({"id":id,"tenant":auth.tenant}));
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"skill":skill}),
        ));
    }
    if path.starts_with("/api/skills/") && path.ends_with("/revisions") && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/skills/", "/revisions");
        let revisions = if let Some(conn) = get_db_conn(&state) {
            let mut s=conn.prepare("SELECT revision_id,version,prompt,created_at FROM studio_skill_revisions WHERE skill_id=?1 ORDER BY created_at DESC").ok();
            s.as_mut().and_then(|s|s.query_map([id.as_str()],|r|Ok(json!({"revision_id":r.get::<_,String>(0)?,"version":r.get::<_,String>(1)?,"prompt":r.get::<_,String>(2)?,"created_at":r.get::<_,f64>(3)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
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

        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Request body must be a JSON object"}),
                ))
            }
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid JSON body"}),
                ))
            }
        };
        let id = val.get("id").and_then(Value::as_str).unwrap_or("");
        let content = val.get("content").and_then(Value::as_str).unwrap_or("");

        if id.is_empty() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Missing skill id"}),
            ));
        }

        if !append_persistent_audit_event(
            &state,
            "SKILL_PROMPT_COMMIT_REQUESTED",
            json!({"skill_id": id, "tenant": auth.tenant, "bytes": content.len()}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Audit storage is unavailable; skill update was not applied"}),
            ));
        }
        let _updated_skill = {
            let mut skills = state.skills.write();
            let Some(mut skill) = skills.get(id).cloned() else {
                return Ok(json_response(
                    StatusCode::NOT_FOUND,
                    json!({"ok": false, "error": "Unknown skill id"}),
                ));
            };
            skill.prompt = content.to_string();
            let rev_num: u32 = skill
                .version
                .trim_start_matches('v')
                .split('.')
                .next_back()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            skill.version = format!("v1.0.{}", rev_num.saturating_add(1));
            if !persist_skill(&state, &skill) {
                return Ok(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"ok": false, "error": "Failed to persist skill update"}),
                ));
            }
            skills.insert(id.to_string(), skill.clone());
            skill
        };

        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "id": id, "action": "committed"}),
        ));
    }

    if path == "/api/audit" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        if let Some(conn) = get_db_conn(&state) {
            init_sqlite_audit_table(&conn);
            let verification = verify_persistent_audit_chain(&conn);
            let mut stmt = conn
                .prepare("SELECT sequence, timestamp, event_type, prev_hash, entry_hash, payload_json FROM (SELECT sequence, timestamp, event_type, prev_hash, entry_hash, payload_json FROM audit_merkle_chain ORDER BY sequence DESC LIMIT 100) ORDER BY sequence ASC")
                .unwrap();
            let rows = stmt
                .query_map([], |row| {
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
                .unwrap();

            let mut chain = Vec::new();
            for r in rows.flatten() {
                chain.push(r);
            }
            return Ok(json_response(
                StatusCode::OK,
                json!({"ok": true, "chain": chain, "integrity_valid": verification.is_ok(), "integrity_error": verification.err()}),
            ));
        }
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "chain": [], "integrity_valid": true, "integrity_error": null}),
        ));
    }

    if path == "/api/tenants/quotas" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let quotas_map = state.tenant_quotas.read().clone();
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

        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Request body must be a JSON object"}),
                ))
            }
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid JSON body"}),
                ))
            }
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

        if !append_persistent_audit_event(
            &state,
            "TENANT_QUOTA_CHANGE_REQUESTED",
            json!({"configured_by": auth.key_prefix, "target_tenant": tenant, "new_req_per_min": req_per_min}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Audit storage is unavailable; quota update was not applied"}),
            ));
        }

        // Persist before exposing the updated in-memory quota.
        let Some(conn) = get_db_conn(&state) else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Unable to open quota database"}),
            ));
        };
        init_sqlite_audit_table(&conn);
        let now = chrono::Utc::now().timestamp() as f64;
        if conn.execute(
            "INSERT INTO tenant_quotas (tenant, req_per_min, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(tenant) DO UPDATE SET req_per_min = ?2, updated_at = ?3",
            params![tenant, req_per_min as i64, now],
        ).is_err() {
            return Ok(json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"ok": false, "error": "Quota request was audited but could not be persisted"})));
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

        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Request body must be a JSON object"}),
                ))
            }
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid JSON body"}),
                ))
            }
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
        let tenant = val
            .get("tenant")
            .and_then(Value::as_str)
            .filter(|tenant| !tenant.trim().is_empty())
            .unwrap_or("default")
            .trim()
            .to_string();
        let new_key = format!("ish_live_{}_{}", role_str, uuid::Uuid::new_v4().simple());

        let mut hasher = Sha256::new();
        hasher.update(new_key.as_bytes());
        let hash = hex::encode(hasher.finalize());

        if !append_persistent_audit_event(
            &state,
            "API_KEY_ISSUE_REQUESTED",
            json!({"name": name, "tenant": tenant, "role": role_str, "key_prefix": &new_key[..12]}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Audit storage is unavailable; API key was not issued"}),
            ));
        }
        if !persist_api_key(&state, &hash, &tenant, role_str, name) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Failed to persist API key"}),
            ));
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
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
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
            let trace_tokens_sql = "COALESCE(tokens, json_extract(output_json,'$.usage.total_tokens'), json_extract(output_json,'$.total_tokens'), 0)";
            let where_sql = format!("(?1='' OR trace_id LIKE '%'||?1||'%' OR COALESCE(agent_name,'') LIKE '%'||?1||'%' OR COALESCE(input_prompt,'') LIKE '%'||?1||'%' OR trace_id IN (SELECT trace_id FROM spans WHERE COALESCE(input,'') LIKE '%'||?1||'%' OR COALESCE(output,'') LIKE '%'||?1||'%')) AND (?2='' OR agent_name=?2) AND (?3='' OR lower(status)=lower(?3)) AND (?4 IS NULL OR start_time>=?4) AND (?5 IS NULL OR start_time<=?5) AND (COALESCE(end_time-start_time,0)*1000)>=?6 AND COALESCE((SELECT SUM({trace_tokens_sql}) FROM spans s WHERE s.trace_id=traces.trace_id),0)>=?7");
            let total: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM traces WHERE {where_sql}"),
                    params![
                        search,
                        agent,
                        status,
                        start_after,
                        start_before,
                        duration,
                        tokens
                    ],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let order = match sort { "duration"=>"(COALESCE(end_time-start_time,0)) DESC", "tokens"=>"(SELECT COALESCE(SUM(COALESCE(tokens,json_extract(output_json,'$.usage.total_tokens'),json_extract(output_json,'$.total_tokens'),0)),0) FROM spans s WHERE s.trace_id=traces.trace_id) DESC", _=>"start_time DESC" };
            let mut stmt = match conn.prepare(&format!("SELECT trace_id, agent_name, input_prompt, start_time, end_time, status, (SELECT COUNT(*) FROM spans s WHERE s.trace_id=traces.trace_id), COALESCE((SELECT SUM(COALESCE(tokens,json_extract(output_json,'$.usage.total_tokens'),json_extract(output_json,'$.total_tokens'),0)) FROM spans s WHERE s.trace_id=traces.trace_id),0), (SELECT output FROM spans s WHERE s.trace_id=traces.trace_id ORDER BY duration_ms DESC LIMIT 1), (SELECT COUNT(*) FROM spans s WHERE s.trace_id=traces.trace_id AND lower(COALESCE(entity_type,''))='model'), (SELECT COUNT(*) FROM spans s WHERE s.trace_id=traces.trace_id AND lower(COALESCE(entity_type,''))='tool'), COALESCE((SELECT SUM(COALESCE(json_extract(output_json,'$.cost_usd'),json_extract(output_json,'$.estimated_cost_usd'),json_extract(output_json,'$.usage.estimated_cost_usd'))) FROM spans s WHERE s.trace_id=traces.trace_id),0) FROM traces WHERE {where_sql} AND (?8='' OR start_time < (SELECT start_time FROM traces WHERE trace_id=?8)) ORDER BY {order} LIMIT ?9 OFFSET ?10")) {
                Ok(stmt) => stmt,
                Err(_) => return Ok(json_response(StatusCode::OK, json!({"ok": true, "traces": []}))),
            };
            let rows = match stmt.query_map(params![search,agent,status,start_after,start_before,duration,tokens,cursor,limit as i64,offset as i64], |row| {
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
                Err(_) => {
                    return Ok(json_response(
                        StatusCode::OK,
                        json!({"ok": true, "traces": []}),
                    ))
                }
            };

            let mut traces = Vec::new();
            for r in rows.flatten() {
                traces.push(r);
            }
            let agents = conn
                .prepare("SELECT DISTINCT agent_name FROM traces WHERE agent_name IS NOT NULL AND agent_name<>'' ORDER BY agent_name")
                .ok()
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get::<_, String>(0))
                        .ok()
                        .map(|rows| rows.flatten().collect::<Vec<_>>())
                })
                .unwrap_or_default();
            return Ok(json_response(
                StatusCode::OK,
                json!({"ok": true, "traces": traces, "agents":agents, "total_count":total, "limit":limit, "offset":offset}),
            ));
        }
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok": true, "traces": []}),
        ));
    }

    if path.starts_with("/api/traces/") && path.ends_with("/scores") && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let trace_id = decoded_path_segment(&path, "/api/traces/", "/scores");
        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":"Invalid JSON body"}),
                ))
            }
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
        if let Some(conn) = get_db_conn(&state) {
            init_sqlite_audit_table(&conn);
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM traces WHERE trace_id=?1)",
                    [trace_id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !exists {
                return Ok(json_response(
                    StatusCode::NOT_FOUND,
                    json!({"ok":false,"error":"Trace not found"}),
                ));
            }
            let id = uuid::Uuid::new_v4().to_string();
            let comment = val.get("comment").and_then(Value::as_str).unwrap_or("");
            let value_json =
                serde_json::to_string(score_value.unwrap()).unwrap_or_else(|_| "null".into());
            if conn.execute("INSERT INTO studio_scores(score_id,trace_id,name,value,value_json,comment,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![id,trace_id,name,score,value_json,comment,chrono::Utc::now().timestamp() as f64]).is_ok() { append_persistent_audit_event(&state,"TRACE_SCORED",json!({"trace_id":trace_id,"score":name,"value":score_value,"tenant":auth.tenant})); return Ok(json_response(StatusCode::CREATED,json!({"ok":true,"score_id":id}))); }
        }
        return Ok(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok":false,"error":"Score storage unavailable"}),
        ));
    }
    if path.starts_with("/api/traces/") && path.ends_with("/scores") && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let trace_id = decoded_path_segment(&path, "/api/traces/", "/scores");
        let scores = if let Some(conn) = get_db_conn(&state) {
            init_sqlite_audit_table(&conn);
            let mut st=conn.prepare("SELECT score_id,name,value,comment,created_at,value_json FROM studio_scores WHERE trace_id=?1 ORDER BY created_at DESC").ok();
            st.as_mut().and_then(|s|s.query_map([trace_id.as_str()],|r|{let legacy=r.get::<_,Option<f64>>(2)?.map(|value|json!(value));let value=r.get::<_,Option<String>>(5)?.and_then(|raw|serde_json::from_str::<Value>(&raw).ok()).or(legacy);Ok(json!({"score_id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,"value":value,"comment":r.get::<_,Option<String>>(3)?,"created_at":r.get::<_,f64>(4)?}))}).ok().map(|rows|rows.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"scores":scores}),
        ));
    }
    if path.starts_with("/api/traces/") && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok": false, "error": "System administrator access required"}),
            ));
        }
        let trace_id = decoded_path_segment(&path, "/api/traces/", "");
        if let Some(conn) = get_db_conn(&state) {
            let t_res = conn.query_row(
                "SELECT trace_id, agent_name, input_prompt, start_time, end_time, status FROM traces WHERE trace_id = ?",
                [trace_id.as_str()],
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
                let mut span_stmt = match conn.prepare("SELECT span_id, trace_id, parent_id, name, entity_type, input, output, output_json, duration_ms, tokens, start_time FROM spans WHERE trace_id = ? ORDER BY span_id ASC") {
                    Ok(stmt) => stmt,
                    Err(_) => {
                        trace_obj["spans"] = json!([]);
                        return Ok(json_response(StatusCode::OK, json!({"ok": true, "trace": trace_obj})));
                    }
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
                    Err(_) => {
                        trace_obj["spans"] = json!([]);
                        return Ok(json_response(
                            StatusCode::OK,
                            json!({"ok": true, "trace": trace_obj}),
                        ));
                    }
                };

                let mut spans = Vec::new();
                for sr in span_rows.flatten() {
                    spans.push(sr);
                }
                trace_obj["spans"] = json!(spans);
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
                    trace_obj["spans"].as_array().unwrap_or(&Vec::new()),
                    None
                ));
                init_sqlite_audit_table(&conn);
                let scores:Vec<Value> = conn.prepare("SELECT score_id,name,value,comment,created_at,value_json FROM studio_scores WHERE trace_id=?1 ORDER BY created_at DESC").ok().and_then(|mut s|s.query_map([trace_id.as_str()],|r|{let legacy=r.get::<_,Option<f64>>(2)?.map(|value|json!(value));let value=r.get::<_,Option<String>>(5)?.and_then(|raw|serde_json::from_str::<Value>(&raw).ok()).or(legacy);Ok(json!({"score_id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,"value":value,"comment":r.get::<_,Option<String>>(3)?,"created_at":r.get::<_,f64>(4)?}))}).ok().map(|rows|rows.flatten().collect())).unwrap_or_default();
                trace_obj["scores"] = json!(scores);
                let session_messages:Vec<Value> = conn.prepare("SELECT m.role,m.content,m.tool_calls_json,m.tool_call_id,m.name,m.created_at FROM session_messages m JOIN studio_trace_sessions t ON t.session_id=m.session_id WHERE t.trace_id=?1 ORDER BY m.created_at").ok().and_then(|mut s|s.query_map([trace_id.as_str()],|r|Ok(json!({"role":r.get::<_,Option<String>>(0)?,"content":r.get::<_,Option<String>>(1)?,"tool_calls":r.get::<_,Option<String>>(2)?,"tool_call_id":r.get::<_,Option<String>>(3)?,"name":r.get::<_,Option<String>>(4)?,"created_at":r.get::<_,Option<f64>>(5)?}))).ok().map(|r|r.flatten().collect())).unwrap_or_default();
                trace_obj["session_messages"] = json!(session_messages);
                let checkpoint=conn.query_row("SELECT revision,sequence,status,state_json,state_sha256,updated_at FROM runner_checkpoints WHERE run_id=?1",[trace_id],|r|Ok(json!({"revision":r.get::<_,i64>(0)?,"sequence":r.get::<_,i64>(1)?,"status":r.get::<_,String>(2)?,"state":r.get::<_,String>(3)?,"state_sha256":r.get::<_,String>(4)?,"updated_at":r.get::<_,f64>(5)?}))).ok();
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
            }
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
        let entries: Vec<Value> = bb.values().filter(|entry|needle.is_empty()||entry.key.contains(&needle)||entry.preview.contains(&needle)).map(|e|json!({"key":e.key,"author":e.author,"value":serde_json::from_str::<Value>(&e.preview).unwrap_or(Value::String(e.preview.clone())),"preview":e.preview,"revision":e.revision,"timestamp":e.timestamp})).collect();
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

        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Request body must be a JSON object"}),
                ))
            }
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid JSON body"}),
                ))
            }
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

        let mut bb = state.blackboard.write();
        if let Some(expected) = val.get("expected_rev").and_then(Value::as_u64) {
            let current = bb.get(key).map(|e| e.revision).unwrap_or(0);
            if current != expected {
                return Ok(json_response(
                    StatusCode::CONFLICT,
                    json!({"ok":false,"error":"Revision conflict","current_rev":current}),
                ));
            }
        }
        let rev = bb.get(key).map(|e| e.revision + 1).unwrap_or(1);
        let now = chrono::Utc::now().timestamp() as f64;
        let entry = BlackboardEntry {
            key: key.to_string(),
            author: author.to_string(),
            preview,
            revision: rev,
            timestamp: now,
        };
        if !append_persistent_audit_event(
            &state,
            "BLACKBOARD_WRITE_REQUESTED",
            json!({"key": key, "author": author, "rev": rev, "tenant": auth.tenant}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Audit storage is unavailable; blackboard update was not applied"}),
            ));
        }
        if !persist_blackboard_entry(&state, &entry) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Failed to persist blackboard entry"}),
            ));
        }
        bb.insert(key.to_string(), entry.clone());
        drop(bb);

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
        if !append_persistent_audit_event(
            &state,
            "BLACKBOARD_DELETED",
            json!({"key":key,"tenant":auth.tenant}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Audit storage unavailable"}),
            ));
        }
        if let Some(conn) = get_db_conn(&state) {
            conn.execute("DELETE FROM studio_blackboard WHERE key=?1", [&key])
                .ok();
        }
        state.blackboard.write().remove(&key);
        return Ok(json_response(StatusCode::OK, json!({"ok":true,"key":key})));
    }

    if path == "/api/decide" && method == Method::POST {
        let mut decision_payload: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value) => value,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid JSON body"}),
                ))
            }
        };
        if !decision_payload.is_object() {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Request body must be a JSON object"}),
            ));
        }
        let decision_limit = state.settings.decisions_rate_limit;
        let decision_bucket = format!("decisions:{}", auth.tenant);
        if !state
            .rate_limiter
            .write()
            .check_and_record(&decision_bucket, decision_limit)
        {
            return Ok(json_response(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"ok": false, "error": "Decision request rate limit exceeded", "limit_per_minute": decision_limit}),
            ));
        }
        if decision_payload
            .get("api_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            let provider = decision_payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("openai");
            let key = state.settings.provider_api_key(provider);
            if let Some(key) = key {
                if !is_system_admin(&auth) {
                    return Ok(json_response(
                        StatusCode::FORBIDDEN,
                        json!({"ok": false, "error": "A system administrator credential is required to use the server-configured provider key"}),
                    ));
                }
                decision_payload["api_key"] = Value::String(key);
            }
        }
        if !append_persistent_audit_event(
            &state,
            "DECISION_REQUESTED",
            json!({"tenant": auth.tenant, "provider": decision_payload.get("provider"), "model": decision_payload.get("model")}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "Audit storage is unavailable; decision request was not sent"}),
            ));
        }
        let req_str = decision_payload.to_string();
        let invoke_res = match invoke_core_async(&state, "model.decide", req_str).await {
            Ok(response) => response,
            Err(error) => {
                return Ok(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"ok": false, "error": error}),
                ));
            }
        };
        let parsed: Value = match serde_json::from_str(&invoke_res) {
            Ok(value) => value,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({"ok": false, "error": "Core returned invalid JSON"}),
                ))
            }
        };
        if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
            return Ok(json_response(StatusCode::UNPROCESSABLE_ENTITY, parsed));
        }
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) || parsed.get("data").is_none() {
            return Ok(json_response(
                StatusCode::BAD_GATEWAY,
                json!({"ok": false, "error": "Core returned an invalid Decisions API response"}),
            ));
        }
        return Ok(json_response(StatusCode::OK, parsed));
    }

    if path == "/api/policy/test-mask" && method == Method::POST {
        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Request body must be a JSON object"}),
                ))
            }
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "Invalid JSON body"}),
                ))
            }
        };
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

    if path == "/api/sessions" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let sessions = if let Some(conn) = get_db_conn(&state) {
            let mut s=conn.prepare("SELECT session_id,COUNT(*),MAX(created_at) FROM session_messages GROUP BY session_id ORDER BY MAX(created_at) DESC").ok();
            s.as_mut().and_then(|s|s.query_map([],|r|Ok(json!({"session_id":r.get::<_,String>(0)?,"message_count":r.get::<_,i64>(1)?,"updated_at":r.get::<_,Option<f64>>(2)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"sessions":sessions}),
        ));
    }
    if path.starts_with("/api/sessions/") && path.ends_with("/fork") && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let source_id = decoded_path_segment(&path, "/api/sessions/", "/fork");
        let forked_id = uuid::Uuid::new_v4().to_string();
        if let Some(conn) = get_db_conn(&state) {
            let copied = conn.execute(
                "INSERT INTO session_messages(session_id,role,content,tool_calls_json,tool_call_id,name,created_at) SELECT ?1,role,content,tool_calls_json,tool_call_id,name,created_at FROM session_messages WHERE session_id=?2",
                params![forked_id, source_id],
            ).unwrap_or(0);
            if copied == 0 {
                return Ok(json_response(
                    StatusCode::NOT_FOUND,
                    json!({"ok":false,"error":"Session not found or empty"}),
                ));
            }
            append_persistent_audit_event(
                &state,
                "SESSION_FORKED",
                json!({"source_session_id":source_id,"session_id":forked_id,"message_count":copied,"tenant":auth.tenant}),
            );
            return Ok(json_response(
                StatusCode::CREATED,
                json!({"ok":true,"source_session_id":source_id,"session_id":forked_id,"message_count":copied}),
            ));
        }
        return Ok(json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok":false,"error":"Session storage unavailable"}),
        ));
    }
    if path.starts_with("/api/sessions/") && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let id = decoded_path_segment(&path, "/api/sessions/", "");
        let messages = if let Some(conn) = get_db_conn(&state) {
            let mut s=conn.prepare("SELECT role,content,tool_calls_json,tool_call_id,name,created_at FROM session_messages WHERE session_id=?1 ORDER BY created_at").ok();
            s.as_mut().and_then(|s|s.query_map([id.as_str()],|r|Ok(json!({"role":r.get::<_,Option<String>>(0)?,"content":r.get::<_,Option<String>>(1)?,"tool_calls":r.get::<_,Option<String>>(2)?,"tool_call_id":r.get::<_,Option<String>>(3)?,"name":r.get::<_,Option<String>>(4)?,"created_at":r.get::<_,Option<f64>>(5)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        let traces = if let Some(conn) = get_db_conn(&state) {
            conn.prepare("SELECT t.trace_id,t.agent_name,t.input_prompt,t.start_time,t.end_time,t.status FROM traces t JOIN studio_trace_sessions s ON s.trace_id=t.trace_id WHERE s.session_id=?1 ORDER BY t.start_time")
                .ok()
                .and_then(|mut statement| statement.query_map([id.as_str()], |row| Ok(json!({
                    "trace_id": row.get::<_, String>(0)?,
                    "agent_name": row.get::<_, Option<String>>(1)?,
                    "input_prompt": row.get::<_, Option<String>>(2)?,
                    "start_time": row.get::<_, Option<f64>>(3)?,
                    "end_time": row.get::<_, Option<f64>>(4)?,
                    "status": row.get::<_, Option<String>>(5)?,
                }))).ok().map(|rows| rows.flatten().collect::<Vec<_>>()))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"session_id":id,"messages":messages,"traces":traces}),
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
        if let Some(home) = std::env::var_os("HOME") {
            blob_dirs.push(PathBuf::from(home).join(".ish").join("blobs"));
        }
        for directory in blob_dirs {
            let blobs = ish_data_plane::BlobTable::new(Some(directory));
            if let Some(bytes) = blobs.get(&handle) {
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
        let rows = if let Some(conn) = get_db_conn(&state) {
            let mut st = conn.prepare("SELECT s.snapshot_id,s.workflow_id,s.step_name,s.step_key,s.status,s.input_payload,s.output_payload,s.error,s.duration_ms,s.created_at,(SELECT COUNT(*) FROM step_snapshots prior WHERE prior.workflow_id=s.workflow_id AND prior.step_name=s.step_name AND COALESCE(prior.step_key,'')=COALESCE(s.step_key,'') AND substr(prior.snapshot_id,1,20)<>'memoized_replay_hit_' AND prior.created_at<=s.created_at),substr(s.snapshot_id,1,20)='memoized_replay_hit_' FROM step_snapshots s WHERE (?1='' OR s.workflow_id=?1) ORDER BY s.created_at DESC").ok();
            st.as_mut()
                .and_then(|s| {
                    s.query_map([workflow.as_str()], |r| {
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
                    })
                    .ok()
                    .map(|r| r.flatten().collect::<Vec<_>>())
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let claims = if let Some(conn) = get_db_conn(&state) {
            conn.prepare("SELECT workflow_id,step_name,step_key,input_payload,status,output_payload,error,updated_at FROM workflow_step_claims WHERE (?1='' OR workflow_id=?1) ORDER BY updated_at DESC").ok().and_then(|mut q|q.query_map([workflow.as_str()],|r|Ok(json!({"workflow_id":r.get::<_,String>(0)?,"step_name":r.get::<_,String>(1)?,"step_key":r.get::<_,String>(2)?,"input":r.get::<_,String>(3)?,"status":r.get::<_,String>(4)?,"output":r.get::<_,Option<String>>(5)?,"error":r.get::<_,Option<String>>(6)?,"updated_at":r.get::<_,f64>(7)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"workflows":rows,"steps":rows,"claims":claims}),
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
        let rows = if let Some(conn) = get_db_conn(&state) {
            let mut s=conn.prepare("SELECT run_id,revision,sequence,status,state_json,state_sha256,updated_at FROM runner_checkpoints WHERE (?1='' OR run_id=?1) ORDER BY updated_at DESC").ok();
            s.as_mut().and_then(|s|s.query_map([run_id],|r|Ok(json!({"run_id":r.get::<_,String>(0)?,"revision":r.get::<_,i64>(1)?,"sequence":r.get::<_,i64>(2)?,"status":r.get::<_,String>(3)?,"state":r.get::<_,String>(4)?,"state_sha256":r.get::<_,String>(5)? ,"updated_at":r.get::<_,f64>(6)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"checkpoints":rows}),
        ));
    }
    if path == "/api/side-effects" && method == Method::GET {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let rows = if let Some(conn) = get_db_conn(&state) {
            let mut s=conn.prepare("SELECT intent_id,step_id,idempotency_key,tool_name,arguments_json,capability_tier,status,created_at,updated_at,result_json,error_message FROM side_effect_intents ORDER BY created_at DESC").ok();
            s.as_mut().and_then(|s|s.query_map([],|r|Ok(json!({"intent_id":r.get::<_,String>(0)?,"step_id":r.get::<_,Option<String>>(1)?,"idempotency_key":r.get::<_,Option<String>>(2)?,"tool_name":r.get::<_,Option<String>>(3)?,"arguments":r.get::<_,Option<String>>(4)?,"capability_tier":r.get::<_,Option<String>>(5)?,"status":r.get::<_,Option<String>>(6)?,"created_at":r.get::<_,Option<f64>>(7)?,"updated_at":r.get::<_,Option<f64>>(8)?,"result":r.get::<_,Option<String>>(9)?,"error":r.get::<_,Option<String>>(10)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"intents":rows}),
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
        let val: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
        let status = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("reconciled");
        if !append_persistent_audit_event(
            &state,
            "SIDE_EFFECT_RECONCILED",
            json!({"intent_id":id,"status":status,"tenant":auth.tenant}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Audit storage unavailable"}),
            ));
        }
        let changed=get_db_conn(&state).and_then(|c|c.execute("UPDATE side_effect_intents SET status=?1,updated_at=?2 WHERE intent_id=?3 AND status IN ('manual_reconciliation_required','manual_reconciliation_required','uncertain')",params![status,chrono::Utc::now().timestamp() as f64,id]).ok()).unwrap_or(0);
        return Ok(json_response(
            if changed == 1 {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            },
            json!({"ok":changed==1,"intent_id":id,"status":status}),
        ));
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
        let runs = if let Some(conn) = get_db_conn(&state) {
            let mut st=conn.prepare("SELECT run_id,artifact_json,total,passed,failed,input_sha256,report_sha256,created_at FROM evaluation_runs WHERE (?1='' OR run_id=?1) ORDER BY created_at DESC").ok();
            st.as_mut().and_then(|s|s.query_map([id],|r|Ok(json!({"run_id":r.get::<_,String>(0)?,"artifact":r.get::<_,String>(1)?,"total":r.get::<_,i64>(2)?,"passed":r.get::<_,i64>(3)?,"failed":r.get::<_,i64>(4)?,"input_sha256":r.get::<_,String>(5)?,"report_sha256":r.get::<_,String>(6)?,"created_at":r.get::<_,f64>(7)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        let agent_metrics = if let Some(conn) = get_db_conn(&state) {
            let sql="WITH per_trace AS (SELECT t.trace_id,COALESCE(t.agent_name,'unknown') agent,COALESCE(t.end_time-t.start_time,0)*1000 latency,COALESCE(SUM(COALESCE(s.tokens,CAST(json_extract(s.output_json,'$.usage.total_tokens') AS INTEGER),CAST(json_extract(s.output_json,'$.total_tokens') AS INTEGER),0)),0) tokens,COALESCE(SUM(COALESCE(CAST(json_extract(s.output_json,'$.cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.estimated_cost_usd') AS REAL),CAST(json_extract(s.output_json,'$.usage.estimated_cost_usd') AS REAL),0)),0) cost FROM traces t LEFT JOIN spans s USING(trace_id) GROUP BY t.trace_id), ranked AS (SELECT *,ROW_NUMBER() OVER(PARTITION BY agent ORDER BY latency) rn,COUNT(*) OVER(PARTITION BY agent) n FROM per_trace) SELECT agent,COUNT(*),AVG(latency),MIN(CASE WHEN rn>=MAX(1,CAST(n*0.50 AS INTEGER)) THEN latency END),MIN(CASE WHEN rn>=MAX(1,CAST(n*0.95 AS INTEGER)) THEN latency END),AVG(tokens),AVG(cost) FROM ranked GROUP BY agent ORDER BY COUNT(*) DESC";
            conn.prepare(sql).ok().and_then(|mut q|q.query_map([],|r|Ok(json!({"agent_name":r.get::<_,String>(0)?,"traces":r.get::<_,i64>(1)?,"mean_latency_ms":r.get::<_,f64>(2)?,"p50_latency_ms":r.get::<_,f64>(3)?,"p95_latency_ms":r.get::<_,f64>(4)?,"mean_tokens":r.get::<_,f64>(5)?,"mean_cost_usd":r.get::<_,f64>(6)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"runs":runs,"run":runs.first(),"agent_metrics":agent_metrics}),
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
        let rows = if let Some(conn) = get_db_conn(&state) {
            let mut st=conn.prepare("SELECT s.snapshot_id,s.payload_json,s.updated_at,s.revision,COALESCE(c.status,'pending') FROM snapshots s LEFT JOIN approval_resume_claims c USING(snapshot_id) WHERE (?1='' OR s.snapshot_id=?1) ORDER BY s.updated_at DESC").ok();
            st.as_mut().and_then(|s|s.query_map([id.as_str()],|r|Ok(json!({"snapshot_id":r.get::<_,String>(0)?,"payload":serde_json::from_str::<Value>(&r.get::<_,String>(1)?).unwrap_or(Value::Null),"updated_at":r.get::<_,f64>(2)?,"revision":r.get::<_,i64>(3)?,"status":r.get::<_,String>(4)?}))).ok().map(|r|r.flatten().collect::<Vec<_>>())).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(json_response(
            StatusCode::OK,
            json!({"ok":true,"approvals":rows,"approval":rows.first()}),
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
        let val: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
        let decision = val.get("decision").and_then(Value::as_str).unwrap_or("");
        if !matches!(decision, "approve" | "reject") {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({"ok":false,"error":"decision must be approve or reject"}),
            ));
        }
        if !append_persistent_audit_event(
            &state,
            "APPROVAL_RESOLVED",
            json!({"snapshot_id":id,"decision":decision,"note":val.get("note"),"tenant":auth.tenant}),
        ) {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Audit storage unavailable"}),
            ));
        }
        let mut conn = get_db_conn(&state);
        let changed=conn.as_mut().and_then(|c|{let tx=c.transaction().ok()?;let (raw,rev):(String,i64)=tx.query_row("SELECT payload_json,revision FROM snapshots WHERE snapshot_id=?1",[id.as_str()],|r|Ok((r.get(0)?,r.get(1)?))).ok()?;let mut payload:Value=serde_json::from_str(&raw).unwrap_or(json!({}));payload["studio_decision"]=json!({"decision":decision,"note":val.get("note"),"reviewed_at":chrono::Utc::now().timestamp()});tx.execute("UPDATE snapshots SET payload_json=?1,updated_at=?2,revision=revision+1 WHERE snapshot_id=?3 AND revision=?4",params![payload.to_string(),chrono::Utc::now().timestamp() as f64,id,rev]).ok()?;tx.execute("INSERT INTO approval_resume_claims(snapshot_id,snapshot_revision,claim_token,status,updated_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(snapshot_id) DO UPDATE SET snapshot_revision=excluded.snapshot_revision,status=excluded.status,updated_at=excluded.updated_at",params![id,rev+1,uuid::Uuid::new_v4().to_string(),decision,chrono::Utc::now().timestamp() as f64]).ok()?;tx.commit().ok()?;Some(true)}).unwrap_or(false);
        return Ok(json_response(
            if changed {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            },
            json!({"ok":changed,"snapshot_id":id,"decision":decision}),
        ));
    }

    if path == "/api/otel/v1/traces" || path == "/api/public/otel/v1/traces" {
        if method != Method::POST {
            return Ok(json_response(
                StatusCode::METHOD_NOT_ALLOWED,
                json!({"ok":false,"error":"POST required"}),
            ));
        }
        let payload: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":"Invalid OTLP JSON"}),
                ))
            }
        };
        let Some(conn) = get_db_conn(&state) else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok":false,"error":"Database unavailable"}),
            ));
        };
        init_sqlite_audit_table(&conn);
        let mut count = 0;
        if let Some(resources) = payload.get("resourceSpans").and_then(Value::as_array) {
            for resource in resources {
                let agent = resource
                    .pointer("/resource/attributes/0/value/stringValue")
                    .and_then(Value::as_str)
                    .unwrap_or("otel");
                if let Some(scope_spans) = resource
                    .get("scopeSpans")
                    .or_else(|| resource.get("instrumentationLibrarySpans"))
                    .and_then(Value::as_array)
                {
                    for scope in scope_spans {
                        if let Some(spans) = scope.get("spans").and_then(Value::as_array) {
                            for span in spans {
                                let trace_id =
                                    span.get("traceId").and_then(Value::as_str).unwrap_or("");
                                if trace_id.is_empty() {
                                    continue;
                                }
                                let start = span
                                    .get("startTimeUnixNano")
                                    .and_then(Value::as_str)
                                    .and_then(|v| v.parse::<f64>().ok())
                                    .map(|n| n / 1e9)
                                    .unwrap_or(chrono::Utc::now().timestamp() as f64);
                                let end = span
                                    .get("endTimeUnixNano")
                                    .and_then(Value::as_str)
                                    .and_then(|v| v.parse::<f64>().ok())
                                    .map(|n| n / 1e9)
                                    .unwrap_or(start);
                                let id = span
                                    .get("spanId")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("{}-{count}", trace_id));
                                let name =
                                    span.get("name").and_then(Value::as_str).unwrap_or("span");
                                let parent = span
                                    .get("parentSpanId")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty());
                                let attrs = span.get("attributes").cloned().unwrap_or(json!([]));
                                let input = otlp_attribute(&attrs, "gen_ai.prompt")
                                    .or_else(|| otlp_attribute(&attrs, "gen_ai.input.messages"));
                                let output = otlp_attribute(&attrs, "gen_ai.completion")
                                    .or_else(|| otlp_attribute(&attrs, "gen_ai.output.messages"));
                                let numeric = |key: &str| {
                                    otlp_attribute(&attrs, key)
                                        .and_then(|v| {
                                            v.as_u64()
                                                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                        })
                                        .unwrap_or(0)
                                };
                                let prompt_tokens = numeric("gen_ai.usage.input_tokens");
                                let completion_tokens = numeric("gen_ai.usage.output_tokens");
                                let cached_tokens = numeric("gen_ai.usage.cache_read_input_tokens");
                                let reasoning_tokens = numeric("gen_ai.usage.reasoning_tokens");
                                let total_tokens = prompt_tokens.saturating_add(completion_tokens);
                                let model = otlp_attribute(&attrs, "gen_ai.request.model")
                                    .or_else(|| otlp_attribute(&attrs, "gen_ai.response.model"));
                                let provider = otlp_attribute(&attrs, "gen_ai.system");
                                let cost = otlp_attribute(&attrs, "ish.estimated_cost_usd")
                                    .and_then(|v| {
                                        v.as_f64()
                                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                    });
                                let output_json = json!({"model":model,"provider":provider,"prompt_tokens":prompt_tokens,"completion_tokens":completion_tokens,"cached_prompt_tokens":cached_tokens,"reasoning_tokens":reasoning_tokens,"total_tokens":total_tokens,"cost_usd":cost,"attributes":attrs});
                                let input = input.map(|v| {
                                    v.as_str()
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| v.to_string())
                                });
                                let output = output.map(|v| {
                                    v.as_str()
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| v.to_string())
                                });
                                conn.execute("INSERT OR IGNORE INTO traces(trace_id,agent_name,input_prompt,start_time,end_time,status) VALUES(?1,?2,?3,?4,?5,?6)",params![trace_id,agent,input,start,end,if span.pointer("/status/code").and_then(Value::as_i64)==Some(2){"error"}else{"completed"}]).ok();
                                conn.execute(
                                    "UPDATE traces SET start_time=MIN(COALESCE(start_time,?1),?1), end_time=MAX(COALESCE(end_time,?2),?2) WHERE trace_id=?3",
                                    params![start, end, trace_id],
                                )
                                .ok();
                                conn.execute("INSERT OR REPLACE INTO spans(span_id,trace_id,parent_id,name,entity_type,input,output,output_json,duration_ms,tokens,start_time) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",params![id,trace_id,parent,name,if name.to_ascii_lowercase().contains("tool")||otlp_attribute(&attrs,"gen_ai.operation.name").and_then(|v|v.as_str().map(str::to_owned)).as_deref()==Some("execute_tool"){"tool"}else{"model"},input,output,output_json.to_string(),(end-start)*1000.0,total_tokens as i64,start]).ok();
                                if let Some(attributes) = attrs.as_array() {
                                    for attribute in attributes {
                                        let score_name = attribute
                                            .get("key")
                                            .and_then(Value::as_str)
                                            .unwrap_or("");
                                        if score_name.starts_with("ish.score.")
                                            || score_name == "gen_ai.evaluation.score"
                                        {
                                            if let Some(value) =
                                                attribute.get("value").and_then(|v| {
                                                    v.get("doubleValue")
                                                        .or_else(|| v.get("intValue"))
                                                        .or_else(|| v.get("boolValue"))
                                                })
                                            {
                                                let numeric = value
                                                    .as_f64()
                                                    .or_else(|| value.as_u64().map(|n| n as f64))
                                                    .or_else(|| {
                                                        value.as_bool().map(|b| {
                                                            if b {
                                                                1.0
                                                            } else {
                                                                0.0
                                                            }
                                                        })
                                                    });
                                                if let Some(score) = numeric {
                                                    conn.execute("INSERT INTO studio_scores(score_id,trace_id,name,value,comment,created_at) VALUES(?1,?2,?3,?4,'OTLP annotation',?5)",params![uuid::Uuid::new_v4().to_string(),trace_id,score_name,score,chrono::Utc::now().timestamp() as f64]).ok();
                                                }
                                            }
                                        }
                                    }
                                }
                                count += 1;
                            }
                        }
                    }
                }
            }
        }
        return Ok(json_response(
            StatusCode::ACCEPTED,
            json!({"ok":true,"spans_ingested":count}),
        ));
    }

    if (path == "/api/chat" || path == "/api/chat/stream") && method == Method::POST {
        if !is_system_admin(&auth) {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"ok":false,"error":"System administrator access required"}),
            ));
        }
        let val: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(_) => {
                return Ok(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":"Invalid JSON body"}),
                ))
            }
        };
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
        let temp = val
            .get("temperature")
            .and_then(Value::as_f64)
            .unwrap_or(0.2);
        let api_key = val
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                if is_system_admin(&auth) {
                    state.settings.provider_api_key(provider)
                } else {
                    None
                }
            });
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
            let config = json!({"provider":normalized_provider,"model":model_name,"api_key":key,"base_url":val.get("base_url"),"temperature":temp,"max_output_tokens":val.get("max_output_tokens")});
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
        let db = if state.db_path.is_absolute() {
            state.db_path.clone()
        } else {
            state.workspace.join(&state.db_path)
        };
        let wal = match ish_storage::wal::SqliteWalLogger::new(&db) {
            Ok(w) => w,
            Err(e) => {
                return Ok(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"ok":false,"error":e.to_string()}),
                ))
            }
        };
        let session = val
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let trace = uuid::Uuid::new_v4().to_string();
        if let Some(conn) = get_db_conn(&state) {
            init_sqlite_audit_table(&conn);
            conn.execute(
                "INSERT OR REPLACE INTO studio_trace_sessions(trace_id,session_id) VALUES(?1,?2)",
                params![trace, session],
            )
            .ok();
        }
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
        if let Some(skill_id) = val.get("skill_id").and_then(Value::as_str) {
            if let Some(skill) = state.skills.read().get(skill_id) {
                instructions.push_str("\n\n## Selected skill\n");
                instructions.push_str(&skill.prompt);
            } else {
                return Ok(json_response(
                    StatusCode::NOT_FOUND,
                    json!({"ok":false,"error":"Selected skill was not found"}),
                ));
            }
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
            let context: HashMap<String, Value> = bb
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
            let sandbox =
                ish_caps::os_sandbox::LocalSandbox::new(&state.workspace.to_string_lossy());
            let tools: Vec<Arc<dyn ish_engine::ToolBackend>> = ["read_file", "list_dir", "grep"]
                .into_iter()
                .map(|name| {
                    Arc::new(WorkspaceTool {
                        name,
                        sandbox: sandbox.clone(),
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
        let mut history: Vec<ish_data_plane::types::ChatMessage> = if let Some(conn) =
            get_db_conn(&state)
        {
            let mut s=conn.prepare("SELECT role,content,tool_calls_json,tool_call_id,name FROM session_messages WHERE session_id=?1 ORDER BY created_at").ok();
            s.as_mut()
                .and_then(|s| {
                    s.query_map([&session], |r| {
                        Ok(ish_data_plane::types::ChatMessage {
                            role: r.get::<_, String>(0)?,
                            content: r.get(1)?,
                            tool_calls: r
                                .get::<_, Option<String>>(2)?
                                .and_then(|raw| serde_json::from_str(&raw).ok()),
                            tool_call_id: r.get(3)?,
                            name: r.get(4)?,
                        })
                    })
                    .ok()
                    .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if path.ends_with("/stream") {
            use http_body_util::{BodyExt, StreamBody};
            use hyper::body::Frame;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<hyper::body::Bytes>();
            let trace_id = trace.clone();
            let session_id = session.clone();
            tokio::spawn(async move {
                let mut emit = |event: ish_data_plane::types::StreamEvent| {
                    let data = serde_json::to_value(&event).unwrap_or_else(|_| json!({}));
                    let frame =
                        ish_data_plane::http_wire::format_sse_frame(Some(&event.event_type), &data)
                            .unwrap_or_default();
                    let _ = tx.send(hyper::body::Bytes::from(frame));
                };
                let result = agent
                    .runner()
                    .run_with_session_history_streaming(
                        trace_id.clone(),
                        Some(agent.system_prompt().into()),
                        prompt,
                        Some(history),
                        Some(session_id.clone()),
                        &mut emit,
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await;
                match result {
                    Ok(output) => {
                        let body = json!({"ok":true,"session_id":session_id,"trace_id":trace_id,"content":output.content,"usage":{"total_tokens":output.total_tokens,"total_cost_usd":output.total_cost_usd}});
                        let frame =
                            ish_data_plane::http_wire::format_sse_frame(Some("done"), &body)
                                .unwrap_or_default();
                        let _ = tx.send(hyper::body::Bytes::from(frame));
                    }
                    Err(error) => {
                        let body = json!({"ok":false,"error":error,"session_id":session_id,"trace_id":trace_id});
                        let frame =
                            ish_data_plane::http_wire::format_sse_frame(Some("error"), &body)
                                .unwrap_or_default();
                        let _ = tx.send(hyper::body::Bytes::from(frame));
                    }
                }
            });
            let stream = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv()
                    .await
                    .map(|chunk| (Ok::<_, Infallible>(Frame::data(chunk)), rx))
            });
            let body = StreamBody::new(stream).boxed();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream; charset=utf-8")
                .header("cache-control", "no-cache")
                .body(body)
                .unwrap());
        }
        let mut events = Vec::new();
        let result = agent
            .runner()
            .run_with_session_history_streaming(
                trace.clone(),
                Some(agent.system_prompt().into()),
                prompt,
                Some(std::mem::take(&mut history)),
                Some(session.clone()),
                &mut |event| events.push(event),
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        match result {
            Ok(output) => {
                let body = json!({"ok":true,"session_id":session,"trace_id":trace,"content":output.content,"usage":{"total_tokens":output.total_tokens,"total_cost_usd":output.total_cost_usd},"events":events});
                return Ok(json_response(StatusCode::OK, body));
            }
            Err(e) => {
                return Ok(json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({"ok":false,"error":e,"trace_id":trace,"session_id":session}),
                ))
            }
        }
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

/// A running control plane. Dropping the handle stops the server without waiting.
pub struct ServerHandle {
    pub port: u16,
    local_addr: SocketAddr,
    started_at: Instant,
    shutdown_tx: Option<oneshot::Sender<Duration>>,
    finished_rx: Option<std::sync::mpsc::Receiver<bool>>,
    is_running: Arc<AtomicBool>,
}

impl ServerHandle {
    /// Signal the server to stop without waiting; open connections are dropped.
    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(Duration::ZERO);
            self.is_running.store(false, Ordering::SeqCst);
        }
    }

    /// Stop accepting connections, let open connections finish for up to `timeout`, and wait
    /// for the server thread. Returns true when every connection drained in time. A handle that
    /// was already stopped returns false.
    pub fn shutdown(&mut self, timeout: Duration) -> bool {
        let Some(tx) = self.shutdown_tx.take() else {
            return false;
        };
        let _ = tx.send(timeout);
        let drained = self
            .finished_rx
            .take()
            .and_then(|finished| finished.recv_timeout(timeout + Duration::from_secs(1)).ok())
            .unwrap_or(false);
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
            "model.decide" => ish_models::decide_from_args(&args),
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
    let state = Arc::new(AppState {
        workspace: config.workspace,
        db_path: config.database_path,
        ui_dir: config.ui_dir,
        blackboard: RwLock::new(HashMap::new()),
        skills: RwLock::new(HashMap::new()),
        api_keys: RwLock::new(HashMap::new()),
        tenant_quotas: RwLock::new(HashMap::new()),
        rate_limiter: RwLock::new(RateLimiter::default()),
        core,
        settings: config.settings.resolve(),
    });

    if get_db_conn(&state).is_none() {
        return Err(ControlPlaneError::Startup(
            "Unable to create or open the configured SQLite database".into(),
        ));
    }

    // Load persisted tenant quotas from SQLite WAL
    if let Some(conn) = get_db_conn(&state) {
        init_sqlite_audit_table(&conn);
        if let Ok(mut stmt) = conn.prepare("SELECT tenant, req_per_min FROM tenant_quotas") {
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            });
            if let Ok(mapped) = rows {
                let mut q = state.tenant_quotas.write();
                for r in mapped.flatten() {
                    q.insert(r.0, r.1);
                }
            }
        }
    }

    discover_workspace_skills(&state);
    load_persisted_control_state(&state);

    let admin_key = config.admin_api_key;
    if admin_key.trim().len() < 32 {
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
    let is_running = Arc::new(AtomicBool::new(true));
    let is_running_clone = Arc::clone(&is_running);

    std::thread::Builder::new()
        .name("ish-control-plane".into())
        .spawn(move || {
            let drained = rt.block_on(serve(std_listener, state, shutdown_rx));
            is_running_clone.store(false, Ordering::SeqCst);
            // Report before tearing the runtime down: dropping it waits for blocking core calls
            // (a model.decide in flight), which must not hold up `shutdown`.
            let _ = finished_tx.send(drained);
            drop(rt);
        })
        .map_err(|e| ControlPlaneError::Startup(format!("Thread error: {e}")))?;

    Ok(ServerHandle {
        port: local_addr.port(),
        local_addr,
        started_at: Instant::now(),
        shutdown_tx: Some(shutdown_tx),
        finished_rx: Some(finished_rx),
        is_running,
    })
}

/// Accept connections until the shutdown signal, then drain open connections for the signalled
/// timeout. Returns true when every connection finished in time.
async fn serve(
    std_listener: std::net::TcpListener,
    state: Arc<AppState>,
    mut shutdown_rx: oneshot::Receiver<Duration>,
) -> bool {
    let Ok(listener) = TcpListener::from_std(std_listener) else {
        return false;
    };
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let builder = auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    let drain_timeout = loop {
        tokio::select! {
            signal = &mut shutdown_rx => break signal.unwrap_or(Duration::ZERO),
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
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
                let connection = builder
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .into_owned();
                let connection = graceful.watch(connection);
                tokio::spawn(async move {
                    let _ = connection.await;
                });
            }
        }
    };
    drop(listener);
    tokio::time::timeout(drain_timeout, graceful.shutdown())
        .await
        .is_ok()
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
            for _ in 0..2 {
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
        let local_stream = client
            .post(format!("{base}/api/chat/stream"))
            .bearer_auth(admin)
            .json(&json!({"message":"stream local model","provider":"openai","model":"mock-model","api_key":"local-test-key","base_url":format!("http://{mock_model_addr}/v1"),"max_turns":1,"session_id":"local-openai-session"}))
            .send()
            .await
            .unwrap();
        assert!(local_stream.text().await.unwrap().contains("event: done"));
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
        let streamed = client
            .post(format!("{base}/api/chat/stream"))
            .bearer_auth(admin)
            .json(&json!({"message":"stream","provider":"mock","session_id":"session-test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        assert!(streamed.text().await.unwrap().contains("event: done"));
        let sessions: Value = client
            .get(format!("{base}/api/sessions/session-test"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(sessions["messages"].as_array().unwrap().len() >= 4);
        assert!(sessions["traces"]
            .as_array()
            .is_some_and(|items| !items.is_empty()));
        let fork: Value = client
            .post(format!("{base}/api/sessions/session-test/fork"))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(fork["ok"], true);
        assert_eq!(
            fork["message_count"],
            sessions["messages"].as_array().unwrap().len()
        );
        let fork_messages: Value = client
            .get(format!(
                "{base}/api/sessions/{}",
                fork["session_id"].as_str().unwrap()
            ))
            .bearer_auth(admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            fork_messages["messages"].as_array().unwrap().len(),
            sessions["messages"].as_array().unwrap().len()
        );
        let key: Value = client
            .post(format!("{base}/api/auth/keys"))
            .bearer_auth(admin)
            .json(&json!({"name":"revocable","role":"developer"}))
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
        for path in ["/api/chat", "/api/chat/stream"] {
            let gated = client
                .post(format!("{base}{path}"))
                .bearer_auth(developer_key)
                .json(&json!({"message":"must not read sessions or workspace","workspace_tools":true,"attach_blackboard":true,"session_id":"session-test"}))
                .send()
                .await
                .unwrap();
            assert_eq!(gated.status(), StatusCode::FORBIDDEN);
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
        let state = AppState {
            workspace: std::env::temp_dir(),
            db_path: db_path.clone(),
            ui_dir: None,
            blackboard: RwLock::new(HashMap::new()),
            skills: RwLock::new(HashMap::new()),
            api_keys: RwLock::new(HashMap::new()),
            tenant_quotas: RwLock::new(HashMap::new()),
            rate_limiter: RwLock::new(RateLimiter::default()),
            core: Arc::new(StandaloneCoreHost),
            settings: ResolvedSettings::default(),
        };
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
        let state = AppState {
            workspace: std::env::temp_dir(),
            db_path: db_path.clone(),
            ui_dir: None,
            blackboard: RwLock::new(HashMap::new()),
            skills: RwLock::new(HashMap::new()),
            api_keys: RwLock::new(HashMap::new()),
            tenant_quotas: RwLock::new(HashMap::new()),
            rate_limiter: RwLock::new(RateLimiter::default()),
            core: Arc::new(StandaloneCoreHost),
            settings: ResolvedSettings::default(),
        };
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

use crate::connector::SharedStorageConnector;
use crate::private_fs::{
    create_database_parent, database_file, expand_home, prepare_private_database,
};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod app_records;
mod checkpoints;
mod connector_backend;
mod evaluation_runs;
mod side_effect_leases;
mod snapshots;
mod tracing;
mod workflow_steps;
use checkpoints::{
    runner_checkpoint_record_from_row, strictly_later_timestamp, validate_runner_checkpoint_state,
};
pub use checkpoints::{RunnerCheckpointRecord, RunnerCheckpointStatus, RunnerSessionMessage};
pub use evaluation_runs::{
    validate_claimed_eval_artifact, validate_eval_artifact, validate_eval_list_limit,
    validate_eval_time, EvaluationRunSummary, CLAIM_LEASE,
};

/// A stored session message: role, typed content parts, tool calls (JSON text, as given), tool call id, name.
pub type SessionMessageRow = (
    String,
    Vec<ish_data_plane::types::MessagePart>,
    Option<String>,
    Option<String>,
    Option<String>,
);
pub type TraceRow = (
    String,
    String,
    String,
    Option<String>,
    Option<f64>,
    Option<f64>,
);
pub type SpanRow = (String, String, Option<String>, String, Option<String>, f64);
pub type SpanWithParentRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    f64,
);

pub const MAX_LIST_LIMIT: usize = 10_000;

pub fn parse_persistence_usize(value: Option<u64>, field: &str) -> Result<usize, String> {
    value
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| format!("{field} must be a non-negative integer in range"))
}

/// Separate a SQLite DSN into its scheme and filesystem path.
pub fn parse_sqlite_dsn(dsn: &str) -> Result<(String, Option<String>), String> {
    let scheme = if dsn.starts_with("sqlite:") || (dsn.contains("://") && !dsn.starts_with("file:"))
    {
        dsn.split_once(':')
            .map(|(scheme, _)| scheme.to_ascii_lowercase())
            .unwrap_or_default()
    } else {
        String::new()
    };
    if scheme != "sqlite" && !scheme.is_empty() {
        return Err(format!("Persistence backend '{scheme}' is not implemented; use SQLite or a custom persistence object"));
    }
    let path = if ["", "sqlite:", "sqlite:///:memory:", "sqlite::memory:"].contains(&dsn) {
        None
    } else if let Some(path) = dsn.strip_prefix("sqlite:///") {
        (!path.is_empty()).then(|| {
            if path.starts_with('/') || has_windows_drive(path) {
                // `sqlite:////abs` and, on Windows, `sqlite:///C:\abs` (or `C:/abs`) name the path as is.
                path.to_owned()
            } else {
                format!("/{path}")
            }
        })
    } else if let Some(path) = dsn.strip_prefix("sqlite:") {
        Some(path.to_owned())
    } else {
        Some(dsn.to_owned())
    };
    Ok((scheme, path))
}

/// `C:\...` or `C:/...`: a Windows drive path, which a leading `/` would make invalid.
fn has_windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

fn sqlite_path_mode(path: Option<&str>) -> WalMode {
    if path.is_none_or(|value| value == ":memory:") {
        WalMode::Memory
    } else {
        WalMode::DiskSync
    }
}

/// The file a SQLite path or DSN (`sqlite:` forms, a plain path, a `file:` URI) opens, as the store
/// opens it: a plain path with a leading `~` expanded, a `file:` URI read as SQLite reads it (an
/// empty or `localhost` authority, percent escapes decoded, the query and fragment dropped).
/// `None` for an in-memory or temporary store (`:memory:`, `file::memory:`, `mode=memory`,
/// `vfs=memdb`, an empty path).
pub fn sqlite_database_file(dsn: &str) -> Result<Option<PathBuf>, String> {
    let (_, path) = parse_sqlite_dsn(dsn)?;
    let Some(path) = path.filter(|path| path != ":memory:") else {
        return Ok(None);
    };
    let path = expand_home(Path::new(&path), std::env::home_dir())?;
    database_file(&path).map_err(|error| error.to_string())
}

/// Classify whether a SQLite path or DSN selects in-memory storage.
///
/// This is shared with language bindings that need to preserve host-specific
/// wrapper types while keeping path policy in the storage layer.
pub fn sqlite_path_is_memory(path: Option<&str>) -> Result<bool, String> {
    let path = path
        .map(parse_sqlite_dsn)
        .transpose()?
        .and_then(|(_, path)| path);
    Ok(sqlite_path_mode(path.as_deref()) == WalMode::Memory)
}

const INIT_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS traces (
    trace_id TEXT PRIMARY KEY,
    agent_name TEXT,
    input_prompt TEXT,
    start_time REAL,
    end_time REAL,
    status TEXT
);

CREATE TABLE IF NOT EXISTS spans (
    span_id TEXT PRIMARY KEY,
    trace_id TEXT,
    parent_id TEXT,
    name TEXT,
    entity_type TEXT,
    input TEXT,
    output TEXT,
    output_json TEXT,
    duration_ms REAL,
    tokens INTEGER
);

CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id);
CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);

CREATE TABLE IF NOT EXISTS step_snapshots (
    snapshot_id TEXT PRIMARY KEY,
    workflow_id TEXT,
    step_name TEXT,
    step_key TEXT,
    status TEXT,
    input_payload TEXT,
    output_payload TEXT,
    error TEXT,
    duration_ms REAL,
    created_at REAL
);

CREATE TABLE IF NOT EXISTS workflow_step_claims (
    workflow_id TEXT NOT NULL,
    step_name TEXT NOT NULL,
    step_key TEXT NOT NULL,
    input_payload TEXT NOT NULL,
    status TEXT NOT NULL,
    output_payload TEXT,
    error TEXT,
    updated_at REAL NOT NULL,
    PRIMARY KEY (workflow_id, step_name, step_key)
);

CREATE TABLE IF NOT EXISTS snapshots (
    snapshot_id TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL,
    updated_at REAL NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS approval_resume_claims (
    snapshot_id TEXT PRIMARY KEY,
    snapshot_revision INTEGER NOT NULL,
    claim_token TEXT NOT NULL,
    status TEXT NOT NULL,
    updated_at REAL NOT NULL
);

CREATE TABLE IF NOT EXISTS session_messages (
    message_id INTEGER PRIMARY KEY,
    session_id TEXT,
    role TEXT,
    content_json TEXT NOT NULL,
    tool_calls_json TEXT,
    tool_call_id TEXT,
    name TEXT,
    created_at REAL
);

CREATE TABLE IF NOT EXISTS app_records (
    collection TEXT NOT NULL,
    record_key TEXT NOT NULL,
    record_json TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (collection, record_key)
);
CREATE INDEX IF NOT EXISTS idx_app_records_collection ON app_records(collection);

CREATE TABLE IF NOT EXISTS side_effect_intents (
    intent_id TEXT PRIMARY KEY,
    step_id TEXT,
    idempotency_key TEXT UNIQUE,
    tool_name TEXT,
    arguments_json TEXT,
    capability_tier TEXT,
    status TEXT,
    created_at REAL,
    updated_at REAL,
    result_json TEXT,
    error_message TEXT
);

-- The claim of the worker running a status-lookup side effect (see `wal/side_effect_leases.rs`).
CREATE TABLE IF NOT EXISTS side_effect_leases (
    intent_id TEXT PRIMARY KEY,
    lease_until REAL NOT NULL,
    owner TEXT NOT NULL,
    released INTEGER NOT NULL DEFAULT 0,
    replaced INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS evaluation_runs (
    run_id TEXT PRIMARY KEY,
    artifact_json TEXT NOT NULL,
    input_sha256 TEXT NOT NULL,
    report_sha256 TEXT NOT NULL,
    total INTEGER NOT NULL,
    passed INTEGER NOT NULL,
    failed INTEGER NOT NULL,
    created_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_evaluation_runs_created
    ON evaluation_runs(created_at DESC, run_id ASC);
CREATE TABLE IF NOT EXISTS evaluation_run_claims (
    run_id TEXT PRIMARY KEY,
    claimed_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS evaluation_run_claim_owners (
    run_id TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    lease_until REAL NOT NULL
);
-- An owner record belongs to one claim row. The triggers stay in the file, so they also hold for a
-- process that writes claims and knows nothing of owners.
CREATE TRIGGER IF NOT EXISTS evaluation_run_claim_ended AFTER DELETE ON evaluation_run_claims
BEGIN
    DELETE FROM evaluation_run_claim_owners WHERE run_id = OLD.run_id;
END;
CREATE TRIGGER IF NOT EXISTS evaluation_run_claim_made AFTER INSERT ON evaluation_run_claims
BEGIN
    DELETE FROM evaluation_run_claim_owners WHERE run_id = NEW.run_id;
END;

CREATE TABLE IF NOT EXISTS runner_checkpoints (
    run_id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    sequence INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('ready', 'model_in_flight', 'tool_in_flight', 'uncertain', 'completed', 'pending_async_job', 'pending_event')),
    state_json TEXT NOT NULL,
    state_sha256 TEXT NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_runner_checkpoints_updated
    ON runner_checkpoints(updated_at DESC, run_id ASC);
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalMode {
    Memory,
    Tiered,
    DiskSync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPolicy {
    Reject,
    ForceFlush,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityTier {
    StableIdempotency,
    StatusLookup,
    Neither,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffectStatus {
    PendingIntent,
    CommittedIntent,
    Executed,
    Completed,
    Failed,
    ManualReconciliationRequired,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SideEffectIntent {
    pub intent_id: String,
    pub step_id: String,
    pub idempotency_key: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub capability_tier: CapabilityTier,
    pub status: SideEffectStatus,
    pub created_at: f64,
    pub updated_at: f64,
    pub result_json: Option<String>,
    pub error_message: Option<String>,
}

impl SideEffectIntent {
    /// Construct a pending intent with Rust-owned timestamps and defaults.
    pub fn pending(
        intent_id: impl Into<String>,
        step_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        tool_name: impl Into<String>,
        arguments_json: impl Into<String>,
        capability_tier: CapabilityTier,
    ) -> Self {
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        Self {
            intent_id: intent_id.into(),
            step_id: step_id.into(),
            idempotency_key: idempotency_key.into(),
            tool_name: tool_name.into(),
            arguments_json: arguments_json.into(),
            capability_tier,
            status: SideEffectStatus::PendingIntent,
            created_at: now,
            updated_at: now,
            result_json: None,
            error_message: None,
        }
    }
}

/// Rust-owned next step for a transactional side effect. Host SDKs execute
/// callbacks only after this state transition has been durably committed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SideEffectPreparation {
    Execute {
        intent_id: String,
        /// The claim of the worker told to run a status-lookup side effect. It hands this back
        /// when it records the result, which is refused once the claim is another worker's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim_token: Option<String>,
    },
    Lookup {
        intent_id: String,
    },
    Completed {
        intent_id: String,
        result_json: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum DurabilityError {
    #[error("Buffer overflow: ring buffer at capacity ({capacity}) with {uncommitted_count} uncommitted items")]
    BufferFull {
        capacity: usize,
        uncommitted_count: usize,
    },
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Storage connector error: {0}")]
    Connector(String),
    #[error("Durable ACK timeout waiting for sequence {0}")]
    Timeout(u64),
    #[error("Manual reconciliation required for intent '{intent_id}' (idempotency key '{idempotency_key}'): uncertain state on irreversible external side effect without idempotency or status lookup support")]
    ManualReconciliationRequired {
        intent_id: String,
        idempotency_key: String,
    },
    #[error("Irreversible intent claims require CapabilityTier::Neither")]
    InvalidIrreversibleClaimCapability,
    #[error("Side effect failed: {0}")]
    ExecutionFailed(String),
    #[error("Workflow claim resolution failed: {0}")]
    WorkflowClaimResolution(String),
}

#[derive(Clone, Debug)]
pub enum LogOperation {
    StartTrace {
        trace_id: String,
        agent_name: String,
        input_prompt: String,
        start_time: f64,
    },
    FinishTrace {
        trace_id: String,
        end_time: f64,
        status: String,
    },
    SaveStepSnapshot {
        record: StepSnapshotRecord,
        created_at: f64,
    },
    SaveSessionMessage {
        session_id: String,
        role: String,
        content: Vec<ish_data_plane::types::MessagePart>,
        tool_calls_json: Option<String>,
        tool_call_id: Option<String>,
        name: Option<String>,
        created_at: f64,
    },
    LogSpan {
        span_id: String,
        trace_id: String,
        name: String,
        entity_type: String,
        parent_id: Option<String>,
        output_json: Option<String>,
        duration_ms: f64,
    },
    PersistIntent {
        intent: SideEffectIntent,
    },
    UpdateIntentStatus {
        intent_id: String,
        status: SideEffectStatus,
        result_json: Option<String>,
        error_message: Option<String>,
        updated_at: f64,
    },
}

#[derive(Clone, Debug)]
pub struct RingBufferEntry {
    pub seq: u64,
    pub op: LogOperation,
    pub durable: bool,
}

pub struct NonOverwritingRingBuffer {
    pub capacity: usize,
    pub overflow_policy: OverflowPolicy,
    pub head: u64,
    pub durable_seq: u64,
    pub entries: VecDeque<RingBufferEntry>,
}

impl NonOverwritingRingBuffer {
    pub fn new(capacity: usize, overflow_policy: OverflowPolicy) -> Self {
        Self {
            capacity,
            overflow_policy,
            head: 1,
            durable_seq: 0,
            entries: VecDeque::with_capacity(capacity.min(4096)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StepSnapshotRecord {
    pub snapshot_id: String,
    pub workflow_id: String,
    pub step_name: String,
    pub step_key: Option<String>,
    pub status: String,
    pub input_json: Option<String>,
    pub output_json: Option<String>,
    pub error: Option<String>,
    pub duration_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowStepClaimRecord {
    pub workflow_id: String,
    pub step_name: String,
    pub step_key: String,
    pub input_json: String,
    pub status: String,
    pub output_json: Option<String>,
    pub error: Option<String>,
    pub updated_at: f64,
}

/// The rule of a `run_id`, of an evaluation run and of a runner checkpoint.
pub fn validate_eval_run_id(run_id: &str) -> Result<(), String> {
    if run_id.trim() != run_id
        || run_id.is_empty()
        || run_id.len() > 128
        || run_id.chars().any(char::is_control)
    {
        return Err(
            "run_id must be 1–128 bytes with no surrounding whitespace or control characters"
                .into(),
        );
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqliteWalLogger {
    /// The status-lookup side effects this store's workers run. Declared before `backend`: the
    /// heartbeat stops before the connection closes.
    claims: Arc<SideEffectClaims>,
    backend: WalBackend,
    /// What this logger (with its clones) needs to write rows other loggers on the same connector
    /// cannot take.
    connector_writer: Arc<connector_backend::ConnectorWriter>,
    wal_mode: WalMode,
    ring_buffer: Arc<Mutex<NonOverwritingRingBuffer>>,
    diagnostics: Arc<Mutex<PersistenceDiagnostics>>,
    /// What opening the store could not do to its file (see [`Self::warnings`]).
    warnings: Arc<[ish_data_plane::types::Warning]>,
    commit_latencies: Arc<Mutex<VecDeque<f64>>>,
}

struct PersistenceDiagnostics {
    capacity: usize,
    entries: VecDeque<serde_json::Value>,
}

impl Default for PersistenceDiagnostics {
    fn default() -> Self {
        Self {
            capacity: 128,
            entries: VecDeque::with_capacity(128),
        }
    }
}

/// SQLite `synchronous` pragma of a file-backed persistence store when none is requested.
pub const DEFAULT_WAL_SQLITE_SYNCHRONOUS: &str = "NORMAL";
/// SQLite busy timeout, in milliseconds, of a file-backed persistence store when none is requested.
pub const DEFAULT_WAL_SQLITE_BUSY_TIMEOUT_MS: u64 = 5000;

/// SQLite connection settings of a file-backed persistence store. `None` keeps the Rust default
/// ([`DEFAULT_WAL_SQLITE_SYNCHRONOUS`], [`DEFAULT_WAL_SQLITE_BUSY_TIMEOUT_MS`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalSqliteSettings {
    /// `OFF`, `NORMAL`, `FULL` or `EXTRA`.
    pub synchronous: Option<&'static str>,
    pub busy_timeout_ms: Option<u64>,
}

impl WalSqliteSettings {
    pub fn synchronous(&self) -> &'static str {
        self.synchronous.unwrap_or(DEFAULT_WAL_SQLITE_SYNCHRONOUS)
    }

    pub fn busy_timeout_ms(&self) -> i64 {
        i64::try_from(
            self.busy_timeout_ms
                .unwrap_or(DEFAULT_WAL_SQLITE_BUSY_TIMEOUT_MS),
        )
        .unwrap_or(i64::MAX)
    }
}

/// Name of a SQLite `PRAGMA synchronous` result.
pub fn sqlite_synchronous_name(level: i64) -> &'static str {
    match level {
        0 => "OFF",
        1 => "NORMAL",
        2 => "FULL",
        _ => "EXTRA",
    }
}

#[derive(Clone)]
enum WalBackend {
    Sqlite(Arc<Mutex<Connection>>),
    Connector(SharedStorageConnector),
}

/// Stops the heartbeat when the last clone of a store is dropped.
struct SideEffectClaims {
    claims: side_effect_leases::Claims,
    /// A connector's writes call the host, which may need the very thread that closes the store.
    wait_on_close: bool,
}

impl std::ops::Deref for SideEffectClaims {
    type Target = side_effect_leases::Claims;

    fn deref(&self) -> &Self::Target {
        &self.claims
    }
}

impl Drop for SideEffectClaims {
    fn drop(&mut self) {
        self.claims.close(self.wait_on_close);
    }
}

fn side_effect_claims(wait_on_close: bool) -> Arc<SideEffectClaims> {
    Arc::new(SideEffectClaims {
        claims: side_effect_leases::Claims::default(),
        wait_on_close,
    })
}

struct RunnerCheckpointWriteArgs<'a> {
    sequence: u64,
    status: RunnerCheckpointStatus,
    state_json: &'a str,
    updated_at: f64,
    reconciliation: bool,
}

impl SqliteWalLogger {
    /// Resolve the portable persistence options shared by SDK constructors.
    /// Bindings should pass omitted values through without duplicating these
    /// defaults or parsing policy names themselves.
    pub fn normalize_options(
        mode: Option<&str>,
        capacity: Option<usize>,
        policy: Option<&str>,
    ) -> Result<(WalMode, usize, OverflowPolicy), String> {
        let mode = match mode.unwrap_or("disk_sync") {
            "memory" => WalMode::Memory,
            "tiered" => WalMode::Tiered,
            "disk_sync" => WalMode::DiskSync,
            other => return Err(format!("unsupported persistence mode '{other}'")),
        };
        let policy = match policy.unwrap_or("reject") {
            "reject" => OverflowPolicy::Reject,
            "force_flush" => OverflowPolicy::ForceFlush,
            "block" => OverflowPolicy::Block,
            other => return Err(format!("unsupported overflow policy '{other}'")),
        };
        Ok((mode, capacity.unwrap_or(1024), policy))
    }

    /// Resolve SQLite logger options, whose implicit mode depends on whether a
    /// durable filesystem path was supplied. Connector-backed stores use
    /// `normalize_options` because they have no SQLite path.
    pub fn normalize_sqlite_options(
        path: Option<&str>,
        mode: Option<&str>,
        capacity: Option<usize>,
        policy: Option<&str>,
    ) -> Result<(WalMode, usize, OverflowPolicy), String> {
        let path = path
            .map(parse_sqlite_dsn)
            .transpose()?
            .and_then(|(_, path)| path);
        let default_mode = match sqlite_path_mode(path.as_deref()) {
            WalMode::Memory => "memory",
            _ => "disk_sync",
        };
        Self::normalize_options(Some(mode.unwrap_or(default_mode)), capacity, policy)
    }

    /// Open a SQLite path or DSN with shared defaults and filesystem preparation.
    pub fn open_with_options(
        path: Option<&str>,
        mode: Option<WalMode>,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Self, String> {
        let path = path
            .map(parse_sqlite_dsn)
            .transpose()?
            .and_then(|(_, path)| path);
        Self::open_sqlite_path(path.as_deref(), mode, capacity, policy).map(|(logger, _)| logger)
    }

    /// Open a parsed SQLite path and return the effective filesystem path, if any.
    pub fn open_sqlite_path(
        path: Option<&str>,
        mode: Option<WalMode>,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<(Self, Option<PathBuf>), String> {
        Self::open_sqlite_path_with_settings(
            path,
            mode,
            capacity,
            policy,
            WalSqliteSettings::default(),
        )
    }

    /// [`Self::open_sqlite_path`] with explicit SQLite connection settings for a file store.
    pub fn open_sqlite_path_with_settings(
        path: Option<&str>,
        mode: Option<WalMode>,
        capacity: usize,
        policy: OverflowPolicy,
        settings: WalSqliteSettings,
    ) -> Result<(Self, Option<PathBuf>), String> {
        let selected_mode = mode.unwrap_or_else(|| sqlite_path_mode(path));
        let Some(path) = path.filter(|path| *path != ":memory:") else {
            if selected_mode != WalMode::Memory {
                return Err("persistence.create requires path unless mode is Memory".into());
            }
            return Self::in_memory_with_capacity(capacity, policy)
                .map(|logger| (logger, None))
                .map_err(|error| error.to_string());
        };
        // SQLite opens a file: URI itself, with its query parameters; the file it names gets the same
        // folders and owner-only handling as a plain path.
        let path = expand_home(Path::new(path), std::env::home_dir())?;
        create_database_parent(&path).map_err(|error| {
            format!(
                "cannot create the SQLite directory of '{}': {error}",
                path.display()
            )
        })?;
        Self::new_with_settings(&path, selected_mode, capacity, policy, settings)
            .map(|logger| (logger, Some(path)))
            .map_err(|error| error.to_string())
    }

    fn flush_before_tiered_read(&self) -> Result<(), rusqlite::Error> {
        if self.wal_mode == WalMode::Tiered {
            self.flush().map_err(|error| match error {
                DurabilityError::Sqlite(error) => error,
                other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
            })?;
        }
        Ok(())
    }

    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self, rusqlite::Error> {
        Self::new_with_mode(path, WalMode::DiskSync, 1024, OverflowPolicy::Reject)
    }

    pub fn new_with_mode<P: AsRef<Path>>(
        path: P,
        mode: WalMode,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Self, rusqlite::Error> {
        Self::new_with_settings(path, mode, capacity, policy, WalSqliteSettings::default())
    }

    /// [`Self::new_with_mode`] with explicit SQLite connection settings.
    pub fn new_with_settings<P: AsRef<Path>>(
        path: P,
        mode: WalMode,
        capacity: usize,
        policy: OverflowPolicy,
        settings: WalSqliteSettings,
    ) -> Result<Self, rusqlite::Error> {
        let warning = prepare_private_database(path.as_ref()).map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!("cannot prepare the database file: {error}")),
            )
        })?;
        let mut conn = Connection::open(path)?;
        // first, so that the statements below wait for a lock as long as the caller said
        conn.pragma_update(None, "busy_timeout", settings.busy_timeout_ms())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", settings.synchronous())?;
        crate::upgrade::upgrade(&mut conn, |conn| {
            conn.execute_batch(INIT_SCHEMA)?;
            snapshots::ensure_snapshot_revision(conn)?;
            snapshots::ensure_approval_resume_claim_revision(conn)?;
            tracing::ensure_session_message_parts(conn)
        })?;
        Ok(Self {
            claims: side_effect_claims(true),
            backend: WalBackend::Sqlite(Arc::new(Mutex::new(conn))),
            connector_writer: Arc::default(),
            wal_mode: mode,
            ring_buffer: Arc::new(Mutex::new(NonOverwritingRingBuffer::new(capacity, policy))),
            diagnostics: Arc::new(Mutex::new(PersistenceDiagnostics::default())),
            warnings: warning.into_iter().collect(),
            commit_latencies: Arc::new(Mutex::new(VecDeque::with_capacity(4096))),
        })
    }

    /// Keeps the files SQLite has beside the database at `path` (this store's) there, also when the store closes:
    /// what is there can be kept from other programs in a folder they write in, and what is not cannot. The
    /// journal, which a database in WAL mode does without, is an empty file then: SQLite takes it for none.
    pub fn keep_side_files(&self, path: &Path) -> Result<(), String> {
        let WalBackend::Sqlite(conn) = &self.backend else {
            return Ok(());
        };
        let conn = conn.lock();
        let mut keep: std::os::raw::c_int = 1;
        // SAFETY: the connection is open while `conn` is held, and the call reads and writes one int.
        let code = unsafe {
            rusqlite::ffi::sqlite3_file_control(
                conn.handle(),
                c"main".as_ptr(),
                rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
                (&raw mut keep).cast(),
            )
        };
        if code != rusqlite::ffi::SQLITE_OK {
            return Err(format!("SQLite does not keep its files (code {code})"));
        }
        let mut journal = path.as_os_str().to_owned();
        journal.push("-journal");
        let mut options = std::fs::OpenOptions::new();
        // Never through a link.
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&journal) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                Err(format!("{}: {e}", Path::new(&journal).display()))
            }
            _ => Ok(()),
        }
    }

    pub fn in_memory() -> Result<Self, rusqlite::Error> {
        Self::in_memory_with_capacity(1024, OverflowPolicy::Reject)
    }

    pub fn in_memory_with_capacity(
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(INIT_SCHEMA)?;
        snapshots::ensure_snapshot_revision(&conn)?;
        snapshots::ensure_approval_resume_claim_revision(&conn)?;
        tracing::ensure_session_message_parts(&conn)?;
        Ok(Self {
            claims: side_effect_claims(true),
            backend: WalBackend::Sqlite(Arc::new(Mutex::new(conn))),
            connector_writer: Arc::default(),
            wal_mode: WalMode::Memory,
            ring_buffer: Arc::new(Mutex::new(NonOverwritingRingBuffer::new(capacity, policy))),
            diagnostics: Arc::new(Mutex::new(PersistenceDiagnostics::default())),
            warnings: Arc::from([]),
            commit_latencies: Arc::new(Mutex::new(VecDeque::with_capacity(4096))),
        })
    }

    /// Construct a logger backed by a host-provided structured record store.
    /// The Rust logger retains sequencing, validation, and state-machine
    /// policy; the connector supplies only atomic CRUD and CAS primitives.
    pub fn from_connector(
        connector: SharedStorageConnector,
        mode: WalMode,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Self {
        Self {
            claims: side_effect_claims(false),
            backend: WalBackend::Connector(connector),
            connector_writer: Arc::default(),
            wal_mode: mode,
            ring_buffer: Arc::new(Mutex::new(NonOverwritingRingBuffer::new(capacity, policy))),
            diagnostics: Arc::new(Mutex::new(PersistenceDiagnostics::default())),
            warnings: Arc::from([]),
            commit_latencies: Arc::new(Mutex::new(VecDeque::with_capacity(4096))),
        }
    }

    /// What opening the store could not do to keep its files readable by their owner only (empty when
    /// nothing went wrong). A run with this store reports them in its result's `warnings`.
    pub fn warnings(&self) -> &[ish_data_plane::types::Warning] {
        &self.warnings
    }

    /// Configure the bounded diagnostic FIFO shared by logger clones.
    pub fn set_diagnostic_capacity(&self, capacity: usize) -> Result<(), String> {
        if capacity == 0 {
            return Err("diagnostic_capacity must be at least 1".into());
        }
        let mut diagnostics = self.diagnostics.lock();
        diagnostics.capacity = capacity;
        while diagnostics.entries.len() > capacity {
            diagnostics.entries.pop_front();
        }
        Ok(())
    }

    /// Record a host-boundary persistence diagnostic in the shared Rust FIFO.
    pub fn record_diagnostic(
        &self,
        operation: &str,
        error_type: &str,
        message: &str,
        timestamp: f64,
    ) {
        let mut diagnostics = self.diagnostics.lock();
        if diagnostics.capacity == 0 {
            return;
        }
        if diagnostics.entries.len() == diagnostics.capacity {
            diagnostics.entries.pop_front();
        }
        diagnostics.entries.push_back(serde_json::json!({
            "operation": operation,
            "error_type": error_type,
            "message": message.chars().take(1000).collect::<String>(),
            "timestamp": timestamp,
        }));
    }

    pub fn diagnostics(&self) -> Vec<serde_json::Value> {
        self.diagnostics.lock().entries.iter().cloned().collect()
    }

    pub fn clear_diagnostics(&self) {
        self.diagnostics.lock().entries.clear();
    }

    /// Retain a bounded sample of Rust persistence commit durations.
    pub fn record_commit_latency(&self, elapsed_ms: f64) -> Result<(), String> {
        if !elapsed_ms.is_finite() || elapsed_ms < 0.0 {
            return Err("commit latency must be a finite non-negative number".into());
        }
        let mut latencies = self.commit_latencies.lock();
        if latencies.len() == 4096 {
            latencies.pop_front();
        }
        latencies.push_back(elapsed_ms);
        Ok(())
    }

    /// Percentiles of successful Rust WAL write/flush durations in milliseconds.
    pub fn commit_latency_percentiles(&self) -> serde_json::Value {
        let mut samples = self.commit_latency_samples();
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let at = |p: usize| {
            if n == 0 {
                0.0
            } else {
                samples[(n - 1) * p / 100]
            }
        };
        serde_json::json!({"count":n,"p50":at(50),"p95":at(95),"p99":at(99)})
    }

    pub fn commit_latency_samples(&self) -> Vec<f64> {
        self.commit_latencies.lock().iter().copied().collect()
    }

    fn sqlite_connection(&self) -> Option<&Arc<Mutex<Connection>>> {
        match &self.backend {
            WalBackend::Sqlite(conn) => Some(conn),
            WalBackend::Connector(_) => None,
        }
    }

    /// Whether a host connector backs the store: writing or flushing it calls the host.
    pub fn is_connector_backed(&self) -> bool {
        matches!(self.backend, WalBackend::Connector(_))
    }

    pub(crate) fn storage_connector(&self) -> Option<&SharedStorageConnector> {
        match &self.backend {
            WalBackend::Connector(connector) => Some(connector),
            WalBackend::Sqlite(_) => None,
        }
    }

    pub fn wal_mode(&self) -> WalMode {
        self.wal_mode
    }

    /// The SQLite `synchronous` setting and busy timeout (ms) the store's connection uses, read
    /// back from SQLite; `None` for a connector-backed store.
    pub fn sqlite_settings(&self) -> Option<(&'static str, u64)> {
        let WalBackend::Sqlite(connection) = &self.backend else {
            return None;
        };
        let connection = connection.lock();
        let synchronous = connection
            .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
            .ok()?;
        let busy_timeout = connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))
            .ok()?;
        Some((
            sqlite_synchronous_name(synchronous),
            u64::try_from(busy_timeout).unwrap_or(0),
        ))
    }

    /// Create or compare-and-swap the latest checkpoint for one runner.
    ///
    /// `expected_revision: None` creates a new run at revision 1 and requires
    /// its first state to be `Ready`. `Some(revision)` updates only the record
    /// at that revision and increments its revision. State JSON must be a
    /// finite object declaring `checkpoint_version: 1`; its exact bytes are
    /// SHA-256 digested and verified whenever the record is read. Sequence
    /// counts completed safe boundaries and may stay constant during the
    /// `*_in_flight` state transitions.
    ///
    /// An in-flight or uncertain checkpoint is never made resumable by this
    /// method. Use [`Self::reconcile_runner_checkpoint`] after the external
    /// provider/tool outcome has been verified.
    pub fn save_runner_checkpoint(
        &self,
        run_id: &str,
        expected_revision: Option<u64>,
        sequence: u64,
        status: RunnerCheckpointStatus,
        state_json: &str,
        updated_at: f64,
    ) -> Result<RunnerCheckpointRecord, String> {
        self.write_runner_checkpoint(
            run_id,
            expected_revision,
            RunnerCheckpointWriteArgs {
                sequence,
                status,
                state_json,
                updated_at,
                reconciliation: false,
            },
        )
    }

    /// Read and verify the latest checkpoint for a run.
    pub fn get_runner_checkpoint(
        &self,
        run_id: &str,
    ) -> Result<Option<RunnerCheckpointRecord>, String> {
        validate_eval_run_id(run_id)?;
        if self.wal_mode == WalMode::Tiered {
            self.flush().map_err(|error| error.to_string())?;
        }
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("runner_checkpoints", run_id)?
                .map(|row| {
                    let revision = row
                        .get("revision")
                        .and_then(serde_json::Value::as_i64)
                        .ok_or("runner checkpoint revision is invalid")?;
                    let sequence = row
                        .get("sequence")
                        .and_then(serde_json::Value::as_i64)
                        .ok_or("runner checkpoint sequence is invalid")?;
                    let status = row
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .ok_or("runner checkpoint status is invalid")?
                        .to_string();
                    let state_json = row
                        .get("state_json")
                        .and_then(serde_json::Value::as_str)
                        .ok_or("runner checkpoint state is invalid")?
                        .to_string();
                    let digest = row
                        .get("state_sha256")
                        .and_then(serde_json::Value::as_str)
                        .ok_or("runner checkpoint digest is invalid")?
                        .to_string();
                    let updated_at = row
                        .get("updated_at")
                        .and_then(serde_json::Value::as_f64)
                        .ok_or("runner checkpoint timestamp is invalid")?;
                    runner_checkpoint_record_from_row(
                        run_id.to_string(),
                        revision,
                        sequence,
                        status,
                        state_json,
                        digest,
                        updated_at,
                    )
                })
                .transpose();
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let row = conn
            .query_row(
                "SELECT run_id, revision, sequence, status, state_json, state_sha256, updated_at
                 FROM runner_checkpoints WHERE run_id = ?1",
                params![run_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, f64>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        row.map(
            |(run_id, revision, sequence, status, state_json, digest, updated_at)| {
                runner_checkpoint_record_from_row(
                    run_id, revision, sequence, status, state_json, digest, updated_at,
                )
            },
        )
        .transpose()
    }

    /// Alias emphasizing that each run ID stores its latest checkpoint only.
    pub fn latest_runner_checkpoint(
        &self,
        run_id: &str,
    ) -> Result<Option<RunnerCheckpointRecord>, String> {
        self.get_runner_checkpoint(run_id)
    }

    /// Explicitly resolve an interrupted/uncertain boundary after verifying
    /// its external outcome. This is the only API that can return such a run
    /// to `Ready`; it performs the same revision CAS as a normal save.
    pub fn reconcile_runner_checkpoint(
        &self,
        run_id: &str,
        expected_revision: u64,
        sequence: u64,
        state_json: &str,
        updated_at: f64,
    ) -> Result<RunnerCheckpointRecord, String> {
        let current = self
            .get_runner_checkpoint(run_id)?
            .ok_or_else(|| format!("runner checkpoint '{run_id}' does not exist"))?;
        if current.revision != expected_revision {
            return Err(format!(
                "runner checkpoint revision conflict for '{run_id}': expected {expected_revision}, found {}",
                current.revision
            ));
        }
        if !matches!(
            current.status,
            RunnerCheckpointStatus::ModelInFlight
                | RunnerCheckpointStatus::ToolInFlight
                | RunnerCheckpointStatus::Uncertain
        ) {
            return Err(format!(
                "runner checkpoint '{run_id}' is not in an uncertain state requiring reconciliation"
            ));
        }
        // Normalize JSON through Rust's shared representation before storing.
        // The C ABI receives a parsed JSON value while the Python binding
        // historically supplied a serialized string; persisting their raw
        // serializations produced different checkpoint state for the same
        // logical value (notably for floating-point numbers).
        let canonical_state = serde_json::from_str::<serde_json::Value>(state_json)
            .map_err(|error| format!("runner checkpoint state is invalid JSON: {error}"))
            .map(|value| ish_data_plane::canonical_json::to_string(&value))?;
        self.write_runner_checkpoint(
            run_id,
            Some(expected_revision),
            RunnerCheckpointWriteArgs {
                sequence,
                status: RunnerCheckpointStatus::Ready,
                state_json: &canonical_state,
                updated_at,
                reconciliation: true,
            },
        )
    }

    /// Atomically mark a safe checkpoint completed and append its final
    /// session-history rows. The CAS update and every inserted message share
    /// one SQLite transaction: a stale revision or invalid row appends none.
    /// Message timestamps are generated in strict ascending order after any
    /// existing session messages, even when `updated_at` is equal to or older
    /// than their timestamps.
    pub fn complete_runner_checkpoint(
        &self,
        run_id: &str,
        expected_revision: u64,
        updated_at: f64,
        session_id: Option<&str>,
        messages: &[RunnerSessionMessage],
    ) -> Result<RunnerCheckpointRecord, String> {
        validate_eval_run_id(run_id)?;
        if !updated_at.is_finite() || updated_at < 0.0 {
            return Err("updated_at must be finite and non-negative".into());
        }
        let expected_revision_i64 = i64::try_from(expected_revision)
            .map_err(|_| "runner checkpoint revision exceeds SQLite integer range")?;
        if messages.is_empty() && session_id.is_some_and(str::is_empty) {
            return Err("session_id must not be empty".into());
        }
        if !messages.is_empty() {
            let session_id = session_id.ok_or("session_id is required when appending messages")?;
            validate_eval_run_id(session_id).map_err(|_| {
                "session_id must be 1–128 bytes with no surrounding whitespace or control characters"
                    .to_string()
            })?;
            for message in messages {
                if !matches!(
                    message.role.as_str(),
                    "system" | "user" | "assistant" | "tool"
                ) {
                    return Err(format!(
                        "unsupported session message role '{}'",
                        message.role
                    ));
                }
                if let Some(tool_calls_json) = message.tool_calls_json.as_deref() {
                    let value: serde_json::Value = serde_json::from_str(tool_calls_json)
                        .map_err(|error| format!("tool_calls_json is invalid JSON: {error}"))?;
                    if !value.is_array() {
                        return Err("tool_calls_json must encode a JSON array".into());
                    }
                }
            }
        }

        if self.storage_connector().is_some() {
            self.flush().map_err(|error| error.to_string())?;
            let connector = self.storage_connector().expect("checked above");
            let current = self
                .get_runner_checkpoint(run_id)?
                .ok_or_else(|| format!("runner checkpoint '{run_id}' does not exist"))?;
            let stored_checkpoint = connector
                .get("runner_checkpoints", run_id)?
                .ok_or_else(|| format!("runner checkpoint '{run_id}' does not exist"))?;
            if expected_revision.checked_add(1) == Some(current.revision)
                && current.status == RunnerCheckpointStatus::Completed
            {
                let stored_session = stored_checkpoint
                    .get("completion_session_id")
                    .and_then(serde_json::Value::as_str);
                let requested_messages_match = stored_checkpoint
                    .get("completion_messages")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|stored| {
                        stored.len() == messages.len()
                            && stored.iter().zip(messages).all(|(row, message)| {
                                connector_backend::stored_message(row).is_ok_and(|stored| {
                                    stored
                                        == (
                                            message.role.clone(),
                                            message.content.clone(),
                                            message.tool_calls_json.clone(),
                                            message.tool_call_id.clone(),
                                            message.name.clone(),
                                        )
                                })
                            })
                    });
                if stored_session == session_id && requested_messages_match {
                    connector_backend::materialize_checkpoint_messages(
                        connector.as_ref(),
                        &stored_checkpoint,
                    )?;
                    return Ok(current);
                }
            }
            if current.revision != expected_revision {
                return Err(format!("runner checkpoint revision conflict for '{run_id}': expected {expected_revision}, found {}", current.revision));
            }
            if current.status != RunnerCheckpointStatus::Ready {
                return Err(format!(
                    "runner checkpoint '{run_id}' can complete only from ready state, found '{}'",
                    current.status.as_str()
                ));
            }
            let next_revision = current
                .revision
                .checked_add(1)
                .ok_or("runner checkpoint revision overflow")?;
            let mut record = stored_checkpoint;
            let mut message_rows = Vec::new();
            if !messages.is_empty() {
                let sid = session_id.expect("validated session id");
                let existing = connector_backend::query(
                    connector.as_ref(),
                    "session_messages",
                    &[("session_id", serde_json::json!(sid))],
                    Some("created_at"),
                    true,
                    Some(1),
                )
                .map_err(|e| e.to_string())?;
                let previous = existing
                    .first()
                    .and_then(|row| row.get("created_at"))
                    .and_then(serde_json::Value::as_f64);
                let mut created = match previous {
                    Some(previous) if !previous.is_finite() => {
                        return Err("stored session message timestamp is not finite".into())
                    }
                    Some(previous) => strictly_later_timestamp(updated_at, previous)?,
                    None => updated_at,
                };
                for (index, message) in messages.iter().enumerate() {
                    if index > 0 {
                        created = strictly_later_timestamp(created, created)?;
                    }
                    let key = format!("{run_id}:{expected_revision}:{index:08}");
                    let mut row =
                        connector_backend::message_row(sid, message, created, created.to_bits());
                    row["_connector_key"] = serde_json::json!(key);
                    message_rows.push(row);
                }
            }
            record["revision"] = serde_json::json!(next_revision);
            record["status"] = serde_json::json!("completed");
            record["updated_at"] = serde_json::json!(updated_at);
            record["completion_session_id"] = serde_json::json!(session_id);
            let completion_messages = message_rows
                .iter()
                .cloned()
                .map(|mut message| {
                    if let Some(object) = message.as_object_mut() {
                        object.remove("_connector_key");
                    }
                    message
                })
                .collect();
            record["completion_messages"] = serde_json::Value::Array(completion_messages);
            if !connector
                .put_if(
                    "runner_checkpoints",
                    run_id,
                    record.clone(),
                    Some(expected_revision),
                )
                .map_err(|e| format!("Storage connector error: {e}"))?
            {
                return Err(format!("runner checkpoint CAS failed for '{run_id}'"));
            }
            connector_backend::materialize_checkpoint_messages(connector.as_ref(), &record)
                .map_err(|error| {
                    format!(
                        "runner checkpoint was completed but its session messages could not be materialized; retry completion to repair them: {error}"
                    )
                })?;
            return Ok(RunnerCheckpointRecord {
                run_id: current.run_id,
                revision: next_revision,
                sequence: current.sequence,
                status: RunnerCheckpointStatus::Completed,
                state_json: current.state_json,
                digest: current.digest,
                updated_at,
            });
        }

        // Preserve Tiered ordering by holding the same ring-buffer lock used
        // by push_op while draining pending operations and committing the
        // checkpoint plus final messages.
        let mut ring = self.ring_buffer.lock();
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let pending: Vec<(u64, LogOperation)> = ring
            .entries
            .iter()
            .filter(|entry| !entry.durable)
            .map(|entry| (entry.seq, entry.op.clone()))
            .collect();
        for (_, operation) in &pending {
            Self::apply_op_to_conn(&tx, operation).map_err(|error| error.to_string())?;
        }

        let current_row: Option<(i64, i64, String, String, String, f64)> = tx
            .query_row(
                "SELECT revision, sequence, status, state_json, state_sha256, updated_at
                 FROM runner_checkpoints WHERE run_id = ?1",
                params![run_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((revision, sequence, status, state_json, digest, _stored_updated_at)) =
            current_row
        else {
            return Err(format!("runner checkpoint '{run_id}' does not exist"));
        };
        let current = runner_checkpoint_record_from_row(
            run_id.to_string(),
            revision,
            sequence,
            status,
            state_json,
            digest,
            _stored_updated_at,
        )?;
        if current.revision != expected_revision {
            return Err(format!(
                "runner checkpoint revision conflict for '{run_id}': expected {expected_revision}, found {}",
                current.revision
            ));
        }
        if current.status != RunnerCheckpointStatus::Ready {
            return Err(format!(
                "runner checkpoint '{run_id}' can complete only from ready state, found '{}'",
                current.status.as_str()
            ));
        }

        let next_revision = revision
            .checked_add(1)
            .ok_or("runner checkpoint revision overflow")?;
        let changed = tx
            .execute(
                "UPDATE runner_checkpoints SET revision = ?1, status = 'completed', updated_at = ?2
                 WHERE run_id = ?3 AND revision = ?4 AND status = 'ready'",
                params![next_revision, updated_at, run_id, expected_revision_i64],
            )
            .map_err(|error| error.to_string())?;
        if changed != 1 {
            return Err(format!("runner checkpoint CAS failed for '{run_id}'"));
        }

        if !messages.is_empty() {
            let session_id = session_id.expect("validated when messages are non-empty");
            let previous_timestamp: Option<f64> = tx
                .query_row(
                    "SELECT MAX(created_at) FROM session_messages WHERE session_id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let mut created_at = match previous_timestamp {
                Some(previous) if !previous.is_finite() => {
                    return Err("stored session message timestamp is not finite".into());
                }
                Some(previous) => strictly_later_timestamp(updated_at, previous)?,
                None => updated_at,
            };
            for (index, message) in messages.iter().enumerate() {
                if index > 0 {
                    created_at = strictly_later_timestamp(created_at, created_at)?;
                }
                tx.execute(
                    "INSERT INTO session_messages (session_id, role, content_json, tool_calls_json, tool_call_id, name, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        session_id,
                        message.role,
                        tracing::parts_json(&message.content).map_err(|error| error.to_string())?,
                        message.tool_calls_json,
                        message.tool_call_id,
                        message.name,
                        created_at,
                    ],
                )
                .map_err(|error| error.to_string())?;
            }
        }

        tx.commit().map_err(|error| error.to_string())?;
        if let Some((last_flushed, _)) = pending.last() {
            ring.durable_seq = *last_flushed;
            ring.entries.retain(|entry| entry.seq > *last_flushed);
        }
        Ok(RunnerCheckpointRecord {
            run_id: current.run_id,
            revision: next_revision as u64,
            sequence: current.sequence,
            status: RunnerCheckpointStatus::Completed,
            state_json: current.state_json,
            digest: current.digest,
            updated_at,
        })
    }

    fn write_runner_checkpoint(
        &self,
        run_id: &str,
        expected_revision: Option<u64>,
        args: RunnerCheckpointWriteArgs<'_>,
    ) -> Result<RunnerCheckpointRecord, String> {
        let RunnerCheckpointWriteArgs {
            sequence,
            status,
            state_json,
            updated_at,
            reconciliation,
        } = args;
        validate_eval_run_id(run_id)?;
        if !updated_at.is_finite() || updated_at < 0.0 {
            return Err("updated_at must be finite and non-negative".into());
        }
        let digest = validate_runner_checkpoint_state(state_json)?;
        let sequence_i64 = i64::try_from(sequence)
            .map_err(|_| "runner checkpoint sequence exceeds SQLite integer range")?;
        let expected_i64 = expected_revision
            .map(i64::try_from)
            .transpose()
            .map_err(|_| "runner checkpoint revision exceeds SQLite integer range")?;
        if let Some(connector) = self.storage_connector() {
            let current = self.get_runner_checkpoint(run_id)?;
            let revision = match (current.as_ref(), expected_i64) {
                (None, None) => {
                    if status != RunnerCheckpointStatus::Ready { return Err("a runner checkpoint must start in ready state".into()); }
                    1
                }
                (None, Some(expected)) => return Err(format!("runner checkpoint revision conflict for '{run_id}': expected {expected}, found none")),
                (Some(_), None) => return Err(format!("runner checkpoint '{run_id}' already exists")),
                (Some(current), Some(expected)) => {
                    let current_revision = i64::try_from(current.revision).map_err(|_| "runner checkpoint revision exceeds SQLite integer range")?;
                    let current_sequence = i64::try_from(current.sequence).map_err(|_| "runner checkpoint sequence exceeds SQLite integer range")?;
                    if current_revision != expected { return Err(format!("runner checkpoint revision conflict for '{run_id}': expected {expected}, found {current_revision}")); }
                    if sequence_i64 < current_sequence { return Err("runner checkpoint sequence cannot move backwards".into()); }
                    let allowed = if reconciliation {
                        matches!(current.status, RunnerCheckpointStatus::ModelInFlight|RunnerCheckpointStatus::ToolInFlight|RunnerCheckpointStatus::Uncertain) && status == RunnerCheckpointStatus::Ready
                    } else if current.status == RunnerCheckpointStatus::Uncertain {
                        status == RunnerCheckpointStatus::Uncertain
                    } else if current.status == RunnerCheckpointStatus::Completed {
                        false
                    } else {
                        match current.status {
                            RunnerCheckpointStatus::Ready => true,
                            RunnerCheckpointStatus::ModelInFlight|RunnerCheckpointStatus::ToolInFlight => matches!(status,RunnerCheckpointStatus::Ready|RunnerCheckpointStatus::ModelInFlight|RunnerCheckpointStatus::ToolInFlight|RunnerCheckpointStatus::Uncertain|RunnerCheckpointStatus::Completed|RunnerCheckpointStatus::PendingAsyncJob|RunnerCheckpointStatus::PendingEvent),
                            RunnerCheckpointStatus::PendingAsyncJob|RunnerCheckpointStatus::PendingEvent => matches!(status,RunnerCheckpointStatus::Ready|RunnerCheckpointStatus::Uncertain|RunnerCheckpointStatus::Completed),
                            RunnerCheckpointStatus::Uncertain|RunnerCheckpointStatus::Completed => false,
                        }
                    };
                    if !allowed { return Err(format!("runner checkpoint transition from '{}' to '{}' requires explicit reconciliation or is terminal", current.status.as_str(), status.as_str())); }
                    current_revision.checked_add(1).ok_or("runner checkpoint revision overflow")?
                }
            };
            let record = serde_json::json!({
                "run_id":run_id,"revision":revision,"sequence":sequence,"status":status.as_str(),
                "state_json":state_json,"state_sha256":digest,"updated_at":updated_at
            });
            if !connector
                .put_if("runner_checkpoints", run_id, record, expected_revision)
                .map_err(|error| format!("Storage connector error: {error}"))?
            {
                return Err(format!("runner checkpoint CAS failed for '{run_id}'"));
            }
            return Ok(RunnerCheckpointRecord {
                run_id: run_id.to_string(),
                revision: revision as u64,
                sequence,
                status,
                state_json: state_json.to_string(),
                digest,
                updated_at,
            });
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current_row: Option<(i64, i64, String, String, String, f64)> = tx
            .query_row(
                "SELECT revision, sequence, status, state_json, state_sha256, updated_at
                 FROM runner_checkpoints WHERE run_id = ?1",
                params![run_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let current = current_row
            .map(
                |(revision, sequence, status, state_json, digest, updated_at)| {
                    runner_checkpoint_record_from_row(
                        run_id.to_string(),
                        revision,
                        sequence,
                        status,
                        state_json,
                        digest,
                        updated_at,
                    )
                },
            )
            .transpose()?;
        let revision = match (current, expected_i64) {
            (None, None) => {
                if status != RunnerCheckpointStatus::Ready {
                    return Err("a runner checkpoint must start in ready state".into());
                }
                tx.execute(
                    "INSERT INTO runner_checkpoints (run_id, revision, sequence, status, state_json, state_sha256, updated_at)
                     VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6)",
                    params![run_id, sequence_i64, status.as_str(), state_json, digest, updated_at],
                )
                .map_err(|error| error.to_string())?;
                1
            }
            (None, Some(expected)) => {
                return Err(format!(
                    "runner checkpoint revision conflict for '{run_id}': expected {expected}, found none"
                ));
            }
            (Some(_), None) => {
                return Err(format!("runner checkpoint '{run_id}' already exists"));
            }
            (Some(current), Some(expected)) => {
                let current_revision = current.revision as i64;
                let current_sequence = current.sequence as i64;
                if current_revision != expected {
                    return Err(format!(
                        "runner checkpoint revision conflict for '{run_id}': expected {expected}, found {current_revision}"
                    ));
                }
                if sequence_i64 < current_sequence {
                    return Err("runner checkpoint sequence cannot move backwards".into());
                }
                let current_status = current.status;
                let transition_allowed = if reconciliation {
                    matches!(
                        current_status,
                        RunnerCheckpointStatus::ModelInFlight
                            | RunnerCheckpointStatus::ToolInFlight
                            | RunnerCheckpointStatus::Uncertain
                    ) && status == RunnerCheckpointStatus::Ready
                } else if current_status == RunnerCheckpointStatus::Uncertain {
                    status == RunnerCheckpointStatus::Uncertain
                } else if current_status == RunnerCheckpointStatus::Completed {
                    false
                } else {
                    match current_status {
                        RunnerCheckpointStatus::Ready => true,
                        RunnerCheckpointStatus::ModelInFlight
                        | RunnerCheckpointStatus::ToolInFlight => matches!(
                            status,
                            RunnerCheckpointStatus::Ready
                                | RunnerCheckpointStatus::ModelInFlight
                                | RunnerCheckpointStatus::ToolInFlight
                                | RunnerCheckpointStatus::Uncertain
                                | RunnerCheckpointStatus::Completed
                                | RunnerCheckpointStatus::PendingAsyncJob
                                | RunnerCheckpointStatus::PendingEvent
                        ),
                        RunnerCheckpointStatus::PendingAsyncJob
                        | RunnerCheckpointStatus::PendingEvent => matches!(
                            status,
                            RunnerCheckpointStatus::Ready
                                | RunnerCheckpointStatus::Uncertain
                                | RunnerCheckpointStatus::Completed
                        ),
                        RunnerCheckpointStatus::Uncertain | RunnerCheckpointStatus::Completed => {
                            false
                        }
                    }
                };
                if !transition_allowed {
                    return Err(format!(
                        "runner checkpoint transition from '{}' to '{}' requires explicit reconciliation or is terminal",
                        current_status.as_str(), status.as_str()
                    ));
                }
                let next_revision = current_revision
                    .checked_add(1)
                    .ok_or("runner checkpoint revision overflow")?;
                let changed = tx
                    .execute(
                        "UPDATE runner_checkpoints SET revision = ?1, sequence = ?2, status = ?3,
                            state_json = ?4, state_sha256 = ?5, updated_at = ?6
                         WHERE run_id = ?7 AND revision = ?8",
                        params![
                            next_revision,
                            sequence_i64,
                            status.as_str(),
                            state_json,
                            digest,
                            updated_at,
                            run_id,
                            expected
                        ],
                    )
                    .map_err(|error| error.to_string())?;
                if changed != 1 {
                    return Err(format!("runner checkpoint CAS failed for '{run_id}'"));
                }
                next_revision
            }
        };
        tx.commit().map_err(|error| error.to_string())?;
        Ok(RunnerCheckpointRecord {
            run_id: run_id.to_string(),
            revision: revision as u64,
            sequence,
            status,
            state_json: state_json.to_string(),
            digest,
            updated_at,
        })
    }

    fn apply_op_to_conn(conn: &Connection, op: &LogOperation) -> Result<(), rusqlite::Error> {
        match op {
            // Written over, not replaced: `ish-server` adds columns (a trace's `tenant`, a span's
            // `cost_usd`) that a write of the store must keep.
            LogOperation::StartTrace {
                trace_id,
                agent_name,
                input_prompt,
                start_time,
            } => {
                conn.execute(
                    "INSERT INTO traces (trace_id, agent_name, input_prompt, start_time, status) VALUES (?1, ?2, ?3, ?4, 'RUNNING') ON CONFLICT(trace_id) DO UPDATE SET agent_name = excluded.agent_name, input_prompt = excluded.input_prompt, start_time = excluded.start_time, end_time = NULL, status = excluded.status",
                    params![trace_id, agent_name, input_prompt, start_time],
                )?;
            }
            LogOperation::FinishTrace {
                trace_id,
                end_time,
                status,
            } => {
                conn.execute(
                    "UPDATE traces SET end_time = ?1, status = ?2 WHERE trace_id = ?3",
                    params![end_time, status, trace_id],
                )?;
            }
            LogOperation::SaveStepSnapshot { record, created_at } => {
                conn.execute(
                    "INSERT OR REPLACE INTO step_snapshots VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        record.snapshot_id,
                        record.workflow_id,
                        record.step_name,
                        record.step_key,
                        record.status,
                        record.input_json,
                        record.output_json,
                        record.error,
                        record.duration_ms,
                        created_at,
                    ],
                )?;
            }
            LogOperation::SaveSessionMessage {
                session_id,
                role,
                content,
                tool_calls_json,
                tool_call_id,
                name,
                created_at,
            } => {
                conn.execute(
                    "INSERT INTO session_messages (session_id, role, content_json, tool_calls_json, tool_call_id, name, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        session_id,
                        role,
                        tracing::parts_json(content)?,
                        tool_calls_json,
                        tool_call_id,
                        name,
                        created_at
                    ],
                )?;
            }
            LogOperation::LogSpan {
                span_id,
                trace_id,
                name,
                entity_type,
                parent_id,
                output_json,
                duration_ms,
            } => {
                conn.execute(
                    "INSERT INTO spans (span_id, trace_id, parent_id, name, entity_type, output, output_json, duration_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7) ON CONFLICT DO UPDATE SET trace_id = excluded.trace_id, parent_id = excluded.parent_id, name = excluded.name, entity_type = excluded.entity_type, output = excluded.output, output_json = excluded.output_json, duration_ms = excluded.duration_ms",
                    params![span_id, trace_id, parent_id, name, entity_type, output_json, duration_ms],
                )?;
            }
            LogOperation::PersistIntent { intent } => {
                conn.execute(
                    "INSERT OR REPLACE INTO side_effect_intents (intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier, status, created_at, updated_at, result_json, error_message) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        intent.intent_id,
                        intent.step_id,
                        intent.idempotency_key,
                        intent.tool_name,
                        intent.arguments_json,
                        capability_tier_name(intent.capability_tier).to_string(),
                        side_effect_status_name(intent.status).to_string(),
                        intent.created_at,
                        intent.updated_at,
                        intent.result_json,
                        intent.error_message,
                    ],
                )?;
            }
            LogOperation::UpdateIntentStatus {
                intent_id,
                status,
                result_json,
                error_message,
                updated_at,
            } => {
                conn.execute(
                    "UPDATE side_effect_intents SET status = ?1, result_json = COALESCE(?2, result_json), error_message = COALESCE(?3, error_message), updated_at = ?4 WHERE intent_id = ?5",
                    params![
                        side_effect_status_name(*status).to_string(),
                        result_json,
                        error_message,
                        updated_at,
                        intent_id,
                    ],
                )?;
            }
        }
        Ok(())
    }

    pub fn push_op(&self, op: LogOperation) -> Result<u64, DurabilityError> {
        let started = std::time::Instant::now();
        let result = self.push_op_inner(op);
        // Tiered writes are only enqueued here; their durable batch is timed
        // by flush. Every SDK therefore samples the same Rust boundary.
        if result.is_ok() && self.wal_mode != WalMode::Tiered {
            let _ = self.record_commit_latency(started.elapsed().as_secs_f64() * 1000.0);
        }
        result
    }

    fn push_op_inner(&self, op: LogOperation) -> Result<u64, DurabilityError> {
        match self.wal_mode {
            WalMode::DiskSync => {
                let mut ring = self.ring_buffer.lock();
                let seq = ring.head;
                ring.head += 1;
                match &self.backend {
                    WalBackend::Sqlite(conn) => Self::apply_op_to_conn(&conn.lock(), &op)?,
                    WalBackend::Connector(connector) => connector_backend::apply_op(
                        connector.as_ref(),
                        &self.connector_writer,
                        seq,
                        &op,
                    )
                    .map_err(DurabilityError::Connector)?,
                }
                ring.durable_seq = seq;
                Ok(seq)
            }
            WalMode::Tiered => {
                let mut ring = self.ring_buffer.lock();
                if ring.entries.len() >= ring.capacity {
                    match ring.overflow_policy {
                        OverflowPolicy::Reject => {
                            return Err(DurabilityError::BufferFull {
                                capacity: ring.capacity,
                                uncommitted_count: ring.entries.len(),
                            });
                        }
                        OverflowPolicy::ForceFlush => {
                            drop(ring);
                            self.flush()?;
                            let mut ring_retry = self.ring_buffer.lock();
                            if ring_retry.entries.len() >= ring_retry.capacity {
                                return Err(DurabilityError::BufferFull {
                                    capacity: ring_retry.capacity,
                                    uncommitted_count: ring_retry.entries.len(),
                                });
                            }
                            let seq = ring_retry.head;
                            ring_retry.head += 1;
                            ring_retry.entries.push_back(RingBufferEntry {
                                seq,
                                op,
                                durable: false,
                            });
                            return Ok(seq);
                        }
                        // Nothing else empties the buffer: the writer that finds it full writes it
                        // out, and waits for that as long as it takes others to leave room.
                        OverflowPolicy::Block => {
                            while ring.entries.len() >= ring.capacity {
                                if ring.entries.is_empty() {
                                    return Err(DurabilityError::BufferFull {
                                        capacity: ring.capacity,
                                        uncommitted_count: 0,
                                    });
                                }
                                drop(ring);
                                self.flush()?;
                                ring = self.ring_buffer.lock();
                            }
                        }
                    }
                }
                let seq = ring.head;
                ring.head += 1;
                ring.entries.push_back(RingBufferEntry {
                    seq,
                    op,
                    durable: false,
                });
                Ok(seq)
            }
            WalMode::Memory => {
                let mut ring = self.ring_buffer.lock();
                let seq = ring.head;
                ring.head += 1;
                // Memory mode commits each operation directly to its SQLite
                // connection. It has no uncommitted ring entries, so the
                // configured ring capacity/overflow policy must not reject a
                // write after earlier rows are already durable. Keep the
                // operation buffer empty and surface SQLite failures.
                match &self.backend {
                    WalBackend::Sqlite(conn) => Self::apply_op_to_conn(&conn.lock(), &op)?,
                    WalBackend::Connector(connector) => connector_backend::apply_op(
                        connector.as_ref(),
                        &self.connector_writer,
                        seq,
                        &op,
                    )
                    .map_err(DurabilityError::Connector)?,
                }
                ring.durable_seq = seq;
                Ok(seq)
            }
        }
    }

    pub fn flush(&self) -> Result<u64, DurabilityError> {
        let started = std::time::Instant::now();
        let result = self.flush_inner();
        if let Ok((sequence, wrote)) = result {
            if wrote {
                let _ = self.record_commit_latency(started.elapsed().as_secs_f64() * 1000.0);
            }
            Ok(sequence)
        } else {
            result.map(|(sequence, _)| sequence)
        }
    }

    /// How many operations are buffered and not yet written to the store.
    pub fn unwritten(&self) -> usize {
        let ring = self.ring_buffer.lock();
        ring.entries.iter().filter(|entry| !entry.durable).count()
    }

    fn flush_inner(&self) -> Result<(u64, bool), DurabilityError> {
        let mut ring = self.ring_buffer.lock();
        let uncommitted: Vec<(u64, LogOperation)> = ring
            .entries
            .iter()
            .filter(|e| !e.durable)
            .map(|e| (e.seq, e.op.clone()))
            .collect();

        if uncommitted.is_empty() {
            return Ok((ring.durable_seq, false));
        }

        let mut last_flushed = ring.durable_seq;
        match &self.backend {
            WalBackend::Sqlite(conn) => {
                let conn = conn.lock();
                // Rolled back when dropped: a failed operation leaves no transaction open on the connection.
                let tx =
                    rusqlite::Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                for (seq, op) in &uncommitted {
                    Self::apply_op_to_conn(&tx, op)?;
                    last_flushed = *seq;
                }
                tx.commit()?;
            }
            // A connector has no transaction: what it has taken is done, also when a later
            // operation fails, and is not applied a second time.
            WalBackend::Connector(connector) => {
                for (seq, op) in &uncommitted {
                    if let Err(error) = connector_backend::apply_op(
                        connector.as_ref(),
                        &self.connector_writer,
                        *seq,
                        op,
                    ) {
                        Self::mark_durable(&mut ring, last_flushed);
                        return Err(DurabilityError::Connector(error));
                    }
                    last_flushed = *seq;
                }
            }
        }

        Self::mark_durable(&mut ring, last_flushed);

        Ok((last_flushed, true))
    }

    /// Drop from the buffer what is stored: everything up to `sequence`.
    fn mark_durable(ring: &mut NonOverwritingRingBuffer, sequence: u64) {
        ring.durable_seq = sequence;
        ring.entries.retain(|entry| entry.seq > sequence);
    }

    pub fn await_durable_ack(
        &self,
        seq: u64,
        timeout: Option<std::time::Duration>,
    ) -> Result<(), DurabilityError> {
        if self.wal_mode == WalMode::Memory {
            return Ok(());
        }
        let start = std::time::Instant::now();
        let timeout_dur = timeout.unwrap_or(std::time::Duration::from_secs(5));

        loop {
            {
                let ring = self.ring_buffer.lock();
                if ring.durable_seq >= seq {
                    return Ok(());
                }
            }
            let flushed_seq = self.flush()?;
            if flushed_seq >= seq {
                return Ok(());
            }
            if start.elapsed() > timeout_dur {
                return Err(DurabilityError::Timeout(seq));
            }
            std::thread::yield_now();
        }
    }

    pub fn ring_buffer_stats(&self) -> (u64, u64, usize, usize) {
        let ring = self.ring_buffer.lock();
        (
            ring.head,
            ring.durable_seq,
            ring.entries.len(),
            ring.capacity,
        )
    }

    pub fn persist_intent(&self, intent: &SideEffectIntent) -> Result<u64, DurabilityError> {
        let op = LogOperation::PersistIntent {
            intent: intent.clone(),
        };
        self.push_op(op)
    }

    pub fn update_intent_status(
        &self,
        intent_id: &str,
        status: SideEffectStatus,
        result_json: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<u64, DurabilityError> {
        let op = LogOperation::UpdateIntentStatus {
            intent_id: intent_id.to_string(),
            status,
            result_json: result_json.map(|s| s.to_string()),
            error_message: error_message.map(|s| s.to_string()),
            updated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
        };
        let sequence = self.push_op(op)?;
        if !matches!(
            status,
            SideEffectStatus::CommittedIntent | SideEffectStatus::Executed
        ) {
            self.claims.stop_renewing(intent_id);
        }
        Ok(sequence)
    }

    pub fn get_intent(&self, intent_id: &str) -> Result<Option<SideEffectIntent>, DurabilityError> {
        if self.wal_mode == WalMode::Tiered {
            self.flush()?;
        }
        if let Some(connector) = self.storage_connector() {
            return connector
                .get("side_effect_intents", intent_id)
                .map_err(DurabilityError::Connector)?
                .map(connector_backend::intent_from_value)
                .transpose()
                .map_err(DurabilityError::Connector);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier, status, created_at, updated_at, result_json, error_message FROM side_effect_intents WHERE intent_id = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![intent_id])?;
        if let Some(r) = rows.next()? {
            let cap_str: String = r.get(5)?;
            let status_str: String = r.get(6)?;
            Ok(Some(SideEffectIntent {
                intent_id: r.get(0)?,
                step_id: r.get(1)?,
                idempotency_key: r.get(2)?,
                tool_name: r.get(3)?,
                arguments_json: r.get(4)?,
                capability_tier: parse_capability_tier(&cap_str),
                status: parse_side_effect_status(&status_str),
                created_at: r.get(7)?,
                updated_at: r.get(8)?,
                result_json: r.get(9)?,
                error_message: r.get(10)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn get_intent_by_idempotency_key(
        &self,
        key: &str,
    ) -> Result<Option<SideEffectIntent>, DurabilityError> {
        if self.wal_mode == WalMode::Tiered {
            self.flush()?;
        }
        if let Some(connector) = self.storage_connector() {
            let Some(index) = connector
                .get("side_effect_idempotency", key)
                .map_err(DurabilityError::Connector)?
            else {
                return Ok(None);
            };
            let id = index
                .get("intent_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    DurabilityError::Connector("idempotency index is malformed".into())
                })?;
            return connector
                .get("side_effect_intents", id)
                .map_err(DurabilityError::Connector)?
                .map(connector_backend::intent_from_value)
                .transpose()
                .map_err(DurabilityError::Connector);
        }
        let conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let mut stmt = conn.prepare(
            "SELECT intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier, status, created_at, updated_at, result_json, error_message FROM side_effect_intents WHERE idempotency_key = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![key])?;
        if let Some(r) = rows.next()? {
            let cap_str: String = r.get(5)?;
            let status_str: String = r.get(6)?;
            Ok(Some(SideEffectIntent {
                intent_id: r.get(0)?,
                step_id: r.get(1)?,
                idempotency_key: r.get(2)?,
                tool_name: r.get(3)?,
                arguments_json: r.get(4)?,
                capability_tier: parse_capability_tier(&cap_str),
                status: parse_side_effect_status(&status_str),
                created_at: r.get(7)?,
                updated_at: r.get(8)?,
                result_json: r.get(9)?,
                error_message: r.get(10)?,
            }))
        } else {
            Ok(None)
        }
    }

    /// Atomically acquire an irreversible side-effect intent across processes.
    /// The intent is committed before control returns to the caller, so only
    /// the process that inserts it may execute the callback. Any later caller
    /// sees an uncertain intent and must reconcile rather than replay it.
    pub fn claim_irreversible_intent(
        &self,
        intent: &SideEffectIntent,
    ) -> Result<Option<String>, DurabilityError> {
        self.claim_irreversible_row(intent)
            .map(|(result, _)| result)
    }

    /// `claim_irreversible_intent` and the id of the record that holds the step (see `step_record_id`).
    fn claim_irreversible_row(
        &self,
        intent: &SideEffectIntent,
    ) -> Result<(Option<String>, String), DurabilityError> {
        if intent.capability_tier != CapabilityTier::Neither {
            return Err(DurabilityError::InvalidIrreversibleClaimCapability);
        }
        // Drain buffered writes first so the direct SQLite transaction cannot
        // be followed by an older queued intent/status write.
        self.flush()?;
        if let Some(connector) = self.storage_connector() {
            if let Some(index) = connector
                .get("side_effect_idempotency", &intent.idempotency_key)
                .map_err(DurabilityError::Connector)?
            {
                let id = index
                    .get("intent_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&intent.intent_id);
                let Some(mut record) = connector
                    .get("side_effect_intents", id)
                    .map_err(DurabilityError::Connector)?
                else {
                    return Err(DurabilityError::ManualReconciliationRequired {
                        intent_id: id.to_string(),
                        idempotency_key: intent.idempotency_key.clone(),
                    });
                };
                let status = record
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if status == "completed" {
                    if let Some(result) = record
                        .get("result_json")
                        .and_then(serde_json::Value::as_str)
                    {
                        return Ok((Some(result.to_string()), id.to_string()));
                    }
                }
                let revision = record
                    .get("revision")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1);
                record["status"] = serde_json::json!("manual_reconciliation_required");
                record["error_message"]=serde_json::json!(format!("Irreversible side effect has existing state '{status}'; automatic replay is unsafe"));
                record["updated_at"] = serde_json::json!(intent.updated_at);
                record["revision"] = serde_json::json!(connector_backend::next_revision(revision)
                    .map_err(DurabilityError::Connector)?);
                connector
                    .put_if("side_effect_intents", id, record, Some(revision))
                    .map_err(DurabilityError::Connector)?;
                return Err(DurabilityError::ManualReconciliationRequired {
                    intent_id: id.to_string(),
                    idempotency_key: intent.idempotency_key.clone(),
                });
            }
            let mut record = serde_json::to_value(intent)
                .map_err(|e| DurabilityError::Connector(e.to_string()))?;
            record["status"] = serde_json::json!("committed_intent");
            record["capability_tier"] = serde_json::json!("neither");
            record["revision"] = serde_json::json!(1);
            let taken = connector
                .get("side_effect_intents", &intent.intent_id)
                .map_err(DurabilityError::Connector)?
                .is_some();
            let row_id = step_record_id(intent, taken);
            record["intent_id"] = serde_json::json!(row_id);
            connector_backend::persist_indexed_intent(
                connector.as_ref(),
                &intent.idempotency_key,
                &row_id,
                record,
            )
            .map_err(DurabilityError::Connector)?;
            return Ok((None, row_id));
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT intent_id, status, result_json FROM side_effect_intents WHERE idempotency_key = ?1 LIMIT 1",
                params![intent.idempotency_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        // What exists is named by the id it is stored under, not by the one this attempt brings.
        match existing {
            Some((stored_id, status, Some(result))) if status == "completed" => {
                tx.commit()?;
                Ok((Some(result), stored_id))
            }
            Some((stored_id, status, _)) => {
                tx.execute(
                    "UPDATE side_effect_intents SET status = 'manual_reconciliation_required', error_message = ?1, updated_at = ?2 WHERE idempotency_key = ?3",
                    params![
                        format!("Irreversible side effect has existing state '{status}'; automatic replay is unsafe"),
                        intent.updated_at,
                        intent.idempotency_key,
                    ],
                )?;
                tx.commit()?;
                Err(DurabilityError::ManualReconciliationRequired {
                    intent_id: stored_id,
                    idempotency_key: intent.idempotency_key.clone(),
                })
            }
            None => {
                let taken = tx
                    .query_row(
                        "SELECT 1 FROM side_effect_intents WHERE intent_id = ?1",
                        params![intent.intent_id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                let row_id = step_record_id(intent, taken);
                tx.execute(
                    "INSERT INTO side_effect_intents (intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier, status, created_at, updated_at, result_json, error_message) VALUES (?1, ?2, ?3, ?4, ?5, 'neither', 'committed_intent', ?6, ?7, NULL, NULL)",
                    params![
                        row_id,
                        intent.step_id,
                        intent.idempotency_key,
                        intent.tool_name,
                        intent.arguments_json,
                        intent.created_at,
                        intent.updated_at,
                    ],
                )?;
                tx.commit()?;
                Ok((None, row_id))
            }
        }
    }

    /// Prepare a side effect and durably choose whether the host should run it,
    /// query its external status, or reuse a prior completed result.
    pub fn prepare_transactional_side_effect(
        &self,
        intent: &SideEffectIntent,
    ) -> Result<SideEffectPreparation, DurabilityError> {
        self.prepare_claimed_side_effect(intent).map(with_claim)
    }

    /// [`Self::prepare_transactional_side_effect`], with the token of the claim it gave.
    fn prepare_claimed_side_effect(
        &self,
        intent: &SideEffectIntent,
    ) -> Result<(SideEffectPreparation, Option<String>), DurabilityError> {
        let mut claim = None;
        if intent.capability_tier == CapabilityTier::Neither {
            let preparation = match self.claim_irreversible_row(intent)? {
                (Some(result_json), row_id) => SideEffectPreparation::Completed {
                    intent_id: row_id,
                    result_json,
                },
                (None, row_id) => SideEffectPreparation::Execute {
                    intent_id: row_id,
                    claim_token: None,
                },
            };
            return Ok((preparation, None));
        }

        // Drain queued writes before inspecting or mutating the intent table;
        // then serialize decisions across connections with an immediate txn.
        self.flush()?;
        if let Some(connector) = self.storage_connector() {
            let existing_index = connector
                .get("side_effect_idempotency", &intent.idempotency_key)
                .map_err(DurabilityError::Connector)?;
            let preparation = match existing_index {
                None => {
                    let mut record = serde_json::to_value(intent)
                        .map_err(|e| DurabilityError::Connector(e.to_string()))?;
                    record["status"] = serde_json::json!("committed_intent");
                    record["revision"] = serde_json::json!(1);
                    let taken = connector
                        .get("side_effect_intents", &intent.intent_id)
                        .map_err(DurabilityError::Connector)?
                        .is_some();
                    let row_id = step_record_id(intent, taken);
                    record["intent_id"] = serde_json::json!(row_id);
                    if intent.capability_tier == CapabilityTier::StatusLookup {
                        let owner = side_effect_leases::new_owner();
                        side_effect_leases::claim_record(&mut record, &owner, self.claims.now());
                        claim = Some(owner);
                    }
                    connector_backend::persist_indexed_intent(
                        connector.as_ref(),
                        &intent.idempotency_key,
                        &row_id,
                        record,
                    )
                    .map_err(DurabilityError::Connector)?;
                    SideEffectPreparation::Execute {
                        intent_id: row_id,
                        claim_token: None,
                    }
                }
                Some(index) => {
                    let existing_id = index
                        .get("intent_id")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| {
                            DurabilityError::Connector("idempotency index is malformed".into())
                        })?;
                    let mut record = connector
                        .get("side_effect_intents", existing_id)
                        .map_err(DurabilityError::Connector)?
                        .ok_or_else(|| DurabilityError::ManualReconciliationRequired {
                            intent_id: existing_id.to_string(),
                            idempotency_key: intent.idempotency_key.clone(),
                        })?;
                    let existing = connector_backend::intent_from_value(record.clone())
                        .map_err(DurabilityError::Connector)?;
                    if existing.capability_tier != intent.capability_tier {
                        return Err(DurabilityError::ManualReconciliationRequired {
                            intent_id: existing_id.to_string(),
                            idempotency_key: intent.idempotency_key.clone(),
                        });
                    }
                    if existing.tool_name != intent.tool_name
                        || existing.arguments_json != intent.arguments_json
                    {
                        return Err(DurabilityError::WorkflowClaimResolution(format!(
                            "Idempotency key '{}' was reused with different side-effect arguments",
                            intent.idempotency_key
                        )));
                    }
                    match (existing.status, existing.result_json.clone()) {
                        (SideEffectStatus::Completed, Some(result_json)) => {
                            SideEffectPreparation::Completed {
                                intent_id: existing_id.to_string(),
                                result_json,
                            }
                        }
                        (SideEffectStatus::Completed, None)
                        | (SideEffectStatus::ManualReconciliationRequired, _) => {
                            return Err(DurabilityError::ManualReconciliationRequired {
                                intent_id: existing_id.to_string(),
                                idempotency_key: intent.idempotency_key.clone(),
                            })
                        }
                        (_, _) if intent.capability_tier == CapabilityTier::StatusLookup => {
                            SideEffectPreparation::Lookup {
                                intent_id: existing_id.to_string(),
                            }
                        }
                        (_, _) => {
                            let revision = record
                                .get("revision")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(1);
                            record["status"] = serde_json::json!("committed_intent");
                            record["error_message"] = serde_json::Value::Null;
                            record["updated_at"] = serde_json::json!(intent.updated_at);
                            record["revision"] =
                                serde_json::json!(connector_backend::next_revision(revision)
                                    .map_err(DurabilityError::Connector)?);
                            if !connector
                                .put_if("side_effect_intents", existing_id, record, Some(revision))
                                .map_err(DurabilityError::Connector)?
                            {
                                return Err(DurabilityError::WorkflowClaimResolution(
                                    "side-effect intent revision conflict".into(),
                                ));
                            }
                            SideEffectPreparation::Execute {
                                intent_id: existing_id.to_string(),
                                claim_token: None,
                            }
                        }
                    }
                }
            };
            if let (Some(owner), SideEffectPreparation::Execute { intent_id, .. }) =
                (&claim, &preparation)
            {
                self.hold_claim(intent_id, owner);
            }
            return Ok((preparation, claim));
        }
        let mut conn = self
            .sqlite_connection()
            .expect("connector path handled before SQLite access")
            .lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, String, String, String, Option<String>)> = tx
            .query_row(
                "SELECT intent_id, status, capability_tier, tool_name, arguments_json, result_json FROM side_effect_intents WHERE idempotency_key = ?1 LIMIT 1",
                params![intent.idempotency_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            )
            .optional()?;

        let preparation = match existing {
            None => {
                let taken = tx
                    .query_row(
                        "SELECT 1 FROM side_effect_intents WHERE intent_id = ?1",
                        params![intent.intent_id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                let row_id = step_record_id(intent, taken);
                tx.execute(
                    "INSERT INTO side_effect_intents (intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier, status, created_at, updated_at, result_json, error_message) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'committed_intent', ?7, ?8, NULL, NULL)",
                    params![
                        row_id,
                        intent.step_id,
                        intent.idempotency_key,
                        intent.tool_name,
                        intent.arguments_json,
                        capability_tier_name(intent.capability_tier),
                        intent.created_at,
                        intent.updated_at,
                    ],
                )?;
                if intent.capability_tier == CapabilityTier::StatusLookup {
                    let owner = side_effect_leases::new_owner();
                    side_effect_leases::claim_row(&tx, &row_id, &owner, self.claims.now())?;
                    claim = Some(owner);
                }
                SideEffectPreparation::Execute {
                    intent_id: row_id,
                    claim_token: None,
                }
            }
            Some((existing_id, status, tier, tool_name, arguments_json, result_json)) => {
                let existing_tier = parse_capability_tier(&tier);
                if existing_tier != intent.capability_tier {
                    return Err(DurabilityError::ManualReconciliationRequired {
                        intent_id: existing_id,
                        idempotency_key: intent.idempotency_key.clone(),
                    });
                }
                if tool_name != intent.tool_name || arguments_json != intent.arguments_json {
                    return Err(DurabilityError::WorkflowClaimResolution(format!(
                        "Idempotency key '{}' was reused with different side-effect arguments",
                        intent.idempotency_key
                    )));
                }
                match (status.as_str(), result_json) {
                    ("completed", Some(result_json)) => SideEffectPreparation::Completed {
                        intent_id: existing_id,
                        result_json,
                    },
                    ("completed", None) => {
                        return Err(DurabilityError::ManualReconciliationRequired {
                            intent_id: existing_id,
                            idempotency_key: intent.idempotency_key.clone(),
                        });
                    }
                    ("manual_reconciliation_required", _) => {
                        return Err(DurabilityError::ManualReconciliationRequired {
                            intent_id: existing_id,
                            idempotency_key: intent.idempotency_key.clone(),
                        });
                    }
                    (_, _) if intent.capability_tier == CapabilityTier::StatusLookup => {
                        SideEffectPreparation::Lookup {
                            intent_id: existing_id,
                        }
                    }
                    (_, _) => {
                        tx.execute(
                            "UPDATE side_effect_intents SET status = 'committed_intent', error_message = NULL, updated_at = ?1 WHERE intent_id = ?2",
                            params![intent.updated_at, existing_id],
                        )?;
                        SideEffectPreparation::Execute {
                            intent_id: existing_id,
                            claim_token: None,
                        }
                    }
                }
            }
        };
        tx.commit()?;
        drop(conn);
        if let (Some(owner), SideEffectPreparation::Execute { intent_id, .. }) =
            (&claim, &preparation)
        {
            self.hold_claim(intent_id, owner);
        }
        Ok((preparation, claim))
    }

    /// Resolve a status lookup requested by `prepare_transactional_side_effect`.
    /// A found result completes the intent; an explicit miss authorizes retry;
    /// lookup failures require manual reconciliation.
    pub fn resolve_side_effect_status_lookup(
        &self,
        intent_id: &str,
        lookup: Result<Option<String>, String>,
    ) -> Result<SideEffectPreparation, DurabilityError> {
        self.resolve_claimed_status_lookup(intent_id, lookup)
            .map(with_claim)
    }

    /// [`Self::resolve_side_effect_status_lookup`], with the token of the claim it gave.
    fn resolve_claimed_status_lookup(
        &self,
        intent_id: &str,
        lookup: Result<Option<String>, String>,
    ) -> Result<(SideEffectPreparation, Option<String>), DurabilityError> {
        let intent = self.get_intent(intent_id)?.ok_or_else(|| {
            DurabilityError::WorkflowClaimResolution(format!(
                "Unknown side-effect intent '{intent_id}'"
            ))
        })?;
        if intent.capability_tier != CapabilityTier::StatusLookup {
            return Err(DurabilityError::WorkflowClaimResolution(
                "status lookup can only resolve StatusLookup intents".into(),
            ));
        }
        match intent.status {
            SideEffectStatus::Completed => {
                if let Some(result_json) = intent.result_json {
                    return Ok((
                        SideEffectPreparation::Completed {
                            intent_id: intent_id.to_string(),
                            result_json,
                        },
                        None,
                    ));
                }
                return Err(DurabilityError::WorkflowClaimResolution(
                    "completed side-effect intent has no result".into(),
                ));
            }
            SideEffectStatus::ManualReconciliationRequired => {
                return Err(DurabilityError::ManualReconciliationRequired {
                    intent_id: intent.intent_id,
                    idempotency_key: intent.idempotency_key,
                });
            }
            SideEffectStatus::PendingIntent
            | SideEffectStatus::CommittedIntent
            | SideEffectStatus::Executed
            | SideEffectStatus::Failed => {}
        }
        match lookup {
            Ok(Some(result_json)) => {
                let seq = self.update_intent_status(
                    intent_id,
                    SideEffectStatus::Completed,
                    Some(&result_json),
                    None,
                )?;
                self.await_durable_ack(seq, None)?;
                Ok((
                    SideEffectPreparation::Completed {
                        intent_id: intent_id.to_string(),
                        result_json,
                    },
                    None,
                ))
            }
            Ok(None) => match self.authorize_retry(intent_id)? {
                Some(owner) => Ok((
                    SideEffectPreparation::Execute {
                        intent_id: intent_id.to_string(),
                        claim_token: None,
                    },
                    Some(owner),
                )),
                None => Err(DurabilityError::WorkflowClaimResolution(format!(
                    "Side-effect intent '{intent_id}' is held by a worker that may still be running it; it must finish, or be set to failed, before a retry (the claim of a worker whose process is gone runs out within a minute)"
                ))),
            },
            Err(error) => {
                let seq = self.update_intent_status(
                    intent_id,
                    SideEffectStatus::ManualReconciliationRequired,
                    None,
                    Some(&error),
                )?;
                self.await_durable_ack(seq, None)?;
                Err(DurabilityError::ManualReconciliationRequired {
                    intent_id: intent_id.to_string(),
                    idempotency_key: intent.idempotency_key,
                })
            }
        }
    }

    /// Durably record a callback result using the retry policy attached to the
    /// intent's capability tier. With the `claim_token` the worker was given, the result is
    /// refused once the claim is another worker's; without one, the claim this store holds is
    /// checked.
    pub fn finish_transactional_side_effect(
        &self,
        intent_id: &str,
        claim_token: Option<&str>,
        result: Result<&str, &str>,
    ) -> Result<(), DurabilityError> {
        let intent = self.get_intent(intent_id)?.ok_or_else(|| {
            DurabilityError::WorkflowClaimResolution(format!(
                "Unknown side-effect intent '{intent_id}'"
            ))
        })?;
        let (status, result_json, error) = match result {
            Ok(result_json) => (SideEffectStatus::Completed, Some(result_json), None),
            Err(error) => (
                if intent.capability_tier == CapabilityTier::Neither {
                    SideEffectStatus::ManualReconciliationRequired
                } else {
                    SideEffectStatus::Failed
                },
                None,
                Some(error),
            ),
        };
        if intent.capability_tier == CapabilityTier::StatusLookup {
            return self.finish_claimed_side_effect(
                intent_id,
                claim_token,
                status,
                result_json,
                error,
            );
        }
        // No claim is given for the other tiers, so no token can be theirs.
        if claim_token.is_some() {
            return Err(side_effect_leases::taken_over(intent_id));
        }
        let callback_succeeded = status == SideEffectStatus::Completed;
        if !matches!(
            intent.status,
            SideEffectStatus::CommittedIntent | SideEffectStatus::Executed
        ) && !(callback_succeeded
            && intent.status == SideEffectStatus::ManualReconciliationRequired)
        {
            return Err(DurabilityError::WorkflowClaimResolution(format!(
                "Side-effect intent '{intent_id}' cannot be completed from status {:?}",
                intent.status
            )));
        }
        let seq = self.update_intent_status(intent_id, status, result_json, error)?;
        self.await_durable_ack(seq, None)
    }

    pub fn execute_transactional_side_effect<F, S>(
        &self,
        intent: &mut SideEffectIntent,
        execute_tool: F,
        status_lookup: Option<S>,
    ) -> Result<String, DurabilityError>
    where
        F: FnOnce(&str) -> Result<String, String>,
        S: FnOnce(&str) -> Result<Option<String>, String>,
    {
        let (preparation, mut claim) = self.prepare_claimed_side_effect(intent)?;
        let intent_id = match &preparation {
            SideEffectPreparation::Execute { intent_id, .. }
            | SideEffectPreparation::Lookup { intent_id }
            | SideEffectPreparation::Completed { intent_id, .. } => intent_id.clone(),
        };
        if let SideEffectPreparation::Completed { result_json, .. } = preparation {
            return Ok(result_json);
        }
        if matches!(preparation, SideEffectPreparation::Lookup { .. }) {
            let lookup = match status_lookup {
                Some(status_lookup) => status_lookup(&intent.idempotency_key),
                None => Err("Status lookup required but not provided".into()),
            };
            let (resolved, retry) = self.resolve_claimed_status_lookup(&intent_id, lookup)?;
            claim = retry;
            match resolved {
                SideEffectPreparation::Completed { result_json, .. } => return Ok(result_json),
                SideEffectPreparation::Execute { .. } => {}
                SideEffectPreparation::Lookup { .. } => unreachable!("status lookup resolved"),
            }
        }
        // Nobody else finishes this claim: stop renewing it however the call ends, also when the
        // tool panics or its result cannot be written.
        let _running = claim.is_some().then(|| StopRenewing(self, &intent_id));
        match execute_tool(&intent.arguments_json) {
            Ok(output) => {
                self.finish_transactional_side_effect(&intent_id, claim.as_deref(), Ok(&output))?;
                Ok(output)
            }
            Err(error) => {
                self.finish_transactional_side_effect(&intent_id, claim.as_deref(), Err(&error))?;
                Err(DurabilityError::ExecutionFailed(error))
            }
        }
    }
}

/// The preparation, with the token of the claim it gave.
fn with_claim(
    (mut preparation, claim): (SideEffectPreparation, Option<String>),
) -> SideEffectPreparation {
    if let SideEffectPreparation::Execute { claim_token, .. } = &mut preparation {
        *claim_token = claim;
    }
    preparation
}

struct StopRenewing<'a>(&'a SqliteWalLogger, &'a str);

impl Drop for StopRenewing<'_> {
    fn drop(&mut self) {
        self.0.claims.stop_renewing(self.1);
    }
}

fn parse_capability_tier(s: &str) -> CapabilityTier {
    match s {
        "stable_idempotency" => CapabilityTier::StableIdempotency,
        "status_lookup" => CapabilityTier::StatusLookup,
        _ => CapabilityTier::Neither,
    }
}

fn capability_tier_name(tier: CapabilityTier) -> &'static str {
    match tier {
        CapabilityTier::StableIdempotency => "stable_idempotency",
        CapabilityTier::StatusLookup => "status_lookup",
        CapabilityTier::Neither => "neither",
    }
}

/// The id of the record that holds one step of an intent. An intent has many steps, each with its own idempotency key,
/// but a record id is unique: the first step of an intent is stored under the intent's own id (so `get_intent(intent_id)`
/// finds it) and any later step under `<intent_id>#<step_id>`; a step is found again by its idempotency key.
fn step_record_id(intent: &SideEffectIntent, taken: bool) -> String {
    if taken {
        format!("{}#{}", intent.intent_id, intent.step_id)
    } else {
        intent.intent_id.clone()
    }
}

fn side_effect_status_name(status: SideEffectStatus) -> &'static str {
    match status {
        SideEffectStatus::PendingIntent => "pending_intent",
        SideEffectStatus::CommittedIntent => "committed_intent",
        SideEffectStatus::Executed => "executed",
        SideEffectStatus::Completed => "completed",
        SideEffectStatus::Failed => "failed",
        SideEffectStatus::ManualReconciliationRequired => "manual_reconciliation_required",
    }
}

fn parse_side_effect_status(s: &str) -> SideEffectStatus {
    match s {
        "pending_intent" => SideEffectStatus::PendingIntent,
        "committed_intent" => SideEffectStatus::CommittedIntent,
        "executed" => SideEffectStatus::Executed,
        "completed" => SideEffectStatus::Completed,
        "failed" => SideEffectStatus::Failed,
        _ => SideEffectStatus::ManualReconciliationRequired,
    }
}

#[cfg(test)]
mod side_effect_lease_tests;

#[cfg(test)]
mod runner_checkpoint_store_tests {
    use super::{
        sqlite_path_is_memory, CapabilityTier, DurabilityError, OverflowPolicy,
        RunnerCheckpointStatus, RunnerSessionMessage, SideEffectIntent, SideEffectPreparation,
        SideEffectStatus, SqliteWalLogger, WalMode,
    };
    use crate::InMemoryStorageConnector;
    use ish_data_plane::types::MessagePart;
    use rusqlite::params;
    use std::sync::{Arc, Barrier};

    #[test]
    fn persistence_constructor_defaults_and_names_are_normalized_in_core() {
        assert_eq!(
            SqliteWalLogger::normalize_options(None, None, None).unwrap(),
            (WalMode::DiskSync, 1024, OverflowPolicy::Reject)
        );
        assert_eq!(
            SqliteWalLogger::normalize_options(Some("tiered"), Some(64), Some("block")).unwrap(),
            (WalMode::Tiered, 64, OverflowPolicy::Block)
        );
        assert!(SqliteWalLogger::normalize_options(Some("unknown"), None, None).is_err());
        assert!(SqliteWalLogger::normalize_options(None, None, Some("unknown")).is_err());
    }

    #[test]
    fn commit_latency_is_sampled_at_rust_write_and_tiered_flush_boundaries() {
        let immediate = SqliteWalLogger::in_memory().unwrap();
        immediate.start_trace("timed", "agent", "", 1.0).unwrap();
        assert_eq!(immediate.commit_latency_samples().len(), 1);
        immediate.flush().unwrap();
        assert_eq!(immediate.commit_latency_samples().len(), 1);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timing.sqlite");
        let tiered = SqliteWalLogger::open_with_options(
            path.to_str(),
            Some(WalMode::Tiered),
            8,
            OverflowPolicy::Reject,
        )
        .unwrap();
        tiered.start_trace("buffered", "agent", "", 1.0).unwrap();
        assert!(tiered.commit_latency_samples().is_empty());
        tiered.flush().unwrap();
        assert_eq!(tiered.commit_latency_samples().len(), 1);
        tiered.flush().unwrap();
        assert_eq!(tiered.commit_latency_samples().len(), 1);
    }

    #[test]
    fn trace_status_is_normalized_for_sqlite_and_connector_reads() {
        let sqlite = SqliteWalLogger::in_memory().unwrap();
        let connector = SqliteWalLogger::from_connector(
            Arc::new(InMemoryStorageConnector::new()),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        for logger in [&sqlite, &connector] {
            logger.start_trace("failed", "agent", "", 1.0).unwrap();
            logger.finish_trace("failed", 2.0, "FaIlEd").unwrap();
            logger.start_trace("empty", "agent", "", 3.0).unwrap();
            logger.finish_trace("empty", 4.0, "").unwrap();
            let traces = logger.list_traces(10).unwrap();
            assert_eq!(
                traces.iter().find(|trace| trace.0 == "failed").unwrap().2,
                "failed"
            );
            assert_eq!(
                traces.iter().find(|trace| trace.0 == "empty").unwrap().2,
                "completed"
            );
        }
    }

    #[test]
    fn persistence_diagnostics_and_latency_samples_are_bounded_rust_state() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        logger.set_diagnostic_capacity(2).unwrap();
        for index in 0..3 {
            logger.record_diagnostic(
                "write",
                "OSError",
                &format!("failure-{index}"),
                index as f64,
            );
            logger.record_commit_latency(index as f64).unwrap();
        }
        let diagnostics = logger.diagnostics();
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0]["message"], "failure-1");
        assert_eq!(diagnostics[1]["message"], "failure-2");
        logger.clear_diagnostics();
        assert!(logger.diagnostics().is_empty());
        assert_eq!(logger.commit_latency_samples(), vec![0.0, 1.0, 2.0]);
        assert!(logger.set_diagnostic_capacity(0).is_err());
        assert!(logger.record_commit_latency(f64::NAN).is_err());
    }

    #[test]
    fn persistence_open_defaults_are_resolved_by_rust() {
        assert!(sqlite_path_is_memory(None).unwrap());
        assert!(sqlite_path_is_memory(Some(":memory:")).unwrap());
        assert!(sqlite_path_is_memory(Some("sqlite:///:memory:")).unwrap());
        assert!(!sqlite_path_is_memory(Some("sqlite:///traces.db")).unwrap());
        assert!(sqlite_path_is_memory(Some("postgresql://localhost/db")).is_err());

        let memory = SqliteWalLogger::open_with_options(None, None, 16, OverflowPolicy::Reject)
            .expect("pathless default should create an in-memory store");
        assert_eq!(memory.wal_mode(), WalMode::Memory);

        let sentinel =
            SqliteWalLogger::open_with_options(Some(":memory:"), None, 16, OverflowPolicy::Reject)
                .expect("the SQLite memory sentinel should use in-memory storage by default");
        assert_eq!(sentinel.wal_mode(), WalMode::Memory);

        assert!(SqliteWalLogger::open_with_options(
            None,
            Some(WalMode::DiskSync),
            16,
            OverflowPolicy::Reject,
        )
        .is_err());
    }

    #[test]
    fn sqlite_dsn_keeps_windows_drive_paths() {
        for (dsn, path) in [
            (r"sqlite:///C:\data\agents.db", r"C:\data\agents.db"),
            ("sqlite:///d:/data/agents.db", "d:/data/agents.db"),
            ("sqlite:////var/agents.db", "/var/agents.db"),
            ("sqlite:///agents.db", "/agents.db"),
        ] {
            assert_eq!(
                super::parse_sqlite_dsn(dsn).unwrap(),
                ("sqlite".to_string(), Some(path.to_string()))
            );
        }
    }

    #[test]
    fn a_file_uri_store_is_the_owner_only_file_it_names() {
        #[cfg(unix)]
        let _umask = crate::store_file_tests::Umask022::set();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("traces.db");
        let uri = crate::store_file_tests::file_uri(&path, "mode=rwc");
        let (logger, _) =
            SqliteWalLogger::open_sqlite_path(Some(&uri), None, 16, OverflowPolicy::Reject)
                .unwrap();
        logger.start_trace("t", "agent", "prompt", 1.0).unwrap();
        assert!(path.is_file());
        assert!(
            !std::path::Path::new("file:").exists(),
            "no folder named after the URI"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&directory.path().join("nested/traces.db-wal")), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
        drop(logger);
    }

    #[cfg(unix)]
    #[test]
    fn persistence_store_is_owner_only_including_wal_and_shm() {
        use std::os::unix::fs::PermissionsExt;
        crate::store_file_tests::with_umask_022(|| {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("nested").join("traces.db");
            let (logger, _) =
                SqliteWalLogger::open_sqlite_path(path.to_str(), None, 16, OverflowPolicy::Reject)
                    .unwrap();
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&directory.path().join("nested/traces.db-wal")), 0o600);
            assert_eq!(mode(&directory.path().join("nested/traces.db-shm")), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            drop(logger);
        });
    }

    #[test]
    fn persistence_open_parses_dsns_and_creates_parent_directories() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("traces.db");
        let dsn = format!("sqlite:{}", path.display());
        let logger =
            SqliteWalLogger::open_with_options(Some(&dsn), None, 16, OverflowPolicy::Reject)
                .unwrap();
        assert_eq!(logger.wal_mode(), WalMode::DiskSync);
        assert!(path.is_file());
        assert!(SqliteWalLogger::open_with_options(
            Some("postgresql://localhost/db"),
            None,
            16,
            OverflowPolicy::Reject,
        )
        .err()
        .unwrap()
        .contains("postgresql"));
    }

    #[test]
    fn persistence_trace_and_workflow_lists_cap_large_limits() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        logger.sqlite_connection().unwrap().lock().execute_batch(
            "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM ids WHERE id < 10001)
             INSERT INTO traces (trace_id, agent_name) SELECT id, 'agent' FROM ids;
             WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM ids WHERE id < 10001)
             INSERT INTO step_snapshots (snapshot_id, workflow_id, step_name, status, created_at)
             SELECT id, id, 'step', 'completed', 0 FROM ids;",
        ).unwrap();

        assert_eq!(logger.list_traces(usize::MAX).unwrap().len(), 10_000);
        assert_eq!(logger.list_spans_by_trace().unwrap().len(), 10_000);
        assert_eq!(logger.list_workflows(usize::MAX).unwrap().len(), 10_000);
    }

    fn state(label: &str) -> String {
        serde_json::json!({
            "checkpoint_version": 1,
            "label": label,
            "history": []
        })
        .to_string()
    }

    #[test]
    fn runner_checkpoint_cas_reopens_and_verifies_digest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runner-checkpoints.sqlite");
        let ready = state("initial");
        {
            let logger = SqliteWalLogger::new(&path).unwrap();
            let record = logger
                .save_runner_checkpoint(
                    "run-1",
                    None,
                    0,
                    RunnerCheckpointStatus::Ready,
                    &ready,
                    1.0,
                )
                .unwrap();
            assert_eq!(record.revision, 1);
            assert_eq!(record.sequence, 0);
            assert_eq!(record.digest, crate::crypto::hash_sha256(ready.as_bytes()));

            let in_flight = logger
                .save_runner_checkpoint(
                    "run-1",
                    Some(1),
                    0,
                    RunnerCheckpointStatus::ModelInFlight,
                    &ready,
                    2.0,
                )
                .unwrap();
            assert_eq!(in_flight.revision, 2);

            let next = state("completed-turn-1");
            let ready = logger
                .save_runner_checkpoint(
                    "run-1",
                    Some(2),
                    1,
                    RunnerCheckpointStatus::Ready,
                    &next,
                    3.0,
                )
                .unwrap();
            assert_eq!(ready.revision, 3);
            assert_eq!(ready.sequence, 1);
            assert!(logger
                .save_runner_checkpoint(
                    "run-1",
                    Some(2),
                    2,
                    RunnerCheckpointStatus::Ready,
                    &next,
                    4.0,
                )
                .unwrap_err()
                .contains("revision conflict"));
        }

        let reopened = SqliteWalLogger::new(&path).unwrap();
        let restored = reopened.latest_runner_checkpoint("run-1").unwrap().unwrap();
        assert_eq!(restored.revision, 3);
        assert_eq!(restored.sequence, 1);
        assert_eq!(restored.status, RunnerCheckpointStatus::Ready);
        assert_eq!(restored.state_json, state("completed-turn-1"));
        assert!(reopened.get_runner_checkpoint("missing").unwrap().is_none());
    }

    #[test]
    fn uncertain_runner_checkpoint_requires_explicit_reconciliation() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let before = state("last-safe-boundary");
        logger
            .save_runner_checkpoint(
                "uncertain-run",
                None,
                4,
                RunnerCheckpointStatus::Ready,
                &before,
                1.0,
            )
            .unwrap();
        logger
            .save_runner_checkpoint(
                "uncertain-run",
                Some(1),
                4,
                RunnerCheckpointStatus::ToolInFlight,
                &before,
                2.0,
            )
            .unwrap();
        let uncertain = logger
            .save_runner_checkpoint(
                "uncertain-run",
                Some(2),
                4,
                RunnerCheckpointStatus::Uncertain,
                &before,
                3.0,
            )
            .unwrap();
        assert_eq!(uncertain.status, RunnerCheckpointStatus::Uncertain);
        assert!(logger
            .save_runner_checkpoint(
                "uncertain-run",
                Some(3),
                5,
                RunnerCheckpointStatus::Ready,
                &state("unsafe-replay"),
                4.0,
            )
            .unwrap_err()
            .contains("explicit reconciliation"));

        let reconciled = logger
            .reconcile_runner_checkpoint("uncertain-run", 3, 5, &state("verified-tool-result"), 5.0)
            .unwrap();
        assert_eq!(reconciled.status, RunnerCheckpointStatus::Ready);
        assert_eq!(reconciled.revision, 4);
        assert_eq!(reconciled.sequence, 5);

        logger
            .save_runner_checkpoint(
                "model-run",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &before,
                6.0,
            )
            .unwrap();
        logger
            .save_runner_checkpoint(
                "model-run",
                Some(1),
                0,
                RunnerCheckpointStatus::ModelInFlight,
                &before,
                7.0,
            )
            .unwrap();
        assert_eq!(
            logger
                .reconcile_runner_checkpoint(
                    "model-run",
                    2,
                    1,
                    &state("verified-model-result"),
                    8.0
                )
                .unwrap()
                .status,
            RunnerCheckpointStatus::Ready
        );
    }

    /// A run that waits for a job or an event is not uncertain: an ordinary save resumes it, and
    /// there is nothing to reconcile.
    #[test]
    fn a_waiting_runner_checkpoint_is_resumed_by_a_save_and_not_by_reconciliation() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        for (run, waiting) in [
            ("job", RunnerCheckpointStatus::PendingAsyncJob),
            ("event", RunnerCheckpointStatus::PendingEvent),
        ] {
            let at = state("waiting");
            let save = |revision, status| {
                logger.save_runner_checkpoint(run, revision, 0, status, &at, 1.0)
            };
            save(None, RunnerCheckpointStatus::Ready).unwrap();
            save(Some(1), RunnerCheckpointStatus::ModelInFlight).unwrap();
            save(Some(2), waiting).unwrap();
            assert!(logger
                .reconcile_runner_checkpoint(run, 3, 0, &at, 2.0)
                .unwrap_err()
                .contains("not in an uncertain state"));
            save(Some(3), RunnerCheckpointStatus::Ready).unwrap();
        }
    }

    #[test]
    fn runner_checkpoint_reconciliation_stores_rust_canonical_json() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let initial = state("in-flight");
        logger
            .save_runner_checkpoint(
                "canonical-run",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &initial,
                1.0,
            )
            .unwrap();
        logger
            .save_runner_checkpoint(
                "canonical-run",
                Some(1),
                0,
                RunnerCheckpointStatus::ModelInFlight,
                &initial,
                2.0,
            )
            .unwrap();

        let reconciled = logger
            .reconcile_runner_checkpoint(
                "canonical-run",
                2,
                1,
                r#"{ "sequence": 1, "label": "verified", "checkpoint_version": 1, "ratio": 1.25 }"#,
                3.0,
            )
            .unwrap();
        let expected = serde_json::json!({
            "checkpoint_version": 1,
            "label": "verified",
            "ratio": 1.25,
            "sequence": 1
        })
        .to_string();
        assert_eq!(reconciled.status, RunnerCheckpointStatus::Ready);
        assert_eq!(reconciled.state_json, expected);
        assert_eq!(
            reconciled.digest,
            crate::crypto::hash_sha256(expected.as_bytes())
        );
    }

    #[test]
    fn runner_checkpoint_validates_version_size_status_and_timestamp() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        for invalid in [
            "[]",
            "{\"checkpoint_version\":2}",
            "{\"checkpoint_version\":1,\"n\":NaN}",
        ] {
            assert!(logger
                .save_runner_checkpoint(
                    "invalid",
                    None,
                    0,
                    RunnerCheckpointStatus::Ready,
                    invalid,
                    1.0,
                )
                .is_err());
        }
        let oversized = format!(
            "{{\"checkpoint_version\":1,\"body\":\"{}\"}}",
            "x".repeat(16 * 1024 * 1024)
        );
        assert!(logger
            .save_runner_checkpoint(
                "oversized",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &oversized,
                1.0,
            )
            .unwrap_err()
            .contains("exceeds"));
        assert!(logger
            .save_runner_checkpoint(
                "bad-time",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &state("x"),
                f64::NAN,
            )
            .is_err());
        assert!(logger
            .save_runner_checkpoint(
                "inflight-first",
                None,
                0,
                RunnerCheckpointStatus::ModelInFlight,
                &state("x"),
                1.0,
            )
            .unwrap_err()
            .contains("start in ready"));
    }

    #[test]
    fn runner_checkpoint_cas_is_atomic_across_logger_connections() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runner-cas-race.sqlite");
        let first = SqliteWalLogger::new(&path).unwrap();
        let second = SqliteWalLogger::new(&path).unwrap();
        first
            .save_runner_checkpoint(
                "race",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &state("initial"),
                1.0,
            )
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let left_barrier = barrier.clone();
        let first_writer = first.clone();
        let left = std::thread::spawn(move || {
            left_barrier.wait();
            first_writer.save_runner_checkpoint(
                "race",
                Some(1),
                1,
                RunnerCheckpointStatus::Ready,
                &state("left"),
                2.0,
            )
        });
        let right_barrier = barrier.clone();
        let right = std::thread::spawn(move || {
            right_barrier.wait();
            second.save_runner_checkpoint(
                "race",
                Some(1),
                1,
                RunnerCheckpointStatus::Ready,
                &state("right"),
                2.0,
            )
        });
        let outcomes = [left.join().unwrap(), right.join().unwrap()];
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(outcomes.iter().filter(|result| result.is_err()).count(), 1);
        assert_eq!(
            first
                .get_runner_checkpoint("race")
                .unwrap()
                .unwrap()
                .revision,
            2
        );
    }

    #[test]
    fn runner_checkpoint_read_rejects_tampered_digest() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        logger
            .save_runner_checkpoint(
                "tampered",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &state("valid"),
                1.0,
            )
            .unwrap();
        logger
            .sqlite_connection()
            .unwrap()
            .lock()
            .execute(
                "UPDATE runner_checkpoints SET state_json = ?1 WHERE run_id = ?2",
                params![state("modified"), "tampered"],
            )
            .unwrap();
        assert!(logger
            .get_runner_checkpoint("tampered")
            .unwrap_err()
            .contains("digest mismatch"));
    }

    #[test]
    fn checkpoint_completion_is_atomic_with_session_messages_and_survives_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runner-completion.sqlite");
        let session_id = "session-atomic";
        {
            let logger = SqliteWalLogger::new(&path).unwrap();
            logger
                .save_runner_checkpoint(
                    "completed-run",
                    None,
                    2,
                    RunnerCheckpointStatus::Ready,
                    &state("safe-boundary"),
                    10.0,
                )
                .unwrap();
            let messages = vec![
                RunnerSessionMessage {
                    role: "assistant".into(),
                    content: vec![MessagePart::text("Calling tool")],
                    tool_calls_json: Some("[]".into()),
                    tool_call_id: None,
                    name: None,
                },
                RunnerSessionMessage {
                    role: "tool".into(),
                    content: vec![MessagePart::text("Tool result")],
                    tool_calls_json: None,
                    tool_call_id: Some("call-1".into()),
                    name: Some("lookup".into()),
                },
            ];

            let stale = logger
                .complete_runner_checkpoint("completed-run", 9, 11.0, Some(session_id), &messages)
                .unwrap_err();
            assert!(stale.contains("revision conflict"));
            assert_eq!(
                logger
                    .get_runner_checkpoint("completed-run")
                    .unwrap()
                    .unwrap()
                    .status,
                RunnerCheckpointStatus::Ready
            );
            assert!(logger.get_session_messages(session_id).unwrap().is_empty());

            let completed = logger
                .complete_runner_checkpoint("completed-run", 1, 11.0, Some(session_id), &messages)
                .unwrap();
            assert_eq!(completed.status, RunnerCheckpointStatus::Completed);
            assert_eq!(completed.revision, 2);
        }

        let reopened = SqliteWalLogger::new(&path).unwrap();
        let checkpoint = reopened
            .get_runner_checkpoint("completed-run")
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.status, RunnerCheckpointStatus::Completed);
        assert_eq!(checkpoint.revision, 2);
        let rows = reopened.get_session_messages(session_id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "assistant");
        assert_eq!(rows[1].0, "tool");
        let timestamps: Vec<f64> = {
            let conn = reopened.sqlite_connection().expect("SQLite logger").lock();
            let mut stmt = conn
                .prepare("SELECT created_at FROM session_messages WHERE session_id = ?1 ORDER BY created_at")
                .unwrap();
            stmt.query_map([session_id], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(timestamps, [11.0, f64::from_bits(11.0f64.to_bits() + 1)]);
        assert!(timestamps.windows(2).all(|pair| pair[0] < pair[1]));
    }

    /// The messages of a turn with every part type: text, an image, reasoning with every field, tool
    /// calls, and a tool result with its call id.
    fn every_part_type() -> Vec<RunnerSessionMessage> {
        let image = MessagePart::Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        let calls = vec![ish_data_plane::types::ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: serde_json::json!({"z": 1, "a": [1.5, "x"]}),
        }];
        vec![
            RunnerSessionMessage {
                role: "user".into(),
                content: vec![MessagePart::text("look"), image.clone()],
                tool_calls_json: None,
                tool_call_id: None,
                name: None,
            },
            RunnerSessionMessage {
                role: "assistant".into(),
                content: vec![
                    MessagePart::Reasoning {
                        text: Some("thinking".into()),
                        signature: Some("sig".into()),
                        encrypted: Some("enc".into()),
                        provider_data: Some(serde_json::json!({"id": "rs_1", "n": 1.25})),
                    },
                    MessagePart::text("calling"),
                ],
                tool_calls_json: Some(serde_json::to_string(&calls).unwrap()),
                tool_call_id: None,
                name: None,
            },
            RunnerSessionMessage {
                role: "assistant".into(),
                content: vec![],
                tool_calls_json: Some(serde_json::to_string(&calls).unwrap()),
                tool_call_id: None,
                name: None,
            },
            RunnerSessionMessage {
                role: "tool".into(),
                content: vec![MessagePart::text("result"), image],
                tool_calls_json: None,
                tool_call_id: Some("call_1".into()),
                name: Some("lookup".into()),
            },
        ]
    }

    fn assert_round_trip(label: &str, rows: Vec<super::SessionMessageRow>) {
        let expected = every_part_type();
        assert_eq!(rows.len(), expected.len(), "{label}");
        for (row, message) in rows.into_iter().zip(expected) {
            assert_eq!(row.0, message.role, "{label}");
            assert_eq!(row.1, message.content, "{label}");
            let calls = |text: Option<&str>| {
                text.map(|text| {
                    serde_json::from_str::<Vec<ish_data_plane::types::ToolCall>>(text).unwrap()
                })
            };
            assert_eq!(
                calls(row.2.as_deref()),
                calls(message.tool_calls_json.as_deref()),
                "{label}"
            );
            assert_eq!(row.3, message.tool_call_id, "{label}");
            assert_eq!(row.4, message.name, "{label}");
        }
    }

    #[test]
    fn session_messages_round_trip_every_part_type() {
        let directory = tempfile::tempdir().unwrap();
        let loggers = [
            ("memory", SqliteWalLogger::in_memory().unwrap()),
            (
                "disk",
                SqliteWalLogger::new(directory.path().join("disk.sqlite")).unwrap(),
            ),
            (
                "tiered",
                SqliteWalLogger::new_with_mode(
                    directory.path().join("tiered.sqlite"),
                    super::WalMode::Tiered,
                    16,
                    super::OverflowPolicy::Reject,
                )
                .unwrap(),
            ),
            (
                "connector",
                SqliteWalLogger::from_connector(
                    Arc::new(InMemoryStorageConnector::new()),
                    super::WalMode::Memory,
                    16,
                    super::OverflowPolicy::Reject,
                ),
            ),
        ];
        for (label, logger) in &loggers {
            for (index, message) in every_part_type().iter().enumerate() {
                logger
                    .save_session_message(
                        "session",
                        &message.role,
                        &message.content,
                        message.tool_calls_json.as_deref(),
                        message.tool_call_id.as_deref(),
                        message.name.as_deref(),
                        1.0 + index as f64,
                    )
                    .unwrap();
            }
            assert_round_trip(label, logger.get_session_messages("session").unwrap());

            logger
                .save_runner_checkpoint(
                    "run",
                    None,
                    0,
                    RunnerCheckpointStatus::Ready,
                    &state("ready"),
                    1.0,
                )
                .unwrap();
            logger
                .complete_runner_checkpoint("run", 1, 2.0, Some("completed"), &every_part_type())
                .unwrap();
            assert_round_trip(label, logger.get_session_messages("completed").unwrap());
        }
    }

    /// A store written by 0.2.0 kept only the text of a message: each row loads as one text part, a row
    /// without text as no part, and new rows keep every part.
    #[test]
    fn a_0_2_0_session_message_table_is_migrated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old.sqlite");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_messages (session_id TEXT, role TEXT, content TEXT, tool_calls_json TEXT, tool_call_id TEXT, name TEXT, created_at REAL);
                 INSERT INTO session_messages VALUES ('s', 'user', 'hello \"quoted\"', NULL, NULL, NULL, 1.0);
                 INSERT INTO session_messages VALUES ('s', 'assistant', NULL, '[{\"id\":\"c\",\"name\":\"t\",\"arguments\":{}}]', NULL, NULL, 2.0);",
            )
            .unwrap();
        }
        let logger = SqliteWalLogger::new(&path).unwrap();
        logger
            .save_session_message(
                "s",
                "tool",
                &every_part_type()[3].content,
                None,
                Some("c"),
                None,
                3.0,
            )
            .unwrap();
        let rows = logger.get_session_messages("s").unwrap();
        assert_eq!(rows[0].1, vec![MessagePart::text("hello \"quoted\"")]);
        assert!(rows[1].1.is_empty());
        assert!(rows[1].2.is_some());
        assert_eq!(rows[2].1, every_part_type()[3].content);
        drop(logger);
        // Opening again finds nothing left to migrate.
        let reopened = SqliteWalLogger::new(&path).unwrap();
        assert_eq!(reopened.get_session_messages("s").unwrap(), rows);
        // the database as 0.2.0 left it is beside it, and reopening did not write it again
        let copy =
            rusqlite::Connection::open(directory.path().join("old.sqlite.before-0.2.1")).unwrap();
        let text: String = copy
            .query_row(
                "SELECT content FROM session_messages WHERE content IS NOT NULL ORDER BY rowid",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(text, "hello \"quoted\"");
        assert!(!directory.path().join("old.sqlite.before-0.2.1.2").exists());
    }

    /// 0.2.0 inserts messages without naming the columns. On a new store and on a converted one that
    /// insert is an error, and the stored messages stay as they are.
    #[test]
    fn the_message_insert_of_0_2_0_fails_and_changes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let converted = directory.path().join("converted.sqlite");
        rusqlite::Connection::open(&converted)
            .unwrap()
            .execute_batch(
                "CREATE TABLE session_messages (session_id TEXT, role TEXT, content TEXT, tool_calls_json TEXT, tool_call_id TEXT, name TEXT, created_at REAL);",
            )
            .unwrap();
        for path in [converted, directory.path().join("new.sqlite")] {
            let logger = SqliteWalLogger::new(&path).unwrap();
            let parts = [MessagePart::text("kept")];
            logger
                .save_session_message("s", "user", &parts, None, None, None, 1.0)
                .unwrap();
            let old = rusqlite::Connection::open(&path).unwrap();
            let error = old
                .execute(
                    "INSERT INTO session_messages VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        "s",
                        "assistant",
                        "text",
                        None::<String>,
                        None::<String>,
                        None::<String>,
                        2.0
                    ],
                )
                .unwrap_err();
            assert!(error.to_string().contains("8 columns"), "{error}");
            let rows = logger.get_session_messages("s").unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1, parts);
        }
    }

    /// Messages load in the order they were saved, also after the clock was set back.
    #[test]
    fn session_messages_load_in_the_order_they_were_saved() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        for (text, at) in [("first", 5.0), ("second", 1.0)] {
            logger
                .save_session_message(
                    "s",
                    "user",
                    &[MessagePart::text(text)],
                    None,
                    None,
                    None,
                    at,
                )
                .unwrap();
        }
        let rows = logger.get_session_messages("s").unwrap();
        assert_eq!(rows[0].1, [MessagePart::text("first")]);
        assert_eq!(rows[1].1, [MessagePart::text("second")]);
    }

    /// A file whose mode ish does not change is said on the store and on its clones.
    #[cfg(unix)]
    #[test]
    fn a_linked_store_opens_with_a_warning() {
        let directory = tempfile::tempdir().unwrap();
        let (target, link) = (
            directory.path().join("real.db"),
            directory.path().join("x.db"),
        );
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let logger = SqliteWalLogger::new(&link).unwrap().clone();
        assert_eq!(logger.warnings().len(), 1, "{:?}", logger.warnings());
        assert!(logger.warnings()[0].message.contains("not a regular file"));
        assert!(SqliteWalLogger::new(&target).unwrap().warnings().is_empty());
    }

    #[test]
    fn a_full_tiered_buffer_that_blocks_writes_itself_out() {
        let directory = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new_with_mode(
            directory.path().join("tiered-block.sqlite"),
            super::WalMode::Tiered,
            2,
            super::OverflowPolicy::Block,
        )
        .unwrap();
        // On a thread of its own, so that a writer that waits for ever fails the test.
        let (done, finished) = std::sync::mpsc::channel();
        let writer = logger.clone();
        std::thread::spawn(move || {
            for id in ["a", "b", "c", "d", "e"] {
                writer.start_trace(id, "agent", "prompt", 1.0).unwrap();
            }
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the writer is still waiting for room");
        logger.flush().unwrap();
        let super::WalBackend::Sqlite(conn) = &logger.backend else {
            unreachable!("a file store is SQLite")
        };
        let count: i64 = conn
            .lock()
            .query_row("SELECT COUNT(*) FROM traces", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 5);
    }

    #[test]
    fn a_retried_irreversible_claim_names_the_stored_intent() {
        let directory = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new(directory.path().join("claim.sqlite")).unwrap();
        let attempt = |id: &str| {
            SideEffectIntent::pending(id, "step", "key", "tool", "{}", CapabilityTier::Neither)
        };
        let (_, stored) = logger.claim_irreversible_row(&attempt("first")).unwrap();
        // The process died before the call ended; the retry brings an id of its own.
        for _ in 0..2 {
            match logger.claim_irreversible_row(&attempt("second")) {
                Err(DurabilityError::ManualReconciliationRequired { intent_id, .. }) => {
                    assert_eq!(intent_id, stored)
                }
                other => panic!("{other:?}"),
            }
        }
        logger
            .update_intent_status(&stored, SideEffectStatus::Completed, Some("\"done\""), None)
            .unwrap();
        let (result, id) = logger.claim_irreversible_row(&attempt("third")).unwrap();
        assert_eq!((result.as_deref(), id), (Some("\"done\""), stored));
    }

    #[test]
    fn a_missed_status_lookup_allows_one_retry_at_a_time() {
        let directory = tempfile::tempdir().unwrap();
        let file = SqliteWalLogger::new(directory.path().join("lookup.sqlite")).unwrap();
        let store = Arc::new(InMemoryStorageConnector::new());
        let connector =
            SqliteWalLogger::from_connector(store, WalMode::Memory, 16, OverflowPolicy::Reject);
        for logger in [file, connector] {
            let intent = SideEffectIntent::pending(
                "i",
                "step",
                "key",
                "tool",
                "{}",
                CapabilityTier::StatusLookup,
            );
            logger.prepare_transactional_side_effect(&intent).unwrap();
            // The worker first told to run it gave up. Two others look the status up, and both
            // are told that nothing happened.
            logger
                .finish_transactional_side_effect("i", None, Err("gave up"))
                .unwrap();
            let first = logger.resolve_side_effect_status_lookup("i", Ok(None));
            assert!(
                matches!(first, Ok(SideEffectPreparation::Execute { .. })),
                "{first:?}"
            );
            let second = logger.resolve_side_effect_status_lookup("i", Ok(None));
            assert!(
                matches!(second, Err(DurabilityError::WorkflowClaimResolution(_))),
                "{second:?}"
            );
            // The retry fails: the next lookup may allow another.
            logger
                .finish_transactional_side_effect("i", None, Err("timed out"))
                .unwrap();
            let again = logger.resolve_side_effect_status_lookup("i", Ok(None));
            assert!(
                matches!(again, Ok(SideEffectPreparation::Execute { .. })),
                "{again:?}"
            );
            logger
                .finish_transactional_side_effect("i", None, Ok("1"))
                .unwrap();
        }
    }

    #[test]
    fn a_second_write_keeps_the_columns_a_server_added() {
        let directory = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new(directory.path().join("columns.sqlite")).unwrap();
        let super::WalBackend::Sqlite(conn) = &logger.backend else {
            unreachable!("a file store is SQLite")
        };
        logger.start_trace("t", "agent", "prompt", 1.0).unwrap();
        logger
            .log_span("s", "t", "name", "tool", None, 1.0)
            .unwrap();
        conn.lock()
            .execute_batch(
                "ALTER TABLE traces ADD COLUMN tenant TEXT; ALTER TABLE spans ADD COLUMN cost_usd REAL;
                 UPDATE traces SET tenant = 'acme'; UPDATE spans SET cost_usd = 0.5;",
            )
            .unwrap();
        logger.start_trace("t", "agent-2", "prompt", 2.0).unwrap();
        logger
            .log_span("s", "t", "renamed", "tool", None, 2.0)
            .unwrap();
        let kept: (String, String, f64, String) = conn
            .lock()
            .query_row(
                "SELECT t.tenant, t.agent_name, s.cost_usd, s.name FROM traces t JOIN spans s USING (trace_id)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            kept,
            ("acme".into(), "agent-2".into(), 0.5, "renamed".into())
        );
    }

    /// `ish-server` keys its spans by trace and span id.
    #[test]
    fn a_span_is_written_into_a_table_keyed_by_trace_and_span() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keyed.sqlite");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE spans (span_id TEXT, trace_id TEXT, parent_id TEXT, name TEXT, entity_type TEXT,
                 input TEXT, output TEXT, output_json TEXT, duration_ms REAL, tokens INTEGER,
                 PRIMARY KEY (trace_id, span_id));",
            )
            .unwrap();
        let logger = SqliteWalLogger::new(&path).unwrap();
        for (trace, name) in [("a", "first"), ("b", "other"), ("a", "again")] {
            logger
                .log_span("s", trace, name, "tool", None, 1.0)
                .unwrap();
        }
        let names = |trace| {
            let spans = logger.list_spans(trace).unwrap();
            spans
                .into_iter()
                .filter_map(|span| span.2)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (names("a"), names("b")),
            (vec!["again".to_string()], vec!["other".to_string()])
        );
    }

    #[test]
    fn a_failed_tiered_flush_rolls_back_and_leaves_no_transaction_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tiered-failure.sqlite");
        let logger = SqliteWalLogger::new_with_mode(
            &path,
            super::WalMode::Tiered,
            8,
            super::OverflowPolicy::Reject,
        )
        .unwrap();
        let super::WalBackend::Sqlite(conn) = &logger.backend else {
            unreachable!("a file store is SQLite")
        };
        conn.lock()
            .execute_batch(
                "CREATE TRIGGER refuse_bad BEFORE INSERT ON traces WHEN NEW.trace_id = 'bad' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        logger.start_trace("good", "agent", "prompt", 1.0).unwrap();
        logger.start_trace("bad", "agent", "prompt", 2.0).unwrap();
        assert!(logger.flush().is_err());
        let stored = || -> Vec<String> {
            let conn = conn.lock();
            assert!(conn.is_autocommit(), "no transaction is left open");
            let mut rows = conn
                .prepare("SELECT trace_id FROM traces ORDER BY trace_id")
                .unwrap();
            let ids = rows.query_map([], |row| row.get(0)).unwrap();
            ids.collect::<Result<_, _>>().unwrap()
        };
        assert!(
            stored().is_empty(),
            "the operations before the failed one are rolled back"
        );
        // Rolled back, not lost: both wait, and are written once the store takes them.
        assert_eq!(logger.ring_buffer_stats(), (3, 0, 2, 8));
        assert!(logger.flush().is_err());
        assert_eq!(logger.ring_buffer_stats().2, 2);
        conn.lock()
            .execute_batch("DROP TRIGGER refuse_bad;")
            .unwrap();
        assert_eq!(logger.flush().unwrap(), 2);
        assert_eq!(stored(), ["bad", "good"]);
        assert_eq!(logger.ring_buffer_stats().2, 0);
    }

    #[test]
    fn checkpoint_completion_flushes_tiered_rows_in_same_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runner-tiered-completion.sqlite");
        let logger = SqliteWalLogger::new_with_mode(
            &path,
            super::WalMode::Tiered,
            8,
            super::OverflowPolicy::Reject,
        )
        .unwrap();
        logger
            .save_runner_checkpoint(
                "tiered-run",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                &state("initial"),
                1.0,
            )
            .unwrap();
        logger
            .save_session_message(
                "tiered-session",
                "user",
                &[MessagePart::text("queued before completion")],
                None,
                None,
                None,
                2.0,
            )
            .unwrap();
        logger
            .complete_runner_checkpoint(
                "tiered-run",
                1,
                3.0,
                Some("tiered-session"),
                &[RunnerSessionMessage {
                    role: "assistant".into(),
                    content: vec![MessagePart::text("final")],
                    tool_calls_json: None,
                    tool_call_id: None,
                    name: None,
                }],
            )
            .unwrap();
        assert_eq!(logger.ring_buffer_stats().2, 0);
        assert_eq!(
            logger.get_session_messages("tiered-session").unwrap().len(),
            2
        );
    }
}

#[cfg(test)]
mod connector_parity_tests {
    use super::*;
    use crate::{InMemoryStorageConnector, StorageConnector};
    use ish_data_plane::types::MessagePart;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailSessionMessageWrite {
        inner: InMemoryStorageConnector,
        fail_once: AtomicBool,
    }

    impl StorageConnector for FailSessionMessageWrite {
        fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
            self.inner.get(collection, key)
        }

        fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
            self.inner.put(collection, key, record)
        }

        fn put_if(
            &self,
            collection: &str,
            key: &str,
            record: Value,
            expected_revision: Option<u64>,
        ) -> Result<bool, String> {
            if collection == "session_messages" && self.fail_once.swap(false, Ordering::SeqCst) {
                return Err("injected session message write failure".into());
            }
            self.inner
                .put_if(collection, key, record, expected_revision)
        }

        fn query(
            &self,
            collection: &str,
            filters: &std::collections::BTreeMap<String, Value>,
            order_by: Option<&str>,
            descending: bool,
            limit: Option<usize>,
        ) -> Result<Vec<Value>, String> {
            self.inner
                .query(collection, filters, order_by, descending, limit)
        }

        fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
            self.inner.delete(collection, key)
        }
    }

    /// Fails the calls it is told to, each once.
    #[derive(Default)]
    struct Faults {
        inner: InMemoryStorageConnector,
        next: parking_lot::Mutex<Vec<Fault>>,
        /// The collections that were queried whole.
        unfiltered: parking_lot::Mutex<Vec<String>>,
    }

    /// The method and collection that fail, and whether the write is made all the same.
    type Fault = (&'static str, &'static str, bool);

    impl Faults {
        fn take(&self, method: &str, collection: &str) -> Option<bool> {
            let mut next = self.next.lock();
            let at = next
                .iter()
                .position(|fault| fault.0 == method && fault.1 == collection)?;
            Some(next.remove(at).2)
        }
    }

    impl StorageConnector for Faults {
        fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
            match self.take("get", collection) {
                // Only once the write before it has failed.
                Some(_) => Err("injected read failure".into()),
                None => self.inner.get(collection, key),
            }
        }

        fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
            match self.take("put", collection) {
                Some(_) => Err("injected write failure".into()),
                None => self.inner.put(collection, key, record),
            }
        }

        fn put_if(
            &self,
            collection: &str,
            key: &str,
            record: Value,
            expected_revision: Option<u64>,
        ) -> Result<bool, String> {
            match self.take("put_if", collection) {
                Some(made) => {
                    if made {
                        self.inner
                            .put_if(collection, key, record, expected_revision)?;
                    }
                    Err("injected write failure".into())
                }
                None => self
                    .inner
                    .put_if(collection, key, record, expected_revision),
            }
        }

        fn query(
            &self,
            collection: &str,
            filters: &std::collections::BTreeMap<String, Value>,
            order_by: Option<&str>,
            descending: bool,
            limit: Option<usize>,
        ) -> Result<Vec<Value>, String> {
            if filters.is_empty() {
                self.unfiltered.lock().push(collection.to_string());
            }
            self.inner
                .query(collection, filters, order_by, descending, limit)
        }

        fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
            self.inner.delete(collection, key)
        }
    }

    fn say(logger: &SqliteWalLogger, session: &str, text: &str) -> Result<(), rusqlite::Error> {
        logger.save_session_message(
            session,
            "user",
            &[MessagePart::text(text)],
            None,
            None,
            None,
            1.0,
        )
    }

    fn said(logger: &SqliteWalLogger, session: &str) -> Vec<String> {
        logger
            .get_session_messages(session)
            .unwrap()
            .into_iter()
            .map(|message| serde_json::to_value(&message.1[0]).unwrap()["text"].clone())
            .map(|text| text.as_str().unwrap().to_string())
            .collect()
    }

    /// Each logger counts its own operations from 1, as each process does.
    #[test]
    fn a_later_logger_on_a_connector_adds_to_the_session_messages_and_traces() {
        let store = Arc::new(Faults::default());
        let logger = |_| {
            SqliteWalLogger::from_connector(
                store.clone(),
                WalMode::Memory,
                16,
                OverflowPolicy::Reject,
            )
        };
        // A row under the key and number an earlier release gave it.
        store
            .put(
                "session_messages",
                "00000000000000000007",
                json!({"session_id":"s","role":"user","parts":[{"type":"text","text":"old"}],
                       "created_at":1.0,"_sequence":7}),
            )
            .unwrap();
        let first = logger(1);
        first.start_trace("b-earlier", "a", "p", 1.0).unwrap();
        say(&first, "s", "one").unwrap();
        say(&first, "other", "kept").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = logger(2);
        second.start_trace("a-later", "a", "p", 2.0).unwrap();
        say(&second, "s", "two").unwrap();
        say(&second, "other", "also").unwrap();
        // The first writes again after the second has taken the number it would have taken.
        say(&first, "s", "three").unwrap();
        first.start_trace("0-latest", "a", "p", 3.0).unwrap();
        assert_eq!(said(&second, "s"), ["old", "one", "two", "three"]);
        assert_eq!(said(&second, "other"), ["kept", "also"]);
        let traces: Vec<String> = second
            .list_traces(10)
            .unwrap()
            .into_iter()
            .map(|trace| trace.0)
            .collect();
        assert_eq!(traces, ["b-earlier", "a-later", "0-latest"]);
    }

    /// As on SQLite, whichever logger writes, and a row written again keeps its place.
    #[test]
    fn traces_and_spans_on_a_connector_are_listed_in_the_order_they_were_first_written() {
        fn write(first: &SqliteWalLogger, second: &SqliteWalLogger) {
            let span = |logger: &SqliteWalLogger, id: &str| {
                logger.log_span(id, "d", id, "tool", None, 1.0).unwrap();
            };
            first.start_trace("d", "a", "p", 1.0).unwrap();
            second.start_trace("c", "a", "p", 2.0).unwrap();
            span(second, "z");
            // the logger made first writes after the one made later
            first.start_trace("b", "a", "p", 3.0).unwrap();
            span(first, "y");
            second.start_trace("a", "a", "p", 4.0).unwrap();
            span(second, "x");
            second.start_trace("d", "a", "again", 5.0).unwrap();
            span(first, "z");
        }
        fn listed(logger: &SqliteWalLogger) -> (Vec<String>, Vec<String>) {
            let traces = logger.list_traces(10).unwrap();
            let spans = logger.list_spans("d").unwrap();
            (
                traces.into_iter().map(|trace| trace.0).collect(),
                spans.into_iter().map(|span| span.0).collect(),
            )
        }
        let sqlite = SqliteWalLogger::in_memory().unwrap();
        write(&sqlite, &sqlite);
        let store = Arc::new(Faults::default());
        let logger = || {
            SqliteWalLogger::from_connector(
                store.clone(),
                WalMode::Memory,
                16,
                OverflowPolicy::Reject,
            )
        };
        let (first, second) = (logger(), logger());
        write(&first, &second);
        let expected = listed(&sqlite);
        assert_eq!(expected.0, ["d", "c", "b", "a"]);
        assert_eq!(expected.1, ["z", "y", "x"]);
        assert_eq!(listed(&second), expected);
    }

    #[test]
    fn loggers_writing_one_session_at_once_lose_no_message() {
        let store = Arc::new(Faults::default());
        std::thread::scope(|scope| {
            for writer in 0..4 {
                let store = store.clone();
                scope.spawn(move || {
                    let logger = SqliteWalLogger::from_connector(
                        store,
                        WalMode::Memory,
                        16,
                        OverflowPolicy::Reject,
                    );
                    for message in 0..25 {
                        say(&logger, "s", &format!("{writer}-{message}")).unwrap();
                    }
                });
            }
        });
        assert_eq!(said(&tiered(&store), "s").len(), 100);
    }

    #[test]
    fn a_session_message_written_although_its_write_failed_is_not_written_again() {
        let store = Arc::new(Faults::default());
        let logger = tiered(&store);
        say(&logger, "s", "one").unwrap();
        *store.next.lock() = vec![
            ("put_if", "session_messages", true),
            ("get", "session_messages", false),
        ];
        assert!(logger.flush().is_err());
        logger.flush().unwrap();
        assert_eq!(said(&logger, "s"), ["one"]);
    }

    fn intent(id: &str) -> SideEffectIntent {
        SideEffectIntent::pending(id, "step", id, "tool", "{}", CapabilityTier::Neither)
    }

    fn tiered(store: &Arc<Faults>) -> SqliteWalLogger {
        SqliteWalLogger::from_connector(store.clone(), WalMode::Tiered, 16, OverflowPolicy::Reject)
    }

    #[test]
    fn a_later_flush_goes_on_where_a_failed_one_stopped() {
        let store = Arc::new(Faults::default());
        let logger = tiered(&store);
        logger.persist_intent(&intent("first")).unwrap();
        logger.start_trace("t", "agent", "prompt", 1.0).unwrap();
        store.next.lock().push(("put_if", "traces", false));
        assert!(logger.flush().is_err());
        assert_eq!(
            logger.ring_buffer_stats().2,
            1,
            "the stored intent is not kept"
        );
        logger.flush().unwrap();
        assert_eq!(logger.ring_buffer_stats().2, 0);
        assert!(store.get("traces", "t").unwrap().is_some());
    }

    /// The write of an intent fails and so does the read that would tell what happened.
    #[test]
    fn a_flush_accepts_what_its_own_failed_attempt_left() {
        for made in [true, false] {
            let store = Arc::new(Faults::default());
            let logger = tiered(&store);
            logger.persist_intent(&intent("first")).unwrap();
            store.next.lock().extend([
                ("put_if", "side_effect_intents", made),
                ("get", "side_effect_intents", false),
            ]);
            assert!(logger.flush().is_err(), "{made}");
            logger
                .flush()
                .unwrap_or_else(|error| panic!("{made}: {error}"));
            assert!(store.get("side_effect_intents", "first").unwrap().is_some());
        }
    }

    #[test]
    fn a_status_update_without_a_result_keeps_the_stored_one() {
        let logger = SqliteWalLogger::from_connector(
            Arc::new(InMemoryStorageConnector::new()),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        logger.persist_intent(&intent("first")).unwrap();
        logger
            .update_intent_status("first", SideEffectStatus::Failed, Some("1"), Some("late"))
            .unwrap();
        logger
            .update_intent_status("first", SideEffectStatus::Completed, None, None)
            .unwrap();
        let stored = logger.get_intent("first").unwrap().unwrap();
        assert_eq!(stored.status, SideEffectStatus::Completed);
        assert_eq!(stored.result_json.as_deref(), Some("1"));
        assert_eq!(stored.error_message.as_deref(), Some("late"));
    }

    /// Listing spans by trace reads the spans of the listed traces only.
    #[test]
    fn spans_are_not_read_all_at_once_from_a_connector() {
        let store = Arc::new(Faults::default());
        let logger = SqliteWalLogger::from_connector(
            store.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        logger.start_trace("t", "agent", "prompt", 1.0).unwrap();
        logger
            .log_span("s", "t", "name", "tool", None, 1.0)
            .unwrap();
        let spans = logger.list_spans_by_trace().unwrap();
        assert_eq!((spans.len(), spans[0].1.len()), (1, 1));
        assert_eq!(store.unfiltered.lock().as_slice(), ["traces"]);
    }

    #[test]
    fn connector_revision_overflow_returns_error_without_wrapping() {
        let store = Arc::new(InMemoryStorageConnector::new());
        store
            .put(
                "side_effect_intents",
                "intent-max-revision",
                json!({"revision":u64::MAX,"status":"pending_intent"}),
            )
            .unwrap();
        let logger = SqliteWalLogger::from_connector(
            store.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );

        let error = logger
            .update_intent_status(
                "intent-max-revision",
                SideEffectStatus::Completed,
                None,
                None,
            )
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("storage connector revision overflow"));
        assert_eq!(
            store
                .get("side_effect_intents", "intent-max-revision")
                .unwrap()
                .unwrap()["revision"],
            json!(u64::MAX),
            "overflow must leave the stored record unchanged"
        );
    }

    #[test]
    fn tiered_connector_reads_flush_buffered_trace_and_span_operations() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let logger =
            SqliteWalLogger::from_connector(connector, WalMode::Tiered, 16, OverflowPolicy::Reject);
        logger
            .start_trace("tiered-connector-trace", "agent", "prompt", 1.0)
            .unwrap();
        logger
            .log_span(
                "tiered-connector-span",
                "tiered-connector-trace",
                "tool",
                "tool",
                None,
                2.0,
            )
            .unwrap();
        assert!(
            logger.ring_buffer_stats().2 > 0,
            "Tiered writes should be buffered before reads"
        );

        let traces = logger.list_traces(10).unwrap();
        assert!(traces
            .iter()
            .any(|trace| trace.0 == "tiered-connector-trace"));
        assert_eq!(logger.ring_buffer_stats().2, 0);
        let spans = logger.list_spans("tiered-connector-trace").unwrap();
        assert!(spans.iter().any(|span| span.0 == "tiered-connector-span"));

        logger
            .start_trace("tiered-connector-trace-2", "agent", "prompt", 3.0)
            .unwrap();
        logger
            .log_span(
                "tiered-connector-span-2",
                "tiered-connector-trace-2",
                "tool",
                "tool",
                None,
                4.0,
            )
            .unwrap();
        let spans = logger.list_spans("tiered-connector-trace-2").unwrap();
        assert!(spans.iter().any(|span| span.0 == "tiered-connector-span-2"));
        assert_eq!(logger.ring_buffer_stats().2, 0);
    }

    #[test]
    fn list_spans_by_trace_matches_sqlite_and_connector_ordering() {
        fn populate(logger: &SqliteWalLogger) {
            logger.start_trace("trace-b", "agent", "", 1.0).unwrap();
            logger.start_trace("trace-a", "agent", "", 2.0).unwrap();
            logger.start_trace("trace-empty", "agent", "", 3.0).unwrap();
            logger
                .log_span_with_parent("span-b-1", "trace-b", "tool", "tool", None, None, 1.0)
                .unwrap();
            logger
                .log_span_with_parent(
                    "span-a-1",
                    "trace-a",
                    "model",
                    "model",
                    Some("span-b-1"),
                    Some("{\"answer\":42}"),
                    2.0,
                )
                .unwrap();
            logger
                .log_span_with_parent("span-b-2", "trace-b", "tool-2", "tool", None, None, 3.0)
                .unwrap();
        }

        let sqlite = SqliteWalLogger::in_memory().unwrap();
        populate(&sqlite);
        let expected = sqlite.list_spans_by_trace().unwrap();

        let connector = Arc::new(InMemoryStorageConnector::new());
        let connector_logger =
            SqliteWalLogger::from_connector(connector, WalMode::Memory, 16, OverflowPolicy::Reject);
        populate(&connector_logger);
        let actual = connector_logger.list_spans_by_trace().unwrap();

        assert_eq!(actual, expected);
        assert_eq!(
            actual
                .iter()
                .map(|(trace_id, _)| trace_id.as_str())
                .collect::<Vec<_>>(),
            ["trace-b", "trace-a", "trace-empty"]
        );
        assert_eq!(
            actual[0]
                .1
                .iter()
                .map(|span| span.0.as_str())
                .collect::<Vec<_>>(),
            ["span-b-1", "span-b-2"]
        );
        assert_eq!(actual[1].1[0].2.as_deref(), Some("span-b-1"));
        assert!(actual[2].1.is_empty());
    }

    #[test]
    fn a_connector_session_message_written_by_0_2_0_loads_as_one_text_part() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        for (key, content, at) in [("a", json!("hello"), 1.0), ("b", Value::Null, 2.0)] {
            connector
                .put(
                    "session_messages",
                    key,
                    json!({"session_id":"s","role":"user","content":content,"tool_calls_json":null,
                           "tool_call_id":null,"name":null,"created_at":at,"_sequence":0}),
                )
                .unwrap();
        }
        let logger =
            SqliteWalLogger::from_connector(connector, WalMode::Memory, 16, OverflowPolicy::Reject);
        let rows = logger.get_session_messages("s").unwrap();
        assert_eq!(rows[0].1, vec![MessagePart::text("hello")]);
        assert!(rows[1].1.is_empty());
    }

    /// What 0.2.0 does with a row: it reads the text from `content` and parses `tool_calls_json`. It must
    /// stop there, not load a message without its text.
    #[test]
    fn a_connector_session_message_cannot_be_loaded_without_its_parts_by_0_2_0() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let logger = SqliteWalLogger::from_connector(
            connector.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        let calls = r#"[{"id":"c","name":"t","arguments":{}}]"#;
        logger
            .save_session_message(
                "s",
                "assistant",
                &[MessagePart::text("hello")],
                Some(calls),
                None,
                None,
                1.0,
            )
            .unwrap();
        logger.flush().unwrap();
        let rows = connector
            .query("session_messages", &Default::default(), None, false, None)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("content"), None);
        let tool_calls = rows[0]["tool_calls_json"].as_str().unwrap();
        assert!(serde_json::from_str::<Value>(tool_calls).is_err());
        let loaded = logger.get_session_messages("s").unwrap();
        assert_eq!(loaded[0].1, vec![MessagePart::text("hello")]);
        assert_eq!(loaded[0].2.as_deref(), Some(calls));
    }

    /// 0.2.0 completed the checkpoint, its answer was lost, and 0.2.1 retries the same completion.
    #[test]
    fn a_checkpoint_completed_by_0_2_0_is_completed_again_by_the_same_retry() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let logger = SqliteWalLogger::from_connector(
            connector.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        logger
            .save_runner_checkpoint(
                "run",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                "{\"checkpoint_version\":1}",
                1.0,
            )
            .unwrap();
        let messages = [RunnerSessionMessage {
            role: "assistant".into(),
            content: vec![MessagePart::text("done")],
            tool_calls_json: Some("[]".into()),
            tool_call_id: None,
            name: None,
        }];
        let mut record = connector.get("runner_checkpoints", "run").unwrap().unwrap();
        let revision = record["revision"].as_u64().unwrap();
        record["revision"] = json!(revision + 1);
        record["status"] = json!("completed");
        record["completion_session_id"] = json!("s");
        record["completion_messages"] = json!([{
            "session_id": "s", "role": "assistant", "content": "done", "tool_calls_json": "[]",
            "tool_call_id": null, "name": null, "created_at": 2.0, "_sequence": 2.0_f64.to_bits(),
        }]);
        connector.put("runner_checkpoints", "run", record).unwrap();
        let retried = logger
            .complete_runner_checkpoint("run", revision, 2.0, Some("s"), &messages)
            .unwrap();
        assert_eq!(retried.status, RunnerCheckpointStatus::Completed);
        let rows = logger.get_session_messages("s").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, messages[0].content);
        // Another answer is still a conflict.
        let mut other = messages.clone();
        other[0].content = vec![MessagePart::text("something else")];
        assert!(logger
            .complete_runner_checkpoint("run", revision, 2.0, Some("s"), &other)
            .unwrap_err()
            .contains("revision conflict"));
    }

    #[test]
    fn an_authorised_retry_claims_the_same_input_written_with_another_key_order() {
        let sqlite = SqliteWalLogger::in_memory().unwrap();
        let connector = SqliteWalLogger::from_connector(
            Arc::new(InMemoryStorageConnector::new()),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        for logger in [&sqlite, &connector] {
            // Stored with sorted keys (0.2.0), retried with the host's insertion order.
            let stored = r#"{"a":1,"nested":{"x":true,"y":[1,2]}}"#;
            let retried = r#"{"nested":{"y":[1,2],"x":true},"a":1}"#;
            assert!(logger
                .claim_workflow_step("wf", "step", "key", stored, 1.0)
                .unwrap());
            logger
                .resolve_workflow_step_claim("wf", "step", "key", "retry", None, None, 2.0)
                .unwrap();
            assert!(
                logger
                    .claim_workflow_step("wf", "step", "key", retried, 3.0)
                    .unwrap(),
                "the authorised retry is claimed"
            );
            // A different input is still refused.
            logger
                .resolve_workflow_step_claim("wf", "step", "key", "retry", None, None, 4.0)
                .unwrap();
            assert!(!logger
                .claim_workflow_step(
                    "wf",
                    "step",
                    "key",
                    r#"{"a":2,"nested":{"x":true,"y":[1,2]}}"#,
                    5.0
                )
                .unwrap());
        }
    }

    #[test]
    fn workflow_finish_replays_an_identical_snapshot_after_interrupted_claim_update() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let logger = SqliteWalLogger::from_connector(
            connector.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        assert!(logger
            .claim_workflow_step("wf-retry", "step", "key", "{}", 1.0)
            .unwrap());
        let record = StepSnapshotRecord {
            snapshot_id: "snapshot-retry".into(),
            workflow_id: "wf-retry".into(),
            step_name: "step".into(),
            step_key: Some("key".into()),
            status: "completed".into(),
            input_json: Some("{}".into()),
            output_json: Some("{\"done\":true}".into()),
            error: None,
            duration_ms: 1.0,
        };
        let key = connector_backend::workflow_claim_key("wf-retry", "step", "key");
        connector
            .put(
                "step_snapshots",
                "snapshot-retry",
                connector_backend::step_snapshot_value(&record, 2.0, 0),
            )
            .unwrap();

        logger
            .finish_workflow_step_claim(&record, "completed", 2.0)
            .unwrap();

        let claim = connector
            .get("workflow_step_claims", &key)
            .unwrap()
            .unwrap();
        assert_eq!(claim["status"], "completed");
        assert_eq!(claim["output_payload"], "{\"done\":true}");
    }

    #[test]
    fn different_parts_never_give_one_claim_key() {
        let key = connector_backend::workflow_claim_key;
        // the form of a claim that is stored already
        assert_eq!(key("wf-1", "fetch", ""), "wf-1\u{1f}fetch\u{1f}");
        assert_eq!(
            key("wf-1", "fetch", "a b:\\c"),
            "wf-1\u{1f}fetch\u{1f}a b:\\c"
        );
        let parts = [
            "",
            "a",
            "b",
            "\u{1f}",
            "\u{1b}",
            "a\u{1f}b",
            "a\u{1b}",
            "\u{1b}b",
            "a\u{1b}\u{1f}",
            "\u{1f}c",
        ];
        let mut keys = std::collections::HashSet::new();
        for workflow in parts {
            for step in parts {
                for step_key in parts {
                    assert!(
                        keys.insert(key(workflow, step, step_key)),
                        "{workflow:?} {step:?} {step_key:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn steps_whose_names_hold_a_separator_have_claims_of_their_own() {
        let logger = SqliteWalLogger::from_connector(
            Arc::new(InMemoryStorageConnector::new()),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        for (workflow, step) in [("a", "b\u{1f}c"), ("a\u{1f}b", "c")] {
            assert!(
                logger
                    .claim_workflow_step(workflow, step, "k", "{}", 1.0)
                    .unwrap(),
                "{workflow:?} {step:?}"
            );
        }
    }

    #[test]
    fn workflow_finish_rejects_a_conflicting_existing_snapshot() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let logger = SqliteWalLogger::from_connector(
            connector.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        assert!(logger
            .claim_workflow_step("wf-conflict", "step", "key", "{}", 1.0)
            .unwrap());
        let record = StepSnapshotRecord {
            snapshot_id: "snapshot-conflict".into(),
            workflow_id: "wf-conflict".into(),
            step_name: "step".into(),
            step_key: Some("key".into()),
            status: "completed".into(),
            input_json: Some("{}".into()),
            output_json: Some("{\"done\":true}".into()),
            error: None,
            duration_ms: 1.0,
        };
        connector
            .put(
                "step_snapshots",
                "snapshot-conflict",
                json!({"snapshot_id":"snapshot-conflict","workflow_id":"wf-conflict","step_name":"step","step_key":"key","status":"completed","input_payload":"{}","output_payload":"different","error":null,"duration_ms":1.0,"created_at":2.0,"_sequence":0}),
            )
            .unwrap();

        assert!(logger
            .finish_workflow_step_claim(&record, "completed", 2.0)
            .is_err());
        let claim_key = connector_backend::workflow_claim_key("wf-conflict", "step", "key");
        assert_eq!(
            connector
                .get("workflow_step_claims", &claim_key)
                .unwrap()
                .unwrap()["status"],
            "running"
        );
    }

    #[test]
    fn a_reviewed_pause_is_claimed_once_if_approved_and_is_not_saved_over() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let over_connector = SqliteWalLogger::from_connector(
            connector.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reviewed.sqlite");
        let over_sqlite = SqliteWalLogger::new(&path).unwrap();
        for (logger, sqlite) in [(&over_sqlite, true), (&over_connector, false)] {
            for (decision, claimable) in [("approve", true), ("reject", false)] {
                logger.save_snapshot(decision, "reviewed", 1.0).unwrap();
                if sqlite {
                    rusqlite::Connection::open(&path)
                        .unwrap()
                        .execute(
                            "INSERT INTO approval_resume_claims(snapshot_id,snapshot_revision,claim_token,status,updated_at) VALUES(?1,1,'review',?1,1.0)",
                            [decision],
                        )
                        .unwrap();
                } else {
                    connector
                        .put(
                            "approval_resume_claims",
                            decision,
                            json!({"snapshot_id":decision,"status":decision,"revision":1}),
                        )
                        .unwrap();
                }
                assert!(
                    logger.save_snapshot(decision, "another", 2.0).is_err(),
                    "{decision}, sqlite {sqlite}"
                );
                assert_eq!(logger.get_snapshot(decision).unwrap().unwrap(), "reviewed");
                let claim = |token| {
                    logger
                        .claim_approval_resume(decision, 1, token, 3.0)
                        .unwrap()
                };
                assert_eq!(claim("first"), claimable, "{decision}, sqlite {sqlite}");
                assert!(!claim("second"), "{decision}, sqlite {sqlite}");
            }
        }
    }

    /// What another writer does between two calls of the one under test, once.
    type Between = Box<dyn FnOnce() + Send>;

    #[derive(Default)]
    struct Interleaved {
        inner: InMemoryStorageConnector,
        /// Run after the claim is read, before the reader hears of it.
        after_claim_read: parking_lot::Mutex<Option<Between>>,
        /// Run before the claim is written.
        before_claim_write: parking_lot::Mutex<Option<Between>>,
    }

    impl StorageConnector for Interleaved {
        fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
            let found = self.inner.get(collection, key);
            if collection == "approval_resume_claims" {
                let between = self.after_claim_read.lock().take();
                between.into_iter().for_each(|run| run());
            }
            found
        }
        fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
            self.inner.put(collection, key, record)
        }
        fn put_if(
            &self,
            collection: &str,
            key: &str,
            record: Value,
            expected_revision: Option<u64>,
        ) -> Result<bool, String> {
            if collection == "approval_resume_claims" {
                let between = self.before_claim_write.lock().take();
                between.into_iter().for_each(|run| run());
            }
            self.inner
                .put_if(collection, key, record, expected_revision)
        }
        fn query(
            &self,
            collection: &str,
            filters: &std::collections::BTreeMap<String, Value>,
            order_by: Option<&str>,
            descending: bool,
            limit: Option<usize>,
        ) -> Result<Vec<Value>, String> {
            self.inner
                .query(collection, filters, order_by, descending, limit)
        }
        fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
            self.inner.delete(collection, key)
        }
    }

    #[test]
    fn a_save_and_a_claim_that_cross_leave_no_claim_on_a_replaced_payload() {
        let store = || {
            let connector = Arc::new(Interleaved::default());
            let logger = Arc::new(SqliteWalLogger::from_connector(
                connector.clone(),
                WalMode::Memory,
                16,
                OverflowPolicy::Reject,
            ));
            logger.save_snapshot("approval", "old", 1.0).unwrap();
            (connector, logger)
        };
        let stored = |logger: &SqliteWalLogger| {
            logger
                .get_snapshot_with_revision("approval")
                .unwrap()
                .unwrap()
        };

        // The save goes through after the claim looked at the snapshot and before it is written.
        let (connector, logger) = store();
        let other = logger.clone();
        *connector.before_claim_write.lock() = Some(Box::new(move || {
            other.save_snapshot("approval", "new", 2.0).unwrap();
        }));
        assert!(!logger
            .claim_approval_resume("approval", 1, "token", 3.0)
            .unwrap());
        assert_eq!(logger.get_approval_resume_claim("approval").unwrap(), None);
        assert_eq!(stored(&logger), ("new".to_string(), 2));

        // The claim is made after the save saw none: the save is taken back.
        let (connector, logger) = store();
        let other = logger.clone();
        *connector.after_claim_read.lock() = Some(Box::new(move || {
            assert!(other
                .claim_approval_resume("approval", 1, "token", 2.0)
                .unwrap());
        }));
        assert!(logger.save_snapshot("approval", "new", 3.0).is_err());
        assert_eq!(stored(&logger), ("old".to_string(), 1));
        assert_eq!(
            logger
                .save_snapshot_claimed("approval", 1, "token", "resumed", 4.0)
                .unwrap(),
            Some(2)
        );

        // A decision that was given stays when the claim that used it is given up.
        let (connector, logger) = store();
        connector
            .put(
                "approval_resume_claims",
                "approval",
                json!({"snapshot_id":"approval","status":"approve","updated_at":1.0,"revision":1}),
            )
            .unwrap();
        let mut replaced = connector.get("snapshots", "approval").unwrap().unwrap();
        replaced["revision"] = json!(2);
        let other = connector.clone();
        *connector.before_claim_write.lock() = Some(Box::new(move || {
            other.put("snapshots", "approval", replaced).unwrap();
        }));
        assert!(!logger
            .claim_approval_resume("approval", 1, "token", 2.0)
            .unwrap());
        assert_eq!(
            logger.get_approval_resume_claim("approval").unwrap(),
            Some(("approve".to_string(), 1.0))
        );
    }

    #[test]
    fn claimed_snapshot_retry_finishes_interrupted_claim_advance() {
        let connector = Arc::new(InMemoryStorageConnector::new());
        let logger = SqliteWalLogger::from_connector(
            connector.clone(),
            WalMode::Memory,
            16,
            OverflowPolicy::Reject,
        );
        logger.save_snapshot("approval", "old", 1.0).unwrap();
        assert!(logger
            .claim_approval_resume("approval", 1, "claim-token", 2.0)
            .unwrap());

        // Model a process crash after the snapshot CAS succeeded but before
        // approval_resume_claims was advanced.
        let mut snapshot = connector.get("snapshots", "approval").unwrap().unwrap();
        snapshot["payload_json"] = json!("new");
        snapshot["updated_at"] = json!(3.0);
        snapshot["revision"] = json!(2);
        connector.put("snapshots", "approval", snapshot).unwrap();

        assert_eq!(
            logger
                .save_snapshot_claimed("approval", 1, "claim-token", "new", 3.0)
                .unwrap(),
            Some(2)
        );
        let claim = connector
            .get("approval_resume_claims", "approval")
            .unwrap()
            .unwrap();
        assert_eq!(claim["snapshot_revision"], 2);
    }

    #[test]
    fn completed_checkpoint_retry_repairs_session_rows_after_connector_error() {
        let connector = Arc::new(FailSessionMessageWrite {
            inner: InMemoryStorageConnector::new(),
            fail_once: AtomicBool::new(true),
        });
        let logger =
            SqliteWalLogger::from_connector(connector, WalMode::Memory, 16, OverflowPolicy::Reject);
        logger
            .save_runner_checkpoint(
                "completion-retry",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                "{\"checkpoint_version\":1}",
                1.0,
            )
            .unwrap();
        let messages = [RunnerSessionMessage {
            role: "assistant".into(),
            content: vec![MessagePart::text("done")],
            tool_calls_json: None,
            tool_call_id: None,
            name: None,
        }];

        let first = logger.complete_runner_checkpoint(
            "completion-retry",
            1,
            2.0,
            Some("completion-retry-session"),
            &messages,
        );
        assert!(first
            .unwrap_err()
            .contains("retry completion to repair them"));
        assert_eq!(
            logger
                .get_session_messages("completion-retry-session")
                .unwrap()
                .len(),
            1,
            "reading the session should repair checkpoint-backed message rows"
        );

        let retried = logger
            .complete_runner_checkpoint(
                "completion-retry",
                1,
                2.0,
                Some("completion-retry-session"),
                &messages,
            )
            .unwrap();
        assert_eq!(retried.status, RunnerCheckpointStatus::Completed);
        assert_eq!(
            logger
                .get_session_messages("completion-retry-session")
                .unwrap()
                .len(),
            1
        );
    }

    fn exercise_logger(logger: &SqliteWalLogger, tamper: impl FnOnce(&SqliteWalLogger)) -> Value {
        logger
            .start_trace("trace-1", "agent", "prompt", 1.0)
            .unwrap();
        logger.finish_trace("trace-1", 2.0, "completed").unwrap();
        logger
            .log_span_with_parent(
                "span-1",
                "trace-1",
                "tool",
                "tool",
                Some("root"),
                Some("{\"ok\":true}"),
                3.0,
            )
            .unwrap();
        logger
            .save_session_message(
                "session-1",
                "user",
                &[MessagePart::text("hello")],
                None,
                None,
                None,
                1.0,
            )
            .unwrap();
        let traces = logger.list_traces(10).unwrap();
        let spans = logger.list_spans_with_parents("trace-1").unwrap();
        let messages = logger.get_session_messages("session-1").unwrap();

        logger
            .save_snapshot("snapshot-1", "{\"answer\":42}", 10.0)
            .unwrap();
        let snapshot = logger.get_snapshot_with_revision("snapshot-1").unwrap();
        let claimed = logger
            .claim_approval_resume("snapshot-1", 1, "token-1", 11.0)
            .unwrap();
        let duplicate_claim = logger
            .claim_approval_resume("snapshot-1", 1, "token-2", 12.0)
            .unwrap();
        let finished = logger
            .finish_approval_resume("snapshot-1", "token-1", "completed", 13.0)
            .unwrap();

        assert!(logger
            .claim_workflow_step("wf", "step", "step#v1", "{}", 1.0)
            .unwrap());
        assert!(!logger
            .claim_workflow_step("wf", "step", "step#v1", "{}", 2.0)
            .unwrap());
        let step = StepSnapshotRecord {
            snapshot_id: "step-snap".into(),
            workflow_id: "wf".into(),
            step_name: "step".into(),
            step_key: Some("step#v1".into()),
            status: "completed".into(),
            input_json: Some("{}".into()),
            output_json: Some("{\"done\":true}".into()),
            error: None,
            duration_ms: 1.0,
        };
        logger
            .finish_workflow_step_claim(&step, "completed", 2.0)
            .unwrap();
        let replay = logger
            .get_step_result("wf", "step", Some("step#v1"))
            .unwrap();

        let cases = vec![
            json!({"id":"case-1","observed":{"content":"ok","history":[],"duration_ms":1.0},"expected":{"expected_output_contains":"ok"}}),
        ];
        let artifact = crate::protocols::evaluate_case_suite(&cases).unwrap();
        let artifact_json = artifact.to_string();
        logger.claim_eval_run("eval-1", 3.0).unwrap();
        let saved = logger
            .save_claimed_eval_run("eval-1", &artifact_json, 4.0)
            .unwrap();
        let eval = logger.get_eval_run("eval-1").unwrap();

        let state = "{\"checkpoint_version\":1,\"value\":1}";
        let checkpoint = logger
            .save_runner_checkpoint("run-1", None, 0, RunnerCheckpointStatus::Ready, state, 5.0)
            .unwrap();
        let advanced = logger
            .save_runner_checkpoint(
                "run-1",
                Some(checkpoint.revision),
                1,
                RunnerCheckpointStatus::ModelInFlight,
                state,
                6.0,
            )
            .unwrap();
        let stale = logger
            .save_runner_checkpoint(
                "run-1",
                Some(checkpoint.revision),
                2,
                RunnerCheckpointStatus::Ready,
                state,
                7.0,
            )
            .unwrap_err();
        tamper(logger);
        let tampered = logger.get_runner_checkpoint("run-1").unwrap_err();

        logger
            .save_runner_checkpoint(
                "completion-run",
                None,
                0,
                RunnerCheckpointStatus::Ready,
                state,
                8.0,
            )
            .unwrap();
        let completion_messages = vec![
            RunnerSessionMessage {
                role: "user".into(),
                content: vec![MessagePart::text("resume me")],
                tool_calls_json: None,
                tool_call_id: None,
                name: None,
            },
            RunnerSessionMessage {
                role: "assistant".into(),
                content: vec![MessagePart::text("done")],
                tool_calls_json: None,
                tool_call_id: None,
                name: None,
            },
        ];
        logger
            .complete_runner_checkpoint(
                "completion-run",
                1,
                9.0,
                Some("completion-session"),
                &completion_messages,
            )
            .unwrap();
        let completed_session_messages = logger.get_session_messages("completion-session").unwrap();
        assert_eq!(completed_session_messages.len(), 2);

        let intent = SideEffectIntent {
            intent_id: "intent-1".into(),
            step_id: "step-1".into(),
            idempotency_key: "idem-1".into(),
            tool_name: "charge".into(),
            arguments_json: "{}".into(),
            capability_tier: CapabilityTier::StableIdempotency,
            status: SideEffectStatus::PendingIntent,
            created_at: 8.0,
            updated_at: 8.0,
            result_json: None,
            error_message: None,
        };
        let prepared = logger.prepare_transactional_side_effect(&intent).unwrap();
        logger
            .finish_transactional_side_effect("intent-1", None, Ok("{\"charged\":true}"))
            .unwrap();
        let final_intent = logger
            .get_intent_by_idempotency_key("idem-1")
            .unwrap()
            .unwrap();

        json!({
            "traces":traces,"spans":spans,"messages":messages,"completed_session_messages":completed_session_messages,"snapshot":snapshot,"approval":[claimed,duplicate_claim,finished],
            "workflow":[replay.map(|r|r.status)],"evaluation":[saved,eval],"checkpoint":[advanced.revision,stale,tampered],
            "side_effect":[prepared,final_intent.status]
        })
    }

    #[test]
    fn sqlite_and_connector_backends_preserve_portable_storage_behavior() {
        let sqlite = SqliteWalLogger::in_memory().unwrap();
        let connector_store = std::sync::Arc::new(InMemoryStorageConnector::new());
        let connector = SqliteWalLogger::from_connector(
            connector_store.clone(),
            WalMode::Memory,
            128,
            OverflowPolicy::Reject,
        );
        let sqlite_result = exercise_logger(&sqlite, |logger| {
            logger
                .sqlite_connection()
                .unwrap()
                .lock()
                .execute(
                    "UPDATE runner_checkpoints SET state_json = ?1 WHERE run_id = ?2",
                    params!["{\"checkpoint_version\":1,\"value\":9}", "run-1"],
                )
                .unwrap();
        });
        let connector_result = exercise_logger(&connector, |_logger| {
            let mut record = connector_store
                .get("runner_checkpoints", "run-1")
                .unwrap()
                .unwrap();
            record["state_json"] = json!("{\"checkpoint_version\":1,\"value\":9}");
            connector_store
                .put("runner_checkpoints", "run-1", record)
                .unwrap();
        });
        assert_eq!(sqlite_result, connector_result);
        assert!(connector_store
            .get("side_effect_idempotency", "idem-1")
            .unwrap()
            .is_some());
    }
}

#[cfg(test)]
mod database_file_tests {
    use super::*;
    use std::time::Duration;

    /// Opens a store on a database another connection holds, which lets go after `held_for`: whether it opened,
    /// and after how long.
    fn open_held(busy_timeout_ms: u64, held_for: Option<Duration>) -> (bool, Duration) {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("held.db");
        let holder = Connection::open(&file).unwrap();
        holder
            .execute_batch("CREATE TABLE held (value); BEGIN EXCLUSIVE;")
            .unwrap();
        let settings = WalSqliteSettings {
            busy_timeout_ms: Some(busy_timeout_ms),
            ..WalSqliteSettings::default()
        };
        let started = std::time::Instant::now();
        // The holder keeps its lock until it is dropped or the thread commits.
        let (held, release) = match held_for {
            Some(held_for) => (
                None,
                Some(std::thread::spawn(move || {
                    std::thread::sleep(held_for);
                    holder.execute_batch("COMMIT").unwrap();
                })),
            ),
            None => (Some(holder), None),
        };
        let mode = WalMode::DiskSync;
        let opened =
            SqliteWalLogger::new_with_settings(&file, mode, 16, OverflowPolicy::Reject, settings);
        let waited = started.elapsed();
        drop(held);
        if let Some(release) = release {
            release.join().unwrap();
        }
        (opened.is_ok(), waited)
    }

    /// No upper limit on the time taken: a loaded machine passes any. That a setting shorter than the
    /// binding's default is the one in force is read back from the connection, and that it is in force
    /// before the statements that wait is shown by the setting longer than the default.
    #[test]
    fn opening_a_locked_database_waits_as_long_as_the_settings_say() {
        // (the wait of a connection that was told none is SQLite's binding's five seconds)
        let binding_default = Duration::from_secs(5);
        let directory = tempfile::tempdir().unwrap();
        for said in [0, 1_500, 60_000] {
            let settings = WalSqliteSettings {
                busy_timeout_ms: Some(said),
                ..WalSqliteSettings::default()
            };
            let logger = SqliteWalLogger::new_with_settings(
                directory.path().join(format!("{said}.db")),
                WalMode::DiskSync,
                16,
                OverflowPolicy::Reject,
                settings,
            )
            .unwrap();
            assert_eq!(logger.sqlite_settings().unwrap().1, said);
        }
        // The lock is never let go: the open gives up, and not before the time said.
        let (opened, waited) = open_held(0, None);
        assert!(!opened, "{waited:?}");
        let (opened, waited) = open_held(1_500, None);
        assert!(
            !opened && waited >= Duration::from_millis(1_400),
            "{opened} {waited:?}"
        );
        // Longer than the binding's own wait: it is still waiting when the lock is let go.
        let held_for = binding_default + Duration::from_secs(1);
        let (opened, waited) = open_held(60_000, Some(held_for));
        assert!(opened && waited >= held_for, "{opened} {waited:?}");
    }

    /// The file SQLite itself reports for the store `dsn` opens (`None`: in memory).
    fn opened_file(dsn: &str) -> Option<PathBuf> {
        let (_, path) = parse_sqlite_dsn(dsn).unwrap();
        let (logger, _) =
            SqliteWalLogger::open_sqlite_path(path.as_deref(), None, 16, OverflowPolicy::Reject)
                .unwrap();
        let super::WalBackend::Sqlite(conn) = &logger.backend else {
            panic!("not a SQLite store: {dsn}");
        };
        let file = conn
            .lock()
            .path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        file
    }

    fn canonical(path: &Path) -> PathBuf {
        path.canonicalize()
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    #[test]
    fn the_database_file_is_the_file_sqlite_opens() {
        let directory = tempfile::tempdir().unwrap();
        let file = |name: &str| directory.path().join(name);
        // A URI path: forward slashes, a leading slash before a Windows drive, spaces escaped.
        let uri_path = |path: &Path| {
            let slashed = path
                .to_string_lossy()
                .replace('\\', "/")
                .replace(' ', "%20");
            if slashed.starts_with('/') {
                slashed
            } else {
                format!("/{slashed}")
            }
        };
        let plain = file("plain.db");
        let dsns = [
            plain.to_string_lossy().into_owned(),
            format!(
                "sqlite:///{}",
                uri_path(&file("dsn.db")).trim_start_matches('/')
            ),
            format!("file:{}?mode=rwc", uri_path(&file("query.db"))),
            format!("file://{}", uri_path(&file("empty authority.db"))),
            format!(
                "file://localhost{}?cache=shared#part",
                uri_path(&file("host.db"))
            ),
        ];
        for dsn in &dsns {
            let expected = sqlite_database_file(dsn)
                .unwrap()
                .unwrap_or_else(|| panic!("no file for {dsn}"));
            let opened = opened_file(dsn).unwrap_or_else(|| panic!("{dsn} opened in memory"));
            assert_eq!(canonical(&expected), canonical(&opened), "{dsn}");
        }
        for dsn in [
            ":memory:".to_string(),
            "file::memory:".to_string(),
            format!("file:{}?mode=memory", uri_path(&file("memory.db"))),
            format!("file:{}?vfs=memdb", uri_path(&file("memdb.db"))),
        ] {
            assert_eq!(sqlite_database_file(&dsn).unwrap(), None, "{dsn}");
            assert_eq!(opened_file(&dsn), None, "{dsn}");
        }
        assert!(!file("memory.db").exists() && !file("memdb.db").exists());
        assert!(sqlite_database_file("file://elsewhere/x.db").is_err());
    }
}

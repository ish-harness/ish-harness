use super::handles::UniversalHandleRegistry;
use super::next_handle;
use crate::persistence::{
    parse_persistence_usize, OverflowPolicy, PostgresConnector, SideEffectIntent,
    SideEffectPreparation, SideEffectStatus, SqliteWalLogger, WalMode,
};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

fn optional_usize(args: &Value, field: &str, default: usize) -> Result<usize, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            parse_persistence_usize(value.as_u64(), field).map_err(super::invalid_argument)
        }
    }
}

/// The optional member `field` as text: unset when absent or null, `invalid_type` when it is anything
/// else. A value of the wrong type is never replaced by the default.
pub(super) fn text<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    super::c_api::typed_option(args, field, "a string", Value::as_str)
}

/// [`text`] for a number.
pub(super) fn number(args: &Value, field: &str) -> Result<Option<f64>, String> {
    super::c_api::typed_option(args, field, "a number", Value::as_f64)
}

/// The time `field` names, else now, in Unix seconds.
pub(super) fn time_or_now(args: &Value, field: &str) -> Result<f64, String> {
    Ok(number(args, field)?
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0))
}

/// The SQLite file of a file-backed persistence handle; `None` for a PostgreSQL one.
fn db_paths() -> &'static dashmap::DashMap<String, Option<std::path::PathBuf>> {
    static PATHS: std::sync::OnceLock<dashmap::DashMap<String, Option<std::path::PathBuf>>> =
        std::sync::OnceLock::new();
    PATHS.get_or_init(dashmap::DashMap::new)
}

/// The SQLite file of a persistence handle (none for an in-memory store or an unknown handle): the
/// location the session store of an agent that uses the persistence lives in.
pub(super) fn db_path_of(handle: &str) -> Option<std::path::PathBuf> {
    db_paths().get(handle).and_then(|path| path.clone())
}

/// Whether a persistence handle keeps its records in PostgreSQL.
pub(super) fn is_postgres_handle(handle: &str) -> bool {
    db_paths().get(handle).is_some_and(|path| path.is_none())
}

/// The text parts of a stored message joined, as `persistence.session.get_messages` returns `content`;
/// `None` when it has no text part.
fn text_of(parts: &[ish_data_plane::types::MessagePart]) -> Option<String> {
    parts
        .iter()
        .any(|part| matches!(part, ish_data_plane::types::MessagePart::Text { .. }))
        .then(|| ish_data_plane::types::parts_text(parts))
}

/// Forget the file of a released persistence handle.
pub(super) fn forget_db_path(handle: &str) {
    db_paths().remove(handle);
}

/// `persistence.create`: open a SQLite WAL store (in memory without a path) and register it.
fn create_store(args: &Value, reg: &UniversalHandleRegistry) -> Result<Value, String> {
    let path = text(args, "path")?;
    // persistence.create and persistence.resolve accept the same paths: SQLite files, DSNs,
    // ':memory:' and postgres:// strings; other backends are refused (not_implemented) by both.
    if !path.is_some_and(crate::persistence::is_postgres_dsn) {
        super::persistence_path_is_memory(path)?;
    }
    let mode_name = text(args, "mode")?;
    let policy_name = text(args, "overflow_policy")?;
    let capacity = optional_usize(args, "capacity", 1024)?;
    let (wal_mode, capacity, overflow) =
        SqliteWalLogger::normalize_options(mode_name, Some(capacity), policy_name)
            .map_err(super::invalid_argument)?;
    if let Some(dsn) = path.filter(|path| crate::persistence::is_postgres_dsn(path)) {
        let mode = mode_name.map(|_| wal_mode);
        return create_postgres_store(args, reg, dsn, mode, capacity, overflow);
    }
    let mode = mode_name.map(|_| wal_mode);
    let parsed_path = path
        .map(super::parse_persistence_dsn)
        .transpose()?
        .and_then(|(_, path)| path);
    // SQLite connection settings of a file store; unset keeps Rust's default
    // (synchronous NORMAL, a 5000 ms busy timeout).
    let settings = crate::persistence::WalSqliteSettings {
        synchronous: super::overrides::sqlite_synchronous(args, "sqlite_synchronous")?,
        busy_timeout_ms: super::overrides::nonnegative_u64(args, "sqlite_busy_timeout_ms")?,
    };
    let (logger, db_path) = SqliteWalLogger::open_sqlite_path_with_settings(
        parsed_path.as_deref(),
        mode,
        capacity,
        overflow,
        settings,
    )?;
    let id = next_handle("wal");
    let wal_mode = serde_json::to_value(logger.wal_mode())
        .ok()
        .and_then(|mode| mode.as_str().map(str::to_owned))
        .unwrap_or_default();
    let sqlite = db_path.as_ref().and(logger.sqlite_settings());
    if let Some(path) = &db_path {
        db_paths().insert(id.clone(), Some(path.clone()));
    }
    let warnings = json!(logger.warnings());
    reg.persistence.insert(id.clone(), logger);
    Ok(json!({
        "handle": id,
        "wal_mode": wal_mode,
        "db_path": db_path.map(|path| path.to_string_lossy().into_owned()),
        "sqlite_synchronous": sqlite.map(|(synchronous, _)| synchronous),
        "sqlite_busy_timeout_ms": sqlite.map(|(_, busy_timeout)| busy_timeout),
        "warnings": warnings,
    }))
}

/// `persistence.create` of a `postgres://` string. The string holds a password: nothing of it is answered.
fn create_postgres_store(
    args: &Value,
    reg: &UniversalHandleRegistry,
    dsn: &str,
    mode: Option<WalMode>,
    capacity: usize,
    overflow: OverflowPolicy,
) -> Result<Value, String> {
    for member in ["sqlite_synchronous", "sqlite_busy_timeout_ms"] {
        if args.get(member).is_some_and(|value| !value.is_null()) {
            return Err(super::invalid_argument(format!(
                "{member} is a setting of a SQLite file, not of PostgreSQL"
            )));
        }
    }
    let mode = mode.unwrap_or(WalMode::DiskSync);
    if mode == WalMode::Memory {
        return Err(super::invalid_argument(
            "mode 'memory' keeps nothing in a database: leave mode out with a PostgreSQL path",
        ));
    }
    let connector = PostgresConnector::open(dsn)?;
    let logger = SqliteWalLogger::from_connector(Arc::new(connector), mode, capacity, overflow);
    let id = next_handle("wal");
    let wal_mode = logger.wal_mode();
    reg.persistence.insert(id.clone(), logger);
    db_paths().insert(id.clone(), None);
    Ok(json!({
        "handle": id,
        "wal_mode": wal_mode,
        "db_path": Value::Null,
        "sqlite_synchronous": Value::Null,
        "sqlite_busy_timeout_ms": Value::Null,
        "warnings": [],
    }))
}

/// An `intent_id` the store does not have is the caller's mistake.
fn require_intent(
    logger: &crate::persistence::SqliteWalLogger,
    intent_id: &str,
) -> Result<(), String> {
    if let Ok(None) = logger.get_intent(intent_id) {
        return Err(crate::ffi::invalid_argument(format!(
            "Unknown side-effect intent '{intent_id}'"
        )));
    }
    Ok(())
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "persistence.create"
            | "persistence.resolve"
            | "persistence.trace.start"
            | "persistence.trace.finish"
            | "persistence.trace.list"
            | "persistence.step.save"
            | "persistence.step.get"
            | "persistence.workflow.steps"
            | "persistence.workflow.list"
            | "persistence.span.log"
            | "persistence.span.list"
            | "persistence.session.save_message"
            | "persistence.session.get_messages"
            | "persistence.flush"
            | "persistence.await_durable_ack"
            | "persistence.ring_buffer_stats"
            | "persistence.telemetry"
            | "persistence.intent.claim_irreversible"
            | "persistence.intent.save"
            | "persistence.intent.get"
            | "persistence.intent.get_by_key"
            | "persistence.intent.update"
            | "persistence.side_effect.prepare"
            | "persistence.side_effect.resolve_status"
            | "persistence.side_effect.finish"
    ) {
        return None;
    }

    let result = (|| match op {
        "persistence.create" => create_store(args, reg),
        "persistence.resolve" => {
            let handle = match args.get("handle") {
                None | Some(Value::Null) => None,
                Some(Value::String(handle)) => Some(handle.as_str()),
                Some(_) => return Err(super::invalid_argument("handle must be a string or null")),
            };
            let path = match args.get("path") {
                None | Some(Value::Null) => None,
                Some(Value::String(path)) => Some(path.as_str()),
                Some(_) => {
                    return Err(super::invalid_argument(
                        super::storage_rules::RESOLVE_ARGUMENT,
                    ))
                }
            };
            if let Some(handle) = handle {
                if path.is_some() {
                    return Err(super::invalid_argument(
                        "persistence.resolve takes a path or a handle, not both",
                    ));
                }
                // An existing store is used as it is.
                let logger = reg
                    .persistence
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
                let mode = logger.wal_mode();
                return Ok(json!({
                    "handle": handle,
                    "created": false,
                    "memory": mode == crate::persistence::WalMode::Memory,
                    "wal_mode": mode,
                    "db_path": Value::Null,
                    "warnings": logger.warnings(),
                }));
            }
            // None opens the default (in-memory) SQLite store; a path or DSN opens that file,
            // ':memory:' (sqlite.path_is_memory) an in-memory one, a postgres:// string its database.
            // Other backends are refused.
            let mut created = create_store(args, reg)?;
            created["created"] = json!(true);
            created["memory"] = json!(created["wal_mode"] == "memory");
            Ok(created)
        }
        "persistence.trace.start" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            logger
                .start_trace(
                    text(args, "trace_id")?.unwrap_or(""),
                    text(args, "agent_name")?.unwrap_or("agent"),
                    text(args, "input_prompt")?.unwrap_or(""),
                    time_or_now(args, "start_time")?,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"started": true}))
        }
        "persistence.trace.finish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            logger
                .finish_trace(
                    text(args, "trace_id")?.unwrap_or(""),
                    time_or_now(args, "end_time")?,
                    text(args, "status")?.unwrap_or("completed"),
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"finished": true}))
        }
        "persistence.trace.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let limit = optional_usize(args, "limit", 100)?;
            let traces = logger.list_traces(limit).map_err(|e| e.to_string())?.into_iter().map(|(trace_id, agent_name, status, input_prompt, start_time, end_time)| json!({"trace_id": trace_id, "agent_name": agent_name, "status": status, "input_prompt": input_prompt, "start_time": start_time, "end_time": end_time})).collect::<Vec<_>>();
            Ok(json!({"traces": traces}))
        }
        "persistence.step.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = text(args, "snapshot_id")?
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let workflow_id = text(args, "workflow_id")?.unwrap_or("default");
            let step_name = text(args, "step_name")?.unwrap_or("step");
            let step_key = text(args, "step_key")?;
            let status = text(args, "status")?.unwrap_or("completed");
            let input = args.get("input").map(Value::to_string);
            let output = super::json_or_text_field(args, "output")?;
            let error = text(args, "error")?;
            let duration = number(args, "duration_ms")?.unwrap_or(0.0);
            let created_at = time_or_now(args, "created_at")?;
            logger
                .save_step_snapshot(
                    &snapshot_id,
                    workflow_id,
                    step_name,
                    step_key,
                    status,
                    input.as_deref(),
                    output.as_deref(),
                    error,
                    duration,
                    created_at,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"snapshot_id": snapshot_id}))
        }
        "persistence.step.get" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = text(args, "snapshot_id")?.unwrap_or("");
            let record = logger
                .get_step_snapshot(snapshot_id)
                .map_err(|e| e.to_string())?;
            let record = record.map(|r| json!({"snapshot_id":r.snapshot_id,"workflow_id":r.workflow_id,"step_name":r.step_name,"step_key":r.step_key,"status":r.status,"input":r.input_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"output":r.output_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"error":r.error,"duration_ms":r.duration_ms}));
            Ok(json!({"step": record}))
        }
        "persistence.workflow.steps" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let workflow_id = text(args, "workflow_id")?.unwrap_or("");
            let steps = logger.get_workflow_steps(workflow_id).map_err(|e| e.to_string())?.into_iter().map(|r| json!({"snapshot_id":r.snapshot_id,"workflow_id":r.workflow_id,"step_name":r.step_name,"step_key":r.step_key,"status":r.status,"input":r.input_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"output":r.output_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"error":r.error,"duration_ms":r.duration_ms})).collect::<Vec<_>>();
            let claims = logger.get_workflow_step_claims(workflow_id).map_err(|e| e.to_string())?.into_iter().map(|r| json!({"workflow_id":r.workflow_id,"step_name":r.step_name,"step_key":r.step_key,"status":r.status,"input":serde_json::from_str::<Value>(&r.input_json).ok(),"output":r.output_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"error":r.error,"updated_at":r.updated_at})).collect::<Vec<_>>();
            Ok(json!({"steps": steps, "execution_claims": claims}))
        }
        "persistence.workflow.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let limit = optional_usize(args, "limit", 100)?;
            let workflows = logger.list_workflows(limit).map_err(|e| e.to_string())?.into_iter().map(|(workflow_id, step_count)| json!({"workflow_id": workflow_id, "step_count": step_count})).collect::<Vec<_>>();
            Ok(json!({"workflows": workflows}))
        }
        "persistence.span.log" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let output = super::json_or_text_field(args, "output")?;
            logger
                .log_span_with_parent(
                    text(args, "span_id")?.unwrap_or(""),
                    text(args, "trace_id")?.unwrap_or(""),
                    text(args, "name")?.unwrap_or(""),
                    text(args, "entity_type")?.unwrap_or("tool"),
                    text(args, "parent_span_id")?,
                    output.as_deref(),
                    number(args, "duration_ms")?.unwrap_or(0.0),
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"logged": true}))
        }
        "persistence.span.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let trace_id = text(args, "trace_id")?.unwrap_or("");
            let spans = logger
                .list_spans_with_parents(trace_id)
                .map_err(|error| error.to_string())?;
            Ok(
                json!({"spans": spans.into_iter().map(|(span_id, trace_id, parent_span_id, name, entity_type, output_json, duration_ms)| json!({"span_id":span_id,"trace_id":trace_id,"parent_span_id":parent_span_id,"name":name,"entity_type":entity_type,"output_text":output_json,"duration_ms":duration_ms,"status":"completed"})).collect::<Vec<_>>()}),
            )
        }
        "persistence.session.save_message" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            // Every member is read before anything is stored.
            let content: Vec<_> = text(args, "content")?
                .map(|text| vec![ish_data_plane::types::MessagePart::text(text)])
                .unwrap_or_default();
            let calls = super::json_or_text_field(args, "tool_calls")?;
            logger
                .save_session_message(
                    text(args, "session_id")?.unwrap_or(""),
                    text(args, "role")?.unwrap_or("user"),
                    &content,
                    calls.as_deref(),
                    text(args, "tool_call_id")?,
                    text(args, "name")?,
                    time_or_now(args, "created_at")?,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"saved": true}))
        }
        "persistence.session.get_messages" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let session_id = text(args, "session_id")?.unwrap_or("");
            let messages = logger.get_session_messages(session_id).map_err(|e| e.to_string())?.into_iter().map(|(role, parts, calls, tool_call_id, name)| json!({"role": role, "content": text_of(&parts), "tool_calls": calls.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()), "tool_calls_text": calls, "tool_call_id": tool_call_id, "name": name})).collect::<Vec<_>>();
            Ok(json!({"messages": messages}))
        }
        "persistence.flush" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            Ok(json!({"flushed": logger.flush().map_err(|e| e.to_string())?}))
        }
        "persistence.await_durable_ack" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let seq = args.get("seq").and_then(Value::as_u64).ok_or_else(|| {
                crate::ffi::invalid_argument("seq must be a non-negative integer")
            })?;
            let timeout_ms = number(args, "timeout_ms")?;
            let timeout = match timeout_ms {
                Some(ms) if !ms.is_finite() || ms < 0.0 => {
                    return Err(crate::ffi::invalid_argument(
                        "timeout_ms must be finite and non-negative",
                    ))
                }
                Some(ms) => Some(
                    std::time::Duration::try_from_secs_f64(ms / 1000.0)
                        .map_err(|_| "timeout_ms is outside the supported duration range")?,
                ),
                None => None,
            };
            logger
                .await_durable_ack(seq, timeout)
                .map_err(|e| e.to_string())?;
            Ok(json!({"acknowledged": true, "seq": seq}))
        }
        "persistence.telemetry" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let action = text(args, "action")?.unwrap_or("diagnostics");
            match action {
                "configure" => {
                    logger.set_diagnostic_capacity(optional_usize(
                        args,
                        "diagnostic_capacity",
                        128,
                    )?)?;
                    Ok(json!({"configured":true}))
                }
                "diagnostics" => Ok(json!({"diagnostics":logger.diagnostics()})),
                "clear_diagnostics" => {
                    logger.clear_diagnostics();
                    Ok(json!({"cleared":true}))
                }
                "record_diagnostic" => {
                    let field = |key| {
                        args.get(key).and_then(Value::as_str).ok_or_else(|| {
                            crate::ffi::invalid_type(format!("{key} must be a string"))
                        })
                    };
                    let timestamp = match args.get("timestamp") {
                        None | Some(Value::Null) => {
                            chrono::Utc::now().timestamp_millis() as f64 / 1000.0
                        }
                        Some(value) => {
                            value.as_f64().filter(|v| v.is_finite()).ok_or_else(|| {
                                crate::ffi::invalid_argument("timestamp must be finite")
                            })?
                        }
                    };
                    logger.record_diagnostic(
                        field("operation")?,
                        field("error_type")?,
                        field("message")?,
                        timestamp,
                    );
                    Ok(json!({"recorded":true}))
                }
                "record_latency" => {
                    let elapsed =
                        args.get("elapsed_ms")
                            .and_then(Value::as_f64)
                            .ok_or_else(|| {
                                crate::ffi::invalid_argument(
                                    "elapsed_ms must be a finite non-negative number",
                                )
                            })?;
                    logger.record_commit_latency(elapsed)?;
                    Ok(json!({"recorded":true}))
                }
                "latency_percentiles" => Ok(logger.commit_latency_percentiles()),
                _ => Err(crate::ffi::invalid_argument(format!(
                    "Unsupported persistence telemetry action '{action}'"
                ))),
            }
        }
        "persistence.ring_buffer_stats" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let (head, durable_seq, buffered, capacity) = logger.ring_buffer_stats();
            Ok(
                json!({"head": head, "durable_seq": durable_seq, "buffered": buffered, "capacity": capacity}),
            )
        }
        "persistence.intent.claim_irreversible" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let intent_value = args.get("intent").cloned().ok_or_else(|| {
                crate::ffi::invalid_argument(
                    "persistence.intent.claim_irreversible requires intent",
                )
            })?;
            let intent: SideEffectIntent = serde_json::from_value(intent_from_wire(intent_value))
                .map_err(|e| {
                crate::ffi::invalid_argument(format!("Invalid side-effect intent: {e}"))
            })?;
            let completed_result = logger
                .claim_irreversible_intent(&intent)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "claimed": completed_result.is_none(),
                "completed_result": parsed_json_text(completed_result.as_deref()),
            }))
        }
        "persistence.intent.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let mut intent_value = args.get("intent").cloned().ok_or_else(|| {
                crate::ffi::invalid_argument("persistence.intent.save requires intent")
            })?;
            // Rust owns the defaults of a new intent: pending status, StableIdempotency tier and
            // Rust-clock timestamps; a host sends only what it sets.
            if let Some(intent) = intent_value.as_object_mut() {
                let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
                for (field, default) in [
                    ("capability_tier", json!("stable_idempotency")),
                    ("status", json!("pending_intent")),
                    ("created_at", json!(now)),
                    ("updated_at", json!(now)),
                ] {
                    if intent.get(field).is_none_or(Value::is_null) {
                        intent.insert(field.to_string(), default);
                    }
                }
            }
            let intent: SideEffectIntent = serde_json::from_value(intent_from_wire(intent_value))
                .map_err(|e| {
                crate::ffi::invalid_argument(format!("Invalid side-effect intent: {e}"))
            })?;
            let sequence = logger.persist_intent(&intent).map_err(|e| e.to_string())?;
            Ok(json!({"sequence": sequence}))
        }
        "persistence.intent.get" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let id = text(args, "intent_id")?.unwrap_or("");
            let intent = logger.get_intent(id).map_err(|e| e.to_string())?;
            Ok(json!({"intent": intent_to_wire(intent)?}))
        }
        "persistence.intent.get_by_key" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let key = text(args, "idempotency_key")?.unwrap_or("");
            let intent = logger
                .get_intent_by_idempotency_key(key)
                .map_err(|e| e.to_string())?;
            Ok(json!({"intent": intent_to_wire(intent)?}))
        }
        "persistence.intent.update" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let id = text(args, "intent_id")?.unwrap_or("");
            let status = match super::overrides::choice(
                args,
                "status",
                &[
                    "pending_intent",
                    "committed_intent",
                    "executed",
                    "completed",
                    "failed",
                    "manual_reconciliation_required",
                ],
            )? {
                Some("pending_intent") => SideEffectStatus::PendingIntent,
                Some("committed_intent") => SideEffectStatus::CommittedIntent,
                Some("executed") => SideEffectStatus::Executed,
                Some("completed") => SideEffectStatus::Completed,
                Some("failed") => SideEffectStatus::Failed,
                _ => SideEffectStatus::ManualReconciliationRequired,
            };
            let result = args.get("result").map(Value::to_string);
            let error = text(args, "error")?;
            let sequence = logger
                .update_intent_status(id, status, result.as_deref(), error)
                .map_err(|e| e.to_string())?;
            Ok(json!({"sequence": sequence}))
        }
        "persistence.side_effect.prepare" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let intent: SideEffectIntent = serde_json::from_value(intent_from_wire(
                args.get("intent").cloned().ok_or_else(|| {
                    crate::ffi::invalid_argument("persistence.side_effect.prepare requires intent")
                })?,
            ))
            .map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid side-effect intent: {error}"))
            })?;
            let prepared = logger
                .prepare_transactional_side_effect(&intent)
                .map_err(|error| error.to_string())?;
            preparation_to_wire(prepared)
        }
        "persistence.side_effect.resolve_status" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let intent_id = text(args, "intent_id")?.unwrap_or("");
            let lookup = match text(args, "error")? {
                Some(error) => Err(error.to_string()),
                None => Ok(args
                    .get("result")
                    .filter(|result| !result.is_null())
                    .map(Value::to_string)),
            };
            require_intent(&logger, intent_id)?;
            let resolved: SideEffectPreparation = logger
                .resolve_side_effect_status_lookup(intent_id, lookup)
                .map_err(|error| error.to_string())?;
            preparation_to_wire(resolved)
        }
        "persistence.side_effect.finish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let intent_id = text(args, "intent_id")?.unwrap_or("");
            let stored_result = args
                .get("result")
                .filter(|result| !result.is_null())
                .map(Value::to_string);
            let result = match (stored_result.as_deref(), text(args, "error")?) {
                (Some(result), None) => Ok(result),
                (None, Some(error)) => Err(error),
                _ => {
                    return Err(crate::ffi::invalid_argument(
                        "provide exactly one of result or error",
                    ))
                }
            };
            let claim_token = text(args, "claim_token")?;
            require_intent(&logger, intent_id)?;
            logger
                .finish_transactional_side_effect(intent_id, claim_token, result)
                .map_err(|error| error.to_string())?;
            Ok(json!({"finished": true}))
        }
        _ => unreachable!("persistence dispatch guard and match must stay in sync"),
    })();
    if let Err(error) = &result {
        record_failed_write(op, args, reg, error);
    }
    Some(result)
}

/// The stored intent record keeps its arguments and result as JSON text; the wire carries them as
/// JSON values (`arguments`, `result`).
fn intent_from_wire(mut intent: Value) -> Value {
    if let Some(object) = intent.as_object_mut() {
        if let Some(arguments) = object.remove("arguments") {
            object.insert(
                "arguments_json".into(),
                Value::String(arguments.to_string()),
            );
        }
        match object.remove("result") {
            Some(Value::Null) | None => {}
            Some(result) => {
                object.insert("result_json".into(), Value::String(result.to_string()));
            }
        }
    }
    intent
}

fn parsed_json_text(text: Option<&str>) -> Value {
    text.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// The wire form of a stored intent: every member present, the arguments and result as JSON values.
fn intent_to_wire(intent: Option<SideEffectIntent>) -> Result<Value, String> {
    let Some(intent) = intent else {
        return Ok(Value::Null);
    };
    let mut wire = serde_json::to_value(&intent).map_err(|error| error.to_string())?;
    if let Some(object) = wire.as_object_mut() {
        let arguments = object.remove("arguments_json");
        object.insert(
            "arguments".into(),
            parsed_json_text(arguments.as_ref().and_then(Value::as_str)),
        );
        let result = object.remove("result_json");
        object.insert(
            "result".into(),
            parsed_json_text(result.as_ref().and_then(Value::as_str)),
        );
    }
    Ok(wire)
}

/// A preparation names a stored result as JSON text; the wire carries it as a JSON value.
fn preparation_to_wire(prepared: SideEffectPreparation) -> Result<Value, String> {
    let mut wire = serde_json::to_value(prepared).map_err(|error| error.to_string())?;
    if let Some(object) = wire.as_object_mut() {
        if let Some(result) = object.remove("result_json") {
            object.insert("result".into(), parsed_json_text(result.as_str()));
        }
    }
    Ok(wire)
}

/// Writes whose failure Rust records in the store's bounded diagnostics before the error reaches
/// the caller: the caller still gets the error, and the diagnostic is supplemental context.
const DIAGNOSED_WRITES: &[&str] = &[
    "persistence.trace.start",
    "persistence.trace.finish",
    "persistence.span.log",
    "persistence.session.save_message",
    "persistence.step.save",
    "persistence.flush",
];

/// Record a failed write in its store's diagnostics: the operation, the error code SDKs see (or
/// `error` for an uncoded failure) and the error text. An invalid handle has no store to record in.
fn record_failed_write(op: &str, args: &Value, reg: &UniversalHandleRegistry, error: &str) {
    if !DIAGNOSED_WRITES.contains(&op) {
        return;
    }
    let Some(logger) = args
        .get("handle")
        .and_then(Value::as_str)
        .and_then(|handle| reg.persistence.get(handle))
    else {
        return;
    };
    let envelope = super::coded_error_envelope(error.to_string());
    logger.record_diagnostic(
        op,
        envelope["code"].as_str().unwrap_or("error"),
        envelope["error"].as_str().unwrap_or(error),
        chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_trace_prompt_is_stored_masked() {
        let call = |operation: &str, args: serde_json::Value| -> serde_json::Value {
            let answer = crate::ffi::ish_invoke_json(operation, &args.to_string());
            serde_json::from_str(&answer).unwrap()
        };
        let created = call("persistence.create", serde_json::json!({"memory": true}));
        let handle = created["data"]["handle"].clone();
        let key = "sk-abcdefghijklmnopqrstuvwxyz0123";
        let started = call(
            "persistence.trace.start",
            serde_json::json!({"handle": handle, "trace_id": "masked", "agent_name": "a", "input_prompt": format!("use {key}")}),
        );
        assert_eq!(started["ok"], true, "{started}");
        let listed = call(
            "persistence.trace.list",
            serde_json::json!({"handle": handle}),
        )
        .to_string();
        assert!(
            listed.contains("masked") && !listed.contains(key),
            "{listed}"
        );
    }

    use super::super::ish_invoke_json;
    use serde_json::{json, Value};

    #[test]
    fn persistence_dispatch_creates_and_uses_memory_logger() {
        let created: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.create",
            r#"{"mode":"memory"}"#,
        ))
        .unwrap();
        assert_eq!(created["ok"], true);
        let handle = created["data"]["handle"].as_str().unwrap();

        let started: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.trace.start",
            &json!({
                "handle": handle,
                "trace_id": "trace-persistence-dispatch",
                "agent_name": "test",
                "input_prompt": "hello"
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(started["ok"], true);

        let listed: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.trace.list",
            &json!({"handle": handle}).to_string(),
        ))
        .unwrap();
        assert_eq!(
            listed["data"]["traces"][0]["trace_id"],
            "trace-persistence-dispatch"
        );

        super::super::global_registry().persistence.remove(handle);
    }

    #[test]
    fn persistence_numeric_limits_preserve_defaults_and_reject_invalid_values() {
        fn invoke(op: &str, payload: Value) -> Value {
            serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
        }

        let default_create = invoke("persistence.create", json!({"mode":"memory"}));
        assert_eq!(default_create["ok"], true, "{default_create}");
        let default_handle = default_create["data"]["handle"].as_str().unwrap();
        let stats = invoke(
            "persistence.ring_buffer_stats",
            json!({"handle":default_handle}),
        );
        assert_eq!(stats["data"]["capacity"], 1024);
        super::super::global_registry()
            .persistence
            .remove(default_handle);

        let zero_create = invoke("persistence.create", json!({"mode":"memory", "capacity":0}));
        assert_eq!(zero_create["ok"], true, "{zero_create}");
        let zero_handle = zero_create["data"]["handle"].as_str().unwrap();
        let stats = invoke(
            "persistence.ring_buffer_stats",
            json!({"handle":zero_handle}),
        );
        assert_eq!(stats["data"]["capacity"], 0);
        super::super::global_registry()
            .persistence
            .remove(zero_handle);

        for capacity in [json!(-1), json!(true), json!(1.5), json!("invalid")] {
            let invalid = invoke(
                "persistence.create",
                json!({"mode":"memory", "capacity":capacity}),
            );
            assert_eq!(invalid["ok"], false, "{invalid}");
            assert_eq!(
                invalid["error"],
                "capacity must be a non-negative integer in range"
            );
        }

        let logger = invoke("persistence.create", json!({"mode":"memory", "capacity":8}));
        let handle = logger["data"]["handle"].as_str().unwrap();
        assert_eq!(
            invoke(
                "persistence.trace.start",
                json!({"handle":handle, "trace_id":"numeric-limits", "agent_name":"test"}),
            )["ok"],
            true
        );
        assert_eq!(
            invoke(
                "persistence.step.save",
                json!({"handle":handle, "workflow_id":"numeric-limits", "step_name":"step"}),
            )["ok"],
            true
        );
        assert_eq!(
            invoke("persistence.trace.list", json!({"handle":handle}))["data"]["traces"][0]
                ["trace_id"],
            "numeric-limits"
        );
        assert_eq!(
            invoke("persistence.workflow.list", json!({"handle":handle}))["data"]["workflows"][0]
                ["workflow_id"],
            "numeric-limits"
        );
        assert_eq!(
            invoke(
                "persistence.trace.list",
                json!({"handle":handle, "limit":0})
            )["data"]["traces"],
            json!([])
        );
        assert_eq!(
            invoke(
                "persistence.workflow.list",
                json!({"handle":handle, "limit":0})
            )["data"]["workflows"],
            json!([])
        );
        for operation in ["persistence.trace.list", "persistence.workflow.list"] {
            for limit in [json!(-1), json!(true), json!(1.5), json!("invalid")] {
                let invalid = invoke(operation, json!({"handle":handle, "limit":limit}));
                assert_eq!(invalid["ok"], false, "{operation}: {invalid}");
                assert_eq!(
                    invalid["error"],
                    "limit must be a non-negative integer in range"
                );
            }
        }
        super::super::global_registry().persistence.remove(handle);
    }

    #[test]
    fn durability_acknowledgements_and_ring_stats_are_available_over_ffi() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("durability.sqlite");
        let created: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.create",
            &json!({"path":path,"mode":"disk_sync"}).to_string(),
        ))
        .unwrap();
        let handle = created["data"]["handle"].as_str().unwrap();
        let started: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.trace.start",
            &json!({"handle":handle,"trace_id":"durability-ack","agent_name":"test","input_prompt":""}).to_string(),
        )).unwrap();
        assert_eq!(started["ok"], true);
        let stats_before: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.ring_buffer_stats",
            &json!({"handle":handle}).to_string(),
        ))
        .unwrap();
        let sequence = stats_before["data"]["head"].as_u64().unwrap() - 1;
        assert!(sequence > 0);
        let ack: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.await_durable_ack",
            &json!({"handle":handle,"seq":sequence,"timeout_ms":1000}).to_string(),
        ))
        .unwrap();
        assert_eq!(ack["ok"], true, "{ack}");
        assert_eq!(ack["data"]["acknowledged"], true, "{ack}");
        let stats: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.ring_buffer_stats",
            &json!({"handle":handle}).to_string(),
        ))
        .unwrap();
        assert!(stats["data"]["durable_seq"].as_u64().unwrap() >= sequence);
        assert_eq!(stats["data"]["buffered"], 0);
        assert!(stats["data"]["capacity"].as_u64().unwrap() > 0);
        let invalid: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.await_durable_ack",
            &json!({"handle":handle,"seq":sequence,"timeout_ms":-1}).to_string(),
        ))
        .unwrap();
        assert_eq!(invalid["ok"], false);
        let schema: Value = serde_json::from_str(&ish_invoke_json(
            "abi.schema",
            r#"{"operation":"persistence.await_durable_ack"}"#,
        ))
        .unwrap();
        assert_eq!(
            schema["data"]["schema"]["request_schema"]["required"][1],
            "seq"
        );
        let validation: Value = serde_json::from_str(&ish_invoke_json(
            "abi.validate",
            &json!({"operation":"persistence.ring_buffer_stats","payload":{"handle":handle}})
                .to_string(),
        ))
        .unwrap();
        assert_eq!(validation["data"]["schema_available"], true);
        assert_eq!(validation["data"]["valid"], true);
        super::super::global_registry().persistence.remove(handle);
    }

    #[test]
    fn persistence_side_effect_operations_share_capability_tier_decisions() {
        fn invoke(op: &str, payload: Value) -> Value {
            let envelope: Value =
                serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap();
            assert_eq!(envelope["ok"], true, "{op}: {envelope}");
            envelope["data"].clone()
        }

        let handle = invoke("persistence.create", json!({"mode":"memory"}))["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let intent = |id: &str, key: &str, tier: &str| {
            json!({
                "intent_id": id,
                "step_id": "step-1",
                "idempotency_key": key,
                "tool_name": "charge",
                "arguments": {"amount": 3},
                "capability_tier": tier,
                "status": "pending_intent",
                "created_at": 1.0,
                "updated_at": 1.0
            })
        };

        let status_intent = intent("status-intent", "status-key", "status_lookup");
        assert_eq!(
            invoke(
                "persistence.side_effect.prepare",
                json!({"handle":handle,"intent":status_intent})
            )["action"],
            "execute"
        );
        invoke(
            "persistence.side_effect.finish",
            json!({"handle":handle,"intent_id":"status-intent","error":"provider timed out"}),
        );
        assert_eq!(
            invoke(
                "persistence.side_effect.prepare",
                json!({"handle":handle,"intent":intent("retry","status-key","status_lookup")})
            )["action"],
            "lookup"
        );
        let resolved = invoke(
            "persistence.side_effect.resolve_status",
            json!({"handle":handle,"intent_id":"status-intent","result":"settled"}),
        );
        assert_eq!(resolved["action"], "completed");
        assert_eq!(resolved["result"], "settled");
        assert_eq!(
            invoke(
                "persistence.side_effect.prepare",
                json!({"handle":handle,"intent":intent("retry-again","status-key","status_lookup")})
            )["action"],
            "completed"
        );

        let stable_intent = intent("stable-intent", "stable-key", "stable_idempotency");
        assert_eq!(
            invoke(
                "persistence.side_effect.prepare",
                json!({"handle":handle,"intent":stable_intent})
            )["action"],
            "execute"
        );
        invoke(
            "persistence.side_effect.finish",
            json!({"handle":handle,"intent_id":"stable-intent","error":"temporary error"}),
        );
        assert_eq!(
            invoke(
                "persistence.side_effect.prepare",
                json!({"handle":handle,"intent":intent("stable-retry","stable-key","stable_idempotency")})
            )["action"],
            "execute"
        );
        let conflicting_intent = intent("conflicting-retry", "stable-key", "stable_idempotency");
        let mut conflicting_intent = conflicting_intent;
        conflicting_intent["arguments"] = json!({"amount": 99});
        let conflict: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.side_effect.prepare",
            &json!({"handle":handle,"intent":conflicting_intent}).to_string(),
        ))
        .unwrap();
        assert_eq!(conflict["ok"], false);
        assert!(conflict["error"]
            .as_str()
            .unwrap()
            .contains("reused with different side-effect arguments"));

        super::super::global_registry().persistence.remove(&handle);
    }
}

#[cfg(test)]
mod resolve_tests {
    use crate::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    fn invoke(payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(
            "persistence.resolve",
            &payload.to_string(),
        ))
        .unwrap()
    }

    #[test]
    fn resolve_opens_default_path_and_memory_stores_and_passes_handles_through() {
        let default = invoke(json!({}));
        assert_eq!(default["ok"], true, "{default}");
        assert_eq!(default["data"]["created"], true);
        assert_eq!(default["data"]["memory"], true);
        assert_eq!(default["data"]["db_path"], Value::Null);
        let memory = invoke(json!({"path": ":memory:"}));
        assert_eq!(memory["data"]["memory"], true, "{memory}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/trace.db");
        let file = invoke(json!({"path": path.to_str().unwrap()}));
        assert_eq!(file["data"]["memory"], false, "{file}");
        assert_eq!(file["data"]["db_path"], path.to_str().unwrap());
        let handle = file["data"]["handle"].as_str().unwrap();
        let existing = invoke(json!({"handle": handle}));
        assert_eq!(existing["data"]["handle"], handle, "{existing}");
        assert_eq!(existing["data"]["created"], false);
        assert_eq!(existing["data"]["memory"], false);
        assert_eq!(invoke(json!({"handle": "wal_missing"}))["ok"], false);
        assert_eq!(
            invoke(json!({"handle": handle, "path": ":memory:"}))["ok"],
            false
        );
        let mysql = invoke(json!({"path": "mysql://db/x"}));
        assert_eq!(mysql["code"], "not_implemented", "{mysql}");
        assert_eq!(
            mysql["error"],
            "Persistence backend 'mysql' is not implemented; use SQLite or a custom persistence object"
        );
        for op in [
            "sqlite.dsn.parse",
            "sqlite.path_is_memory",
            "persistence.create",
        ] {
            let key = if op == "sqlite.dsn.parse" {
                "dsn"
            } else {
                "path"
            };
            let refused: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
                op,
                &json!({key: "mysql://db/x"}).to_string(),
            ))
            .unwrap();
            assert_eq!(refused["code"], "not_implemented", "{op}: {refused}");
        }
        for created in [&default, &memory, &file] {
            crate::ffi::global_registry()
                .persistence
                .remove(created["data"]["handle"].as_str().unwrap());
        }
    }

    #[test]
    fn a_member_of_the_wrong_type_is_refused_and_nothing_is_stored() {
        let call = |op: &str, payload: Value| -> Value {
            serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
        };
        let store = call("persistence.create", json!({}))["data"]["handle"].clone();
        let with = |mut payload: Value, member: &str, value: Value| {
            payload["handle"] = store.clone();
            payload[member] = value;
            payload
        };
        let refused = |op: &str, payload: Value, member: &str, value: Value| {
            let answer = call(op, with(payload, member, value));
            assert_eq!(answer["code"], "invalid_type", "{op} {member}: {answer}");
            assert!(
                answer["error"].as_str().unwrap().contains(member),
                "{op} {member}: {answer}"
            );
        };

        let message = json!({"session_id": "s", "content": "hello"});
        for member in ["session_id", "role", "content", "tool_call_id", "name"] {
            refused(
                "persistence.session.save_message",
                message.clone(),
                member,
                json!(5),
            );
        }
        refused(
            "persistence.session.save_message",
            message.clone(),
            "content",
            json!([{"type": "text", "text": "hello"}]),
        );
        refused(
            "persistence.session.save_message",
            message.clone(),
            "created_at",
            json!("now"),
        );
        for session in ["s", "5"] {
            let stored = call(
                "persistence.session.get_messages",
                json!({"handle": store, "session_id": session}),
            );
            assert_eq!(stored["data"]["messages"], json!([]), "{session:?}");
        }
        // A null member is an absent one.
        let null = json!({"handle": store, "session_id": "s", "role": null, "content": null,
                          "tool_call_id": null, "name": null, "created_at": null});
        assert_eq!(call("persistence.session.save_message", null)["ok"], true);
        let stored = call(
            "persistence.session.get_messages",
            json!({"handle": store, "session_id": "s"}),
        );
        assert_eq!(stored["data"]["messages"][0]["role"], "user");

        for (op, payload, member, value) in [
            (
                "persistence.session.get_messages",
                json!({}),
                "session_id",
                json!(5),
            ),
            (
                "persistence.trace.start",
                json!({"trace_id": "t"}),
                "trace_id",
                json!(5),
            ),
            (
                "persistence.trace.start",
                json!({"trace_id": "t"}),
                "agent_name",
                json!(5),
            ),
            (
                "persistence.trace.start",
                json!({"trace_id": "t"}),
                "input_prompt",
                json!(5),
            ),
            (
                "persistence.trace.start",
                json!({"trace_id": "t"}),
                "start_time",
                json!("1"),
            ),
            (
                "persistence.trace.finish",
                json!({"trace_id": "t"}),
                "status",
                json!(false),
            ),
            (
                "persistence.trace.finish",
                json!({"trace_id": "t"}),
                "end_time",
                json!("1"),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "snapshot_id",
                json!(5),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "workflow_id",
                json!(5),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "step_name",
                json!(5),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "step_key",
                json!(5),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "status",
                json!(5),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "error",
                json!({}),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "duration_ms",
                json!("1"),
            ),
            (
                "persistence.step.save",
                json!({"workflow_id": "w", "step_name": "n"}),
                "created_at",
                json!("1"),
            ),
            ("persistence.step.get", json!({}), "snapshot_id", json!(5)),
            (
                "persistence.workflow.steps",
                json!({}),
                "workflow_id",
                json!(5),
            ),
            (
                "persistence.span.log",
                json!({"span_id": "a", "trace_id": "t", "name": "n"}),
                "span_id",
                json!(5),
            ),
            (
                "persistence.span.log",
                json!({"span_id": "a", "trace_id": "t", "name": "n"}),
                "trace_id",
                json!(5),
            ),
            (
                "persistence.span.log",
                json!({"span_id": "a", "trace_id": "t", "name": "n"}),
                "name",
                json!(5),
            ),
            (
                "persistence.span.log",
                json!({"span_id": "a", "trace_id": "t", "name": "n"}),
                "entity_type",
                json!(5),
            ),
            (
                "persistence.span.log",
                json!({"span_id": "a", "trace_id": "t", "name": "n"}),
                "parent_span_id",
                json!(5),
            ),
            (
                "persistence.span.log",
                json!({"span_id": "a", "trace_id": "t", "name": "n"}),
                "duration_ms",
                json!("1"),
            ),
            ("persistence.span.list", json!({}), "trace_id", json!(5)),
            (
                "persistence.await_durable_ack",
                json!({"seq": 0}),
                "timeout_ms",
                json!("1"),
            ),
            ("persistence.telemetry", json!({}), "action", json!(5)),
            ("persistence.intent.get", json!({}), "intent_id", json!(5)),
            (
                "persistence.intent.get_by_key",
                json!({}),
                "idempotency_key",
                json!(5),
            ),
            (
                "persistence.intent.update",
                json!({"status": "failed"}),
                "intent_id",
                json!(5),
            ),
            (
                "persistence.intent.update",
                json!({"intent_id": "i", "status": "failed"}),
                "error",
                json!(5),
            ),
            (
                "persistence.side_effect.resolve_status",
                json!({}),
                "intent_id",
                json!(5),
            ),
            (
                "persistence.side_effect.resolve_status",
                json!({"intent_id": "i"}),
                "error",
                json!({}),
            ),
            (
                "persistence.side_effect.finish",
                json!({"result": 1}),
                "intent_id",
                json!(5),
            ),
            (
                "persistence.side_effect.finish",
                json!({"intent_id": "i", "result": 1}),
                "error",
                json!(5),
            ),
            (
                "persistence.side_effect.finish",
                json!({"intent_id": "i", "result": 1}),
                "claim_token",
                json!(5),
            ),
            (
                "persistence.snapshot.save",
                json!({"payload": {}}),
                "snapshot_id",
                json!(5),
            ),
            (
                "persistence.snapshot.save",
                json!({"snapshot_id": "a", "payload": {}}),
                "updated_at",
                json!("1"),
            ),
            (
                "persistence.snapshot.save_claimed",
                json!({"snapshot_id": "a", "expected_revision": 1, "claim_token": "c", "payload": {}}),
                "updated_at",
                json!("1"),
            ),
            (
                "persistence.snapshot.get",
                json!({}),
                "snapshot_id",
                json!(5),
            ),
            (
                "approval.resume.inspect",
                json!({"snapshot_id": "a"}),
                "verify_environment",
                json!("false"),
            ),
            (
                "approval.resume.inspect",
                json!({"snapshot_id": "a"}),
                "on_drift",
                json!(5),
            ),
            (
                "approval.resume.inspect",
                json!({"snapshot_id": "a"}),
                "base_dir",
                json!(5),
            ),
            (
                "approval.resume.begin",
                json!({"snapshot_id": "a", "approved": true}),
                "expected_revision",
                json!("7"),
            ),
            (
                "approval.resume.begin",
                json!({"snapshot_id": "a", "approved": true}),
                "feedback",
                json!(5),
            ),
            (
                "approval.resume.finish",
                json!({"snapshot_id": "a", "claim_token": "c"}),
                "status",
                json!(false),
            ),
            (
                "approval.resume.history",
                json!({"history": [], "action_results": []}),
                "warning",
                json!(5),
            ),
            (
                "approval.resume.history",
                json!({"history": [], "action_results": []}),
                "actions",
                json!({}),
            ),
        ] {
            refused(op, payload, member, value);
        }
        for (member, value) in [
            ("path", json!(5)),
            ("mode", json!(5)),
            ("overflow_policy", json!(5)),
        ] {
            let mut payload = json!({});
            payload[member] = value;
            let answer = call("persistence.create", payload);
            assert_eq!(answer["code"], "invalid_type", "{member}: {answer}");
        }
        // No refused write left a record behind.
        for (op, list) in [
            ("persistence.trace.list", "traces"),
            ("persistence.workflow.list", "workflows"),
        ] {
            assert_eq!(
                call(op, json!({"handle": store}))["data"][list],
                json!([]),
                "{op}"
            );
        }
    }
}

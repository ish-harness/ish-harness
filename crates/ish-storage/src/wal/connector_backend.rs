//! Record mapping for the host-owned `StorageConnector` backend.
//!
//! Portable policy stays in `SqliteWalLogger`; this module only maps its
//! existing records and ordered log operations to the connector contract.

use super::*;
use crate::connector::StorageConnector;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub(super) fn sql_error(error: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(io::Error::other(error.into())))
}

pub(super) fn next_revision(revision: u64) -> Result<u64, String> {
    revision
        .checked_add(1)
        .ok_or_else(|| "storage connector revision overflow".to_string())
}

/// Materialize the session rows recorded in a completed runner checkpoint.
/// The checkpoint is the commit record; this operation is idempotent so a
/// retry or session read can repair a crash between checkpoint CAS and row
/// materialization.
pub(super) fn materialize_checkpoint_messages(
    connector: &dyn StorageConnector,
    checkpoint: &Value,
) -> Result<(), String> {
    let run_id = checkpoint
        .get("run_id")
        .and_then(Value::as_str)
        .ok_or("completed runner checkpoint is missing run_id")?;
    let revision = checkpoint
        .get("revision")
        .and_then(Value::as_u64)
        .ok_or("completed runner checkpoint is missing revision")?;
    let Some(expected_revision) = revision.checked_sub(1) else {
        return Err("completed runner checkpoint revision must be at least 1".into());
    };
    let Some(messages) = checkpoint
        .get("completion_messages")
        .and_then(Value::as_array)
    else {
        return Ok(());
    };
    for (index, message) in messages.iter().enumerate() {
        let key = format!("{run_id}:{expected_revision}:{index:08}");
        match connector.put_if("session_messages", &key, message.clone(), None) {
            Ok(true) => {}
            Ok(false) => match connector.get("session_messages", &key)? {
                Some(existing) if existing == *message => {}
                Some(_) => {
                    return Err(format!(
                        "completed runner checkpoint session message '{key}' conflicts with the stored row"
                    ));
                }
                None => {
                    return Err(format!(
                        "completed runner checkpoint session message '{key}' disappeared during verification"
                    ));
                }
            },
            Err(write_error) => match connector.get("session_messages", &key) {
                Ok(Some(existing)) if existing == *message => {}
                Ok(existing) => {
                    return Err(format!(
                        "{write_error}; unable to materialize completed session message '{key}' (observed {existing:?})"
                    ));
                }
                Err(read_error) => {
                    return Err(format!(
                        "{write_error}; unable to verify completed session message '{key}': {read_error}"
                    ));
                }
            },
        }
    }
    Ok(())
}

pub(super) fn materialize_session_checkpoint_messages(
    connector: &dyn StorageConnector,
    session_id: &str,
) -> Result<(), String> {
    let checkpoints = query(
        connector,
        "runner_checkpoints",
        &[
            ("status", json!("completed")),
            ("completion_session_id", json!(session_id)),
        ],
        None,
        false,
        None,
    )?;
    for checkpoint in checkpoints {
        materialize_checkpoint_messages(connector, &checkpoint)?;
    }
    Ok(())
}

pub(super) fn persist_indexed_intent(
    connector: &dyn StorageConnector,
    idempotency_key: &str,
    intent_id: &str,
    record: Value,
) -> Result<(), String> {
    let reservation_token = Uuid::new_v4().to_string();
    let index = json!({"intent_id":intent_id,"reservation_token":reservation_token.clone()});
    match connector.put_if("side_effect_idempotency", idempotency_key, index, None) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "idempotency key '{idempotency_key}' already exists"
            ))
        }
        Err(write_error) => match connector.get("side_effect_idempotency", idempotency_key) {
            Ok(Some(current))
                if current.get("reservation_token").and_then(Value::as_str)
                    == Some(reservation_token.as_str()) => {}
            Ok(_) => return Err(write_error),
            Err(read_error) => {
                return Err(format!(
                    "{write_error}; unable to determine idempotency reservation state: {read_error}"
                ));
            }
        },
    }

    match connector.put_if("side_effect_intents", intent_id, record.clone(), None) {
        Ok(true) => Ok(()),
        Ok(false) => {
            release_intent_reservation(connector, idempotency_key, &reservation_token)?;
            Err(format!("side-effect intent '{intent_id}' already exists"))
        }
        Err(write_error) => match connector.get("side_effect_intents", intent_id) {
            Ok(Some(current)) if current == record => Ok(()),
            Ok(Some(_)) => {
                release_intent_reservation(connector, idempotency_key, &reservation_token)?;
                Err(format!(
                    "{write_error}; side-effect intent '{intent_id}' already exists with different contents"
                ))
            }
            Ok(None) => {
                release_intent_reservation(connector, idempotency_key, &reservation_token)?;
                Err(write_error)
            }
            Err(read_error) => Err(format!(
                "{write_error}; unable to determine side-effect intent '{intent_id}' write state: {read_error}"
            )),
        },
    }
}

/// What an earlier, failed attempt of the same logged write left behind: the whole record (nothing
/// is left to do), or only the reservation of its key, which is given up so that the write can be made.
fn written_before(
    connector: &dyn StorageConnector,
    idempotency_key: &str,
    intent_id: &str,
    record: &Value,
) -> Result<bool, String> {
    let Some(index) = connector.get("side_effect_idempotency", idempotency_key)? else {
        return Ok(false);
    };
    if index.get("intent_id").and_then(Value::as_str) != Some(intent_id) {
        return Ok(false);
    }
    match connector.get("side_effect_intents", intent_id)? {
        Some(current) => Ok(current == *record),
        None => {
            if let Some(token) = index.get("reservation_token").and_then(Value::as_str) {
                release_intent_reservation(connector, idempotency_key, token)?;
            }
            Ok(false)
        }
    }
}

fn release_intent_reservation(
    connector: &dyn StorageConnector,
    idempotency_key: &str,
    reservation_token: &str,
) -> Result<(), String> {
    match connector.get("side_effect_idempotency", idempotency_key)? {
        None => Ok(()),
        Some(index)
            if index.get("reservation_token").and_then(Value::as_str)
                == Some(reservation_token) =>
        {
            if connector.delete("side_effect_idempotency", idempotency_key)? {
                Ok(())
            } else {
                Err(format!(
                    "failed to release idempotency reservation '{idempotency_key}'"
                ))
            }
        }
        Some(_) => Err(format!(
            "idempotency reservation '{idempotency_key}' changed before cleanup"
        )),
    }
}

pub(super) fn query(
    connector: &dyn StorageConnector,
    collection: &str,
    filters: &[(&str, Value)],
    order_by: Option<&str>,
    descending: bool,
    limit: Option<usize>,
) -> Result<Vec<Value>, String> {
    let filters: BTreeMap<String, Value> = filters
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect();
    connector.query(collection, &filters, order_by, descending, limit)
}

/// One logger's identity as a writer of a connector store, which other loggers, also of other
/// processes, write to too.
pub(super) struct ConnectorWriter {
    /// Marks the rows this logger wrote, so that a write applied again knows its own row.
    id: String,
    /// Microseconds since 1970 when the logger was made. The order of the step snapshots it
    /// writes is counted from here.
    started: u64,
    /// The number each session's next message takes, if no other writer takes it first, for the
    /// sessions last written ([`REMEMBERED_SESSIONS`] at most); of the others the store is asked.
    next_message: parking_lot::Mutex<HashMap<String, u64>>,
}

impl Default for ConnectorWriter {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            started: microseconds_now(),
            next_message: Default::default(),
        }
    }
}

fn microseconds_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_micros() as u64)
}

/// The time a trace or span row is written, in microseconds since 1970 and after that of every row
/// this process wrote before, also when the clock is coarse or set back.
fn write_time() -> u64 {
    static LAST: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);
    let mut last = LAST.lock();
    *last = microseconds_now().max(last.saturating_add(1));
    *last
}

/// The members of a trace or span row that give the place it is listed at.
const PLACE: [&str; 3] = ["_sequence", "_writer", "_write_number"];

/// Store a trace or span row, with one call for a row that is new. Rows are listed by the time they
/// were first written ([`PLACE`]: the time, then the logger, then its write number), so a row written
/// again keeps its place, as on SQLite. The rows of one process are in the order they were written;
/// between processes and machines the order is only as good as their clocks.
fn put_row(
    connector: &dyn StorageConnector,
    writer: &ConnectorWriter,
    seq: u64,
    collection: &str,
    key: &str,
    mut row: Value,
) -> Result<(), String> {
    row["_sequence"] = json!(write_time());
    row["_writer"] = json!(writer.id);
    row["_write_number"] = json!(seq);
    if connector.put_if(collection, key, row.clone(), None)? {
        return Ok(());
    }
    if let Some(stored) = connector.get(collection, key)? {
        for member in PLACE {
            if let Some(value) = stored.get(member) {
                row[member] = value.clone();
            }
        }
    }
    connector.put(collection, key, row)
}

/// Trace or span rows the connector ordered by `_sequence`, with those of one time ordered by the
/// logger and its write number.
fn in_write_order(mut rows: Vec<Value>) -> Vec<Value> {
    let place = |row: &Value| {
        (
            row.get("_sequence").and_then(Value::as_f64),
            row.get("_writer")
                .and_then(Value::as_str)
                .map(str::to_owned),
            row.get("_write_number").and_then(Value::as_u64),
        )
    };
    rows.sort_by(|a, b| {
        place(a)
            .partial_cmp(&place(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

/// The `_sequence` of a message a checkpoint completed is the bits of its time, which are all above
/// this; the numbers counted for messages saved one by one are all below it.
const MESSAGE_NUMBERS: u64 = 1 << 52;

/// How many sessions' next message numbers a logger remembers.
const REMEMBERED_SESSIONS: usize = 1024;

/// The highest number of a session's messages saved one by one (0 when it has none), and whether
/// one of them is the row of `write`.
fn stored_messages(
    connector: &dyn StorageConnector,
    session_id: &str,
    write: &str,
) -> Result<(u64, bool), String> {
    let rows = query(
        connector,
        "session_messages",
        &[("session_id", json!(session_id))],
        None,
        false,
        None,
    )?;
    let last = rows
        .iter()
        .filter_map(|row| row.get("_sequence").and_then(Value::as_u64))
        .filter(|number| *number < MESSAGE_NUMBERS)
        .max()
        .unwrap_or(0);
    let written = rows
        .iter()
        .any(|row| row.get("_write").and_then(Value::as_str) == Some(write));
    Ok((last, written))
}

/// Insert a session message under the number after the last stored one. The key is taken only if it
/// is free, so two writers of one session never share it. `write` names this write: the row of an
/// earlier attempt that was applied although it failed is not written a second time.
fn insert_session_message(
    connector: &dyn StorageConnector,
    writer: &ConnectorWriter,
    session_id: &str,
    write: &str,
    row: impl Fn(u64) -> Value,
) -> Result<(), String> {
    let cached = writer.next_message.lock().get(session_id).copied();
    let mut number = match cached {
        Some(number) => number,
        None => {
            // A completed checkpoint whose messages were not written yet comes before this one.
            if connector.keeps_save_order() {
                materialize_session_checkpoint_messages(connector, session_id)?;
            }
            let (last, written) = stored_messages(connector, session_id, write)?;
            if written {
                return Ok(());
            }
            last + 1
        }
    };
    // Each turn takes a higher number: a writer that loses this often is not going to get one.
    for _ in 0..1000 {
        let key = format!("{session_id}:{number:020}");
        let mut record = row(number);
        record["_write"] = json!(write);
        let inserted = connector.put_if("session_messages", &key, record, None);
        if !matches!(inserted, Ok(true)) {
            let stored = connector.get("session_messages", &key);
            let ours = matches!(&stored, Ok(Some(stored))
                if stored.get("_write").and_then(Value::as_str) == Some(write));
            if !ours {
                inserted?;
                if stored?.is_none() {
                    return Err(format!(
                        "storage connector refused the free session message key '{key}'"
                    ));
                }
                // Another writer has it: go on after the last stored one.
                number = (number + 1).max(stored_messages(connector, session_id, write)?.0 + 1);
                continue;
            }
        }
        let mut remembered = writer.next_message.lock();
        if remembered.len() >= REMEMBERED_SESSIONS && !remembered.contains_key(session_id) {
            remembered.clear();
        }
        remembered.insert(session_id.to_string(), number + 1);
        return Ok(());
    }
    Err(format!(
        "no free session message key for session '{session_id}' after 1000 attempts"
    ))
}

pub(super) fn apply_op(
    connector: &dyn StorageConnector,
    writer: &ConnectorWriter,
    seq: u64,
    op: &LogOperation,
) -> Result<(), String> {
    match op {
        LogOperation::StartTrace {
            trace_id,
            agent_name,
            input_prompt,
            start_time,
        } => put_row(
            connector,
            writer,
            seq,
            "traces",
            trace_id,
            json!({
                "trace_id":trace_id,"agent_name":agent_name,"input_prompt":input_prompt,
                "start_time":start_time,"end_time":null,"status":"RUNNING"
            }),
        ),
        LogOperation::FinishTrace {
            trace_id,
            end_time,
            status,
        } => {
            if let Some(mut row) = connector.get("traces", trace_id)? {
                row["end_time"] = json!(end_time);
                row["status"] = json!(status);
                connector.put("traces", trace_id, row)?;
            }
            Ok(())
        }
        LogOperation::SaveStepSnapshot { record, created_at } => connector.put(
            "step_snapshots",
            &record.snapshot_id,
            json!({
                "snapshot_id":record.snapshot_id,"workflow_id":record.workflow_id,
                "step_name":record.step_name,"step_key":record.step_key,"status":record.status,
                "input_payload":record.input_json,"output_payload":record.output_json,
                "error":record.error,"duration_ms":record.duration_ms,"created_at":created_at,
                "_sequence":writer.started.saturating_add(seq)
            }),
        ),
        LogOperation::SaveSessionMessage {
            session_id,
            role,
            content,
            tool_calls_json,
            tool_call_id,
            name,
            created_at,
        } => {
            let message = RunnerSessionMessage {
                role: role.clone(),
                content: content.clone(),
                tool_calls_json: tool_calls_json.clone(),
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
            };
            insert_session_message(
                connector,
                writer,
                session_id,
                &format!("{}:{seq}", writer.id),
                |number| message_row(session_id, &message, *created_at, number),
            )
        }
        LogOperation::LogSpan {
            span_id,
            trace_id,
            name,
            entity_type,
            parent_id,
            output_json,
            duration_ms,
        } => put_row(
            connector,
            writer,
            seq,
            "spans",
            span_id,
            json!({
                "span_id":span_id,"trace_id":trace_id,"parent_id":parent_id,"name":name,
                "entity_type":entity_type,"output":output_json,"output_json":output_json,
                "duration_ms":duration_ms
            }),
        ),
        LogOperation::PersistIntent { intent } => {
            let mut record = serde_json::to_value(intent).map_err(|error| error.to_string())?;
            record["revision"] = json!(1);
            if written_before(
                connector,
                &intent.idempotency_key,
                &intent.intent_id,
                &record,
            )? {
                return Ok(());
            }
            persist_indexed_intent(
                connector,
                &intent.idempotency_key,
                &intent.intent_id,
                record,
            )
        }
        LogOperation::UpdateIntentStatus {
            intent_id,
            status,
            result_json,
            error_message,
            updated_at,
        } => {
            // A heartbeat renewing a claim moves the revision too; write over its renewal.
            let mut attempts = 0;
            loop {
                let mut record = connector
                    .get("side_effect_intents", intent_id)?
                    .ok_or_else(|| format!("side-effect intent '{intent_id}' does not exist"))?;
                let claimed = record.get("lease_owner").is_some();
                let revision = record.get("revision").and_then(Value::as_u64).unwrap_or(1);
                record["status"] =
                    serde_json::to_value(status).map_err(|error| error.to_string())?;
                // As in SQLite, an update that brings no result or error keeps the stored one.
                if let Some(result_json) = result_json {
                    record["result_json"] = json!(result_json);
                }
                if let Some(error_message) = error_message {
                    record["error_message"] = json!(error_message);
                }
                record["updated_at"] = json!(updated_at);
                record["revision"] = json!(next_revision(revision)?);
                if connector.put_if("side_effect_intents", intent_id, record, Some(revision))? {
                    break;
                }
                attempts += 1;
                if !claimed || attempts == 16 {
                    return Err(format!(
                        "side-effect intent revision conflict for '{intent_id}'"
                    ));
                }
            }
            Ok(())
        }
    }
}

pub(super) fn intent_from_value(row: Value) -> Result<SideEffectIntent, String> {
    let string_field = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("side-effect intent is missing '{key}'"))
    };
    let enum_string = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("side-effect intent is missing '{key}'"))
    };
    Ok(SideEffectIntent {
        intent_id: string_field("intent_id")?,
        step_id: string_field("step_id")?,
        idempotency_key: string_field("idempotency_key")?,
        tool_name: string_field("tool_name")?,
        arguments_json: string_field("arguments_json")?,
        capability_tier: parse_tier(enum_string("capability_tier")?),
        status: parse_intent_status(enum_string("status")?),
        created_at: row
            .get("created_at")
            .and_then(Value::as_f64)
            .ok_or("side-effect intent has invalid created_at")?,
        updated_at: row
            .get("updated_at")
            .and_then(Value::as_f64)
            .ok_or("side-effect intent has invalid updated_at")?,
        result_json: row
            .get("result_json")
            .and_then(Value::as_str)
            .map(str::to_owned),
        error_message: row
            .get("error_message")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn parse_tier(value: &str) -> CapabilityTier {
    match value {
        "stable_idempotency" => CapabilityTier::StableIdempotency,
        "status_lookup" => CapabilityTier::StatusLookup,
        _ => CapabilityTier::Neither,
    }
}

fn parse_intent_status(value: &str) -> SideEffectStatus {
    match value {
        "pending_intent" => SideEffectStatus::PendingIntent,
        "committed_intent" => SideEffectStatus::CommittedIntent,
        "executed" => SideEffectStatus::Executed,
        "completed" => SideEffectStatus::Completed,
        "failed" => SideEffectStatus::Failed,
        _ => SideEffectStatus::ManualReconciliationRequired,
    }
}

/// What `tool_calls_json` of a session-message row holds since 0.2.1. 0.2.0 knows neither `parts` nor
/// `tool_calls` and would load the message without its text; it does parse this member, so it stops with
/// an error instead.
const UNREADABLE_BY_0_2_0: &str = "this message needs ish 0.2.1 or later";

/// The stored row of a session message.
pub(super) fn message_row(
    session_id: &str,
    message: &RunnerSessionMessage,
    created_at: f64,
    sequence: u64,
) -> Value {
    json!({
        "session_id": session_id, "role": message.role, "parts": message.content,
        "tool_calls": message.tool_calls_json, "tool_calls_json": UNREADABLE_BY_0_2_0,
        "tool_call_id": message.tool_call_id, "name": message.name, "created_at": created_at,
        "_sequence": sequence
    })
}

/// The session message a stored row holds. A row written by 0.2.0 has its text in `content`, which loads
/// as one text part (none when it had no text), and its tool calls in `tool_calls_json`.
pub(super) fn stored_message(row: &Value) -> Result<SessionMessageRow, String> {
    let text = |member: &str| row.get(member).and_then(Value::as_str).map(str::to_owned);
    let (parts, tool_calls) = match row.get("parts") {
        Some(parts) => (
            serde_json::from_value(parts.clone())
                .map_err(|error| format!("stored session message parts are invalid: {error}"))?,
            text("tool_calls"),
        ),
        None => (
            text("content")
                .map(ish_data_plane::types::MessagePart::text)
                .into_iter()
                .collect(),
            text("tool_calls_json"),
        ),
    };
    Ok((
        text("role").unwrap_or_default(),
        parts,
        tool_calls,
        text("tool_call_id"),
        text("name"),
    ))
}

pub(super) fn session_messages(
    connector: &dyn StorageConnector,
    session_id: &str,
) -> Result<Vec<SessionMessageRow>, String> {
    let mut records = query(
        connector,
        "session_messages",
        &[("session_id", json!(session_id))],
        None,
        false,
        None,
    )?;
    let checkpoints = query(
        connector,
        "runner_checkpoints",
        &[("completion_session_id", json!(session_id))],
        None,
        false,
        None,
    )?;
    for checkpoint in checkpoints {
        if let Some(messages) = checkpoint
            .get("completion_messages")
            .and_then(Value::as_array)
        {
            for message in messages {
                if !records.contains(message) {
                    records.push(message.clone());
                }
            }
        }
    }
    if !connector.keeps_save_order() {
        records.sort_by(|a, b| {
            a.get("created_at")
                .and_then(Value::as_f64)
                .partial_cmp(&b.get("created_at").and_then(Value::as_f64))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    a.get("_sequence")
                        .and_then(Value::as_u64)
                        .cmp(&b.get("_sequence").and_then(Value::as_u64))
                })
        });
    }
    records.iter().map(stored_message).collect()
}

pub(super) fn list_traces(
    connector: &dyn StorageConnector,
    limit: usize,
) -> Result<Vec<TraceRow>, String> {
    in_write_order(query(
        connector,
        "traces",
        &[],
        Some("_sequence"),
        false,
        Some(limit),
    )?)
    .into_iter()
    .map(|row| {
        Ok((
            string(&row, "trace_id")?,
            string(&row, "agent_name")?,
            row.get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string(),
            row.get("input_prompt")
                .and_then(Value::as_str)
                .map(str::to_owned),
            row.get("start_time").and_then(Value::as_f64),
            row.get("end_time").and_then(Value::as_f64),
        ))
    })
    .collect()
}

pub(super) fn list_spans(
    connector: &dyn StorageConnector,
    trace_id: &str,
) -> Result<Vec<SpanRow>, String> {
    in_write_order(query(
        connector,
        "spans",
        &[("trace_id", json!(trace_id))],
        Some("_sequence"),
        false,
        None,
    )?)
    .into_iter()
    .map(|row| {
        Ok((
            string(&row, "span_id")?,
            string(&row, "trace_id")?,
            row.get("name").and_then(Value::as_str).map(str::to_owned),
            string(&row, "entity_type")?,
            row.get("output_json")
                .and_then(Value::as_str)
                .map(str::to_owned),
            row.get("duration_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        ))
    })
    .collect()
}

pub(super) fn list_spans_with_parents(
    connector: &dyn StorageConnector,
    trace_id: &str,
) -> Result<Vec<SpanWithParentRow>, String> {
    in_write_order(query(
        connector,
        "spans",
        &[("trace_id", json!(trace_id))],
        Some("_sequence"),
        false,
        None,
    )?)
    .into_iter()
    .map(|row| {
        Ok((
            string(&row, "span_id")?,
            string(&row, "trace_id")?,
            row.get("parent_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            string(&row, "name")?,
            string(&row, "entity_type")?,
            row.get("output_json")
                .and_then(Value::as_str)
                .map(str::to_owned),
            row.get("duration_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        ))
    })
    .collect()
}

pub(super) fn list_spans_for_traces(
    connector: &dyn StorageConnector,
    trace_ids: &[String],
) -> Result<Vec<(String, Vec<SpanWithParentRow>)>, String> {
    // One query for each trace: a query for all spans would hold every span ever stored.
    trace_ids
        .iter()
        .map(|trace_id| {
            Ok((
                trace_id.clone(),
                list_spans_with_parents(connector, trace_id)?,
            ))
        })
        .collect()
}

fn string(row: &Value, key: &str) -> Result<String, String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("storage connector record is missing string field '{key}'"))
}

/// The key of a step's claim: the parts with U+001F between them. Inside a part that character and the escape
/// character U+001B have U+001B before them, so different parts never give one key.
pub(super) fn workflow_claim_key(workflow_id: &str, step_name: &str, step_key: &str) -> String {
    let escaped = |part: &str| {
        part.replace('\u{1b}', "\u{1b}\u{1b}")
            .replace('\u{1f}', "\u{1b}\u{1f}")
    };
    [workflow_id, step_name, step_key]
        .map(escaped)
        .join("\u{1f}")
}

pub(super) fn step_snapshot_value(
    record: &StepSnapshotRecord,
    created_at: f64,
    sequence: u64,
) -> Value {
    json!({
        "snapshot_id":record.snapshot_id,"workflow_id":record.workflow_id,"step_name":record.step_name,
        "step_key":record.step_key,"status":record.status,"input_payload":record.input_json,
        "output_payload":record.output_json,"error":record.error,"duration_ms":record.duration_ms,
        "created_at":created_at,"_sequence":sequence
    })
}

pub(super) fn step_snapshot_from_value(row: Value) -> Result<StepSnapshotRecord, String> {
    Ok(StepSnapshotRecord {
        snapshot_id: string(&row, "snapshot_id")?,
        workflow_id: string(&row, "workflow_id")?,
        step_name: string(&row, "step_name")?,
        step_key: row
            .get("step_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: string(&row, "status")?,
        input_json: row
            .get("input_payload")
            .and_then(Value::as_str)
            .map(str::to_owned),
        output_json: row
            .get("output_payload")
            .and_then(Value::as_str)
            .map(str::to_owned),
        error: row.get("error").and_then(Value::as_str).map(str::to_owned),
        duration_ms: row
            .get("duration_ms")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    })
}

pub(super) fn workflow_claim_from_value(
    row: Value,
) -> Result<WorkflowStepClaimRecord, rusqlite::Error> {
    Ok(WorkflowStepClaimRecord {
        workflow_id: string(&row, "workflow_id").map_err(sql_error)?,
        step_name: string(&row, "step_name").map_err(sql_error)?,
        step_key: string(&row, "step_key").map_err(sql_error)?,
        input_json: string(&row, "input_payload").map_err(sql_error)?,
        status: string(&row, "status").map_err(sql_error)?,
        output_json: row
            .get("output_payload")
            .and_then(Value::as_str)
            .map(str::to_owned),
        error: row.get("error").and_then(Value::as_str).map(str::to_owned),
        updated_at: row
            .get("updated_at")
            .and_then(Value::as_f64)
            .ok_or_else(|| sql_error("workflow claim missing updated_at"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        insert_session_message, persist_indexed_intent, query, ConnectorWriter, REMEMBERED_SESSIONS,
    };
    use crate::{InMemoryStorageConnector, StorageConnector};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct FailIntentWrite {
        inner: InMemoryStorageConnector,
        /// `Some(true)` applies the write then returns an error; `Some(false)`
        /// returns an error before applying it.
        fail_once: Mutex<Option<bool>>,
    }

    impl StorageConnector for FailIntentWrite {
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
            let fail = if collection == "side_effect_intents" {
                self.fail_once.lock().unwrap().take()
            } else {
                None
            };
            match fail {
                Some(true) => {
                    let _ = self
                        .inner
                        .put_if(collection, key, record, expected_revision)?;
                    Err("injected post-write failure".into())
                }
                Some(false) => Err("injected pre-write failure".into()),
                None => self
                    .inner
                    .put_if(collection, key, record, expected_revision),
            }
        }

        fn query(
            &self,
            collection: &str,
            filters: &BTreeMap<String, Value>,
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
    fn a_writer_remembers_a_bounded_number_of_sessions_and_asks_the_store_for_the_rest() {
        let connector = InMemoryStorageConnector::new();
        let (one, other) = (ConnectorWriter::default(), ConnectorWriter::default());
        let insert = |writer: &ConnectorWriter, session: &str, write: &str| {
            insert_session_message(
                &connector,
                writer,
                session,
                write,
                |number| json!({"session_id": session, "_sequence": number}),
            )
            .unwrap();
        };
        for session in 0..REMEMBERED_SESSIONS + 5 {
            insert(&one, &format!("s{session}"), &format!("w{session}"));
            assert!(one.next_message.lock().len() <= REMEMBERED_SESSIONS);
        }
        // Forgotten by now, and written by another writer meanwhile: no number twice.
        insert(&other, "s0", "other");
        insert(&one, "s0", "again");
        insert(&other, "s0", "last");
        let mut numbers: Vec<u64> = query(
            &connector,
            "session_messages",
            &[("session_id", json!("s0"))],
            None,
            false,
            None,
        )
        .unwrap()
        .iter()
        .map(|row| row["_sequence"].as_u64().unwrap())
        .collect();
        numbers.sort_unstable();
        assert_eq!(numbers, [1, 2, 3, 4]);
    }

    #[test]
    fn indexed_intent_write_error_cleans_reservation_when_not_committed() {
        let connector = FailIntentWrite {
            inner: InMemoryStorageConnector::new(),
            fail_once: Mutex::new(Some(false)),
        };
        let result = persist_indexed_intent(
            &connector,
            "idempotency-key",
            "intent-1",
            json!({"intent_id":"intent-1","revision":1}),
        );

        assert!(result.unwrap_err().contains("injected pre-write failure"));
        assert_eq!(
            connector
                .get("side_effect_idempotency", "idempotency-key")
                .unwrap(),
            None
        );
        assert_eq!(
            connector.get("side_effect_intents", "intent-1").unwrap(),
            None
        );
    }

    #[test]
    fn indexed_intent_write_error_after_commit_is_verified_as_success() {
        let connector = FailIntentWrite {
            inner: InMemoryStorageConnector::new(),
            fail_once: Mutex::new(Some(true)),
        };
        let record = json!({"intent_id":"intent-1","revision":1});
        persist_indexed_intent(&connector, "idempotency-key", "intent-1", record.clone()).unwrap();

        assert_eq!(
            connector
                .get("side_effect_idempotency", "idempotency-key")
                .unwrap()
                .unwrap()["intent_id"],
            "intent-1"
        );
        assert_eq!(
            connector.get("side_effect_intents", "intent-1").unwrap(),
            Some(record)
        );
    }
}

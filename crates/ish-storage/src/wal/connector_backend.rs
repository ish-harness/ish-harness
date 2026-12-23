//! Record mapping for the host-owned `StorageConnector` backend.
//!
//! Portable policy stays in `SqliteWalLogger`; this module only maps its
//! existing records and ordered log operations to the connector contract.

use super::*;
use crate::connector::StorageConnector;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;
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

pub(super) fn apply_op(
    connector: &dyn StorageConnector,
    seq: u64,
    op: &LogOperation,
) -> Result<(), String> {
    match op {
        LogOperation::StartTrace {
            trace_id,
            agent_name,
            input_prompt,
            start_time,
        } => connector.put(
            "traces",
            trace_id,
            json!({
                "trace_id":trace_id,"agent_name":agent_name,"input_prompt":input_prompt,
                "start_time":start_time,"end_time":null,"status":"RUNNING","_sequence":seq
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
                "_sequence":seq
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
            let key = format!("{seq:020}");
            let message = RunnerSessionMessage {
                role: role.clone(),
                content: content.clone(),
                tool_calls_json: tool_calls_json.clone(),
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
            };
            connector.put(
                "session_messages",
                &key,
                message_row(session_id, &message, *created_at, seq),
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
        } => connector.put(
            "spans",
            span_id,
            json!({
                "span_id":span_id,"trace_id":trace_id,"parent_id":parent_id,"name":name,
                "entity_type":entity_type,"output":output_json,"output_json":output_json,
                "duration_ms":duration_ms,"_sequence":seq
            }),
        ),
        LogOperation::PersistIntent { intent } => {
            let mut record = serde_json::to_value(intent).map_err(|error| error.to_string())?;
            record["revision"] = json!(1);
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
            let mut record = connector
                .get("side_effect_intents", intent_id)?
                .ok_or_else(|| format!("side-effect intent '{intent_id}' does not exist"))?;
            let revision = record.get("revision").and_then(Value::as_u64).unwrap_or(1);
            record["status"] = serde_json::to_value(status).map_err(|error| error.to_string())?;
            record["result_json"] = json!(result_json);
            record["error_message"] = json!(error_message);
            record["updated_at"] = json!(updated_at);
            record["revision"] = json!(next_revision(revision)?);
            if !connector.put_if("side_effect_intents", intent_id, record, Some(revision))? {
                return Err(format!(
                    "side-effect intent revision conflict for '{intent_id}'"
                ));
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
    records.iter().map(stored_message).collect()
}

pub(super) fn list_traces(
    connector: &dyn StorageConnector,
    limit: usize,
) -> Result<Vec<TraceRow>, String> {
    query(
        connector,
        "traces",
        &[],
        Some("_sequence"),
        false,
        Some(limit),
    )?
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
    query(
        connector,
        "spans",
        &[("trace_id", json!(trace_id))],
        Some("_sequence"),
        false,
        None,
    )?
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
    query(
        connector,
        "spans",
        &[("trace_id", json!(trace_id))],
        Some("_sequence"),
        false,
        None,
    )?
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
    let mut grouped = trace_ids
        .iter()
        .cloned()
        .map(|trace_id| (trace_id, Vec::new()))
        .collect::<Vec<_>>();
    let indices = grouped
        .iter()
        .enumerate()
        .map(|(index, (trace_id, _))| (trace_id.clone(), index))
        .collect::<std::collections::HashMap<_, _>>();
    if indices.is_empty() {
        return Ok(grouped);
    }

    for row in query(connector, "spans", &[], Some("_sequence"), false, None)? {
        let Some(trace_id) = row.get("trace_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(&index) = indices.get(trace_id) else {
            continue;
        };
        grouped[index].1.push((
            string(&row, "span_id")?,
            trace_id.to_owned(),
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
        ));
    }
    Ok(grouped)
}

fn string(row: &Value, key: &str) -> Result<String, String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("storage connector record is missing string field '{key}'"))
}

pub(super) fn workflow_claim_key(workflow_id: &str, step_name: &str, step_key: &str) -> String {
    format!("{workflow_id}\u{1f}{step_name}\u{1f}{step_key}")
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
    use super::persist_indexed_intent;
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

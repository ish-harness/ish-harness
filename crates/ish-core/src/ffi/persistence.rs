use super::handles::UniversalHandleRegistry;
use super::next_handle;
use crate::persistence::{
    parse_persistence_usize, OverflowPolicy, SideEffectIntent, SideEffectPreparation,
    SideEffectStatus, SqliteWalLogger, WalMode,
};
use serde_json::{json, Value};
use uuid::Uuid;

fn optional_usize(args: &Value, field: &str, default: usize) -> Result<usize, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => parse_persistence_usize(value.as_u64(), field),
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "persistence.create"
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

    Some((|| match op {
        "persistence.create" => {
            let path = args.get("path").and_then(Value::as_str);
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .map(|mode| match mode {
                    "Memory" => WalMode::Memory,
                    "Tiered" => WalMode::Tiered,
                    _ => WalMode::DiskSync,
                });
            let overflow = match args
                .get("overflow_policy")
                .and_then(Value::as_str)
                .unwrap_or("Reject")
            {
                "ForceFlush" => OverflowPolicy::ForceFlush,
                "Block" => OverflowPolicy::Block,
                _ => OverflowPolicy::Reject,
            };
            let capacity = optional_usize(args, "capacity", 1024)?;
            let logger = SqliteWalLogger::open_with_options(path, mode, capacity, overflow)?;
            let id = next_handle("wal");
            reg.persistence.insert(id.clone(), logger);
            Ok(json!({"handle": id}))
        }
        "persistence.trace.start" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            logger
                .start_trace(
                    args.get("trace_id").and_then(Value::as_str).unwrap_or(""),
                    args.get("agent_name")
                        .and_then(Value::as_str)
                        .unwrap_or("agent"),
                    args.get("input_prompt")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    args.get("start_time")
                        .and_then(Value::as_f64)
                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0),
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"started": true}))
        }
        "persistence.trace.finish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            logger
                .finish_trace(
                    args.get("trace_id").and_then(Value::as_str).unwrap_or(""),
                    args.get("end_time")
                        .and_then(Value::as_f64)
                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0),
                    args.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed"),
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"finished": true}))
        }
        "persistence.trace.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let limit = optional_usize(args, "limit", 100)?;
            let traces = logger.list_traces(limit).map_err(|e| e.to_string())?.into_iter().map(|(trace_id, agent_name, status, input_prompt, start_time, end_time)| json!({"trace_id": trace_id, "agent_name": agent_name, "status": status, "input_prompt": input_prompt, "start_time": start_time, "end_time": end_time})).collect::<Vec<_>>();
            Ok(json!({"traces": traces}))
        }
        "persistence.step.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let workflow_id = args
                .get("workflow_id")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let step_name = args
                .get("step_name")
                .and_then(Value::as_str)
                .unwrap_or("step");
            let step_key = args.get("step_key").and_then(Value::as_str);
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let input = args.get("input").map(Value::to_string);
            let output = args.get("output").map(Value::to_string);
            let error = args.get("error").and_then(Value::as_str);
            let duration = args
                .get("duration_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let created_at = args
                .get("created_at")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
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
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .unwrap_or("");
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
                .ok_or("Invalid persistence handle")?;
            let workflow_id = args
                .get("workflow_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let steps = logger.get_workflow_steps(workflow_id).map_err(|e| e.to_string())?.into_iter().map(|r| json!({"snapshot_id":r.snapshot_id,"workflow_id":r.workflow_id,"step_name":r.step_name,"step_key":r.step_key,"status":r.status,"input":r.input_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"output":r.output_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"error":r.error,"duration_ms":r.duration_ms})).collect::<Vec<_>>();
            let claims = logger.get_workflow_step_claims(workflow_id).map_err(|e| e.to_string())?.into_iter().map(|r| json!({"workflow_id":r.workflow_id,"step_name":r.step_name,"step_key":r.step_key,"status":r.status,"input":serde_json::from_str::<Value>(&r.input_json).ok(),"output":r.output_json.and_then(|s| serde_json::from_str::<Value>(&s).ok()),"error":r.error,"updated_at":r.updated_at})).collect::<Vec<_>>();
            Ok(json!({"steps": steps, "execution_claims": claims}))
        }
        "persistence.workflow.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let limit = optional_usize(args, "limit", 100)?;
            let workflows = logger.list_workflows(limit).map_err(|e| e.to_string())?.into_iter().map(|(workflow_id, step_count)| json!({"workflow_id": workflow_id, "step_count": step_count})).collect::<Vec<_>>();
            Ok(json!({"workflows": workflows}))
        }
        "persistence.span.log" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let output = args.get("output").map(Value::to_string);
            logger
                .log_span_with_parent(
                    args.get("span_id").and_then(Value::as_str).unwrap_or(""),
                    args.get("trace_id").and_then(Value::as_str).unwrap_or(""),
                    args.get("name").and_then(Value::as_str).unwrap_or(""),
                    args.get("entity_type")
                        .and_then(Value::as_str)
                        .unwrap_or("tool"),
                    args.get("parent_span_id").and_then(Value::as_str),
                    output.as_deref(),
                    args.get("duration_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"logged": true}))
        }
        "persistence.span.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let trace_id = args.get("trace_id").and_then(Value::as_str).unwrap_or("");
            let spans = logger
                .list_spans_with_parents(trace_id)
                .map_err(|error| error.to_string())?;
            Ok(
                json!({"spans": spans.into_iter().map(|(span_id, trace_id, parent_span_id, name, entity_type, output_json, duration_ms)| json!({"span_id":span_id,"trace_id":trace_id,"parent_span_id":parent_span_id,"name":name,"entity_type":entity_type,"output_json":output_json,"duration_ms":duration_ms})).collect::<Vec<_>>()}),
            )
        }
        "persistence.session.save_message" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let content = args.get("content").and_then(Value::as_str);
            let calls = args.get("tool_calls").map(Value::to_string);
            logger
                .save_session_message(
                    args.get("session_id").and_then(Value::as_str).unwrap_or(""),
                    args.get("role").and_then(Value::as_str).unwrap_or("user"),
                    content,
                    calls.as_deref(),
                    args.get("tool_call_id").and_then(Value::as_str),
                    args.get("name").and_then(Value::as_str),
                    args.get("created_at")
                        .and_then(Value::as_f64)
                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0),
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"saved": true}))
        }
        "persistence.session.get_messages" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let session_id = args.get("session_id").and_then(Value::as_str).unwrap_or("");
            let messages = logger.get_session_messages(session_id).map_err(|e| e.to_string())?.into_iter().map(|(role, content, calls, tool_call_id, name)| json!({"role": role, "content": content, "tool_calls": calls.and_then(|s| serde_json::from_str::<Value>(&s).ok()), "tool_call_id": tool_call_id, "name": name})).collect::<Vec<_>>();
            Ok(json!({"messages": messages}))
        }
        "persistence.flush" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            Ok(json!({"flushed": logger.flush().map_err(|e| e.to_string())?}))
        }
        "persistence.await_durable_ack" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let seq = args
                .get("seq")
                .and_then(Value::as_u64)
                .ok_or("seq must be a non-negative integer")?;
            let timeout_ms = args.get("timeout_ms").and_then(Value::as_f64);
            let timeout = match timeout_ms {
                Some(ms) if !ms.is_finite() || ms < 0.0 => {
                    return Err("timeout_ms must be finite and non-negative".into())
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
                .ok_or("Invalid persistence handle")?;
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("diagnostics");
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
                        args.get(key)
                            .and_then(Value::as_str)
                            .ok_or_else(|| format!("{key} must be a string"))
                    };
                    let timestamp = match args.get("timestamp") {
                        None | Some(Value::Null) => {
                            chrono::Utc::now().timestamp_millis() as f64 / 1000.0
                        }
                        Some(value) => value
                            .as_f64()
                            .filter(|v| v.is_finite())
                            .ok_or("timestamp must be finite")?,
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
                    let elapsed = args
                        .get("elapsed_ms")
                        .and_then(Value::as_f64)
                        .ok_or("elapsed_ms must be a finite non-negative number")?;
                    logger.record_commit_latency(elapsed)?;
                    Ok(json!({"recorded":true}))
                }
                "latency_percentiles" => Ok(logger.commit_latency_percentiles()),
                _ => Err(format!(
                    "Unsupported persistence telemetry action '{action}'"
                )),
            }
        }
        "persistence.ring_buffer_stats" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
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
                .ok_or("Invalid persistence handle")?;
            let intent_value = args
                .get("intent")
                .cloned()
                .ok_or("persistence.intent.claim_irreversible requires intent")?;
            let intent: SideEffectIntent = serde_json::from_value(intent_value)
                .map_err(|e| format!("Invalid side-effect intent: {e}"))?;
            let completed_result = logger
                .claim_irreversible_intent(&intent)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "claimed": completed_result.is_none(),
                "completed_result_json": completed_result,
            }))
        }
        "persistence.intent.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let intent_value = args
                .get("intent")
                .cloned()
                .ok_or("persistence.intent.save requires intent")?;
            let intent: SideEffectIntent = serde_json::from_value(intent_value)
                .map_err(|e| format!("Invalid side-effect intent: {e}"))?;
            let sequence = logger.persist_intent(&intent).map_err(|e| e.to_string())?;
            Ok(json!({"sequence": sequence}))
        }
        "persistence.intent.get" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let id = args.get("intent_id").and_then(Value::as_str).unwrap_or("");
            let intent = logger.get_intent(id).map_err(|e| e.to_string())?;
            Ok(json!({"intent": intent}))
        }
        "persistence.intent.get_by_key" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let key = args
                .get("idempotency_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let intent = logger
                .get_intent_by_idempotency_key(key)
                .map_err(|e| e.to_string())?;
            Ok(json!({"intent": intent}))
        }
        "persistence.intent.update" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let id = args.get("intent_id").and_then(Value::as_str).unwrap_or("");
            let status = match args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("ManualReconciliationRequired")
            {
                "PendingIntent" => SideEffectStatus::PendingIntent,
                "CommittedIntent" => SideEffectStatus::CommittedIntent,
                "Executed" => SideEffectStatus::Executed,
                "Completed" => SideEffectStatus::Completed,
                "Failed" => SideEffectStatus::Failed,
                _ => SideEffectStatus::ManualReconciliationRequired,
            };
            let result = args
                .get("result_json")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| args.get("result").map(Value::to_string));
            let error = args.get("error").and_then(Value::as_str);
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
                .ok_or("Invalid persistence handle")?;
            let intent: SideEffectIntent = serde_json::from_value(
                args.get("intent")
                    .cloned()
                    .ok_or("persistence.side_effect.prepare requires intent")?,
            )
            .map_err(|error| format!("Invalid side-effect intent: {error}"))?;
            let prepared = logger
                .prepare_transactional_side_effect(&intent)
                .map_err(|error| error.to_string())?;
            serde_json::to_value(prepared).map_err(|error| error.to_string())
        }
        "persistence.side_effect.resolve_status" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let intent_id = args.get("intent_id").and_then(Value::as_str).unwrap_or("");
            let lookup = match args.get("error").and_then(Value::as_str) {
                Some(error) => Err(error.to_string()),
                None => Ok(args
                    .get("result_json")
                    .and_then(Value::as_str)
                    .map(str::to_owned)),
            };
            let resolved: SideEffectPreparation = logger
                .resolve_side_effect_status_lookup(intent_id, lookup)
                .map_err(|error| error.to_string())?;
            serde_json::to_value(resolved).map_err(|error| error.to_string())
        }
        "persistence.side_effect.finish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let intent_id = args.get("intent_id").and_then(Value::as_str).unwrap_or("");
            let result = match (
                args.get("result_json").and_then(Value::as_str),
                args.get("error").and_then(Value::as_str),
            ) {
                (Some(result), None) => Ok(result),
                (None, Some(error)) => Err(error),
                _ => return Err("provide exactly one of result_json or error".into()),
            };
            logger
                .finish_transactional_side_effect(intent_id, result)
                .map_err(|error| error.to_string())?;
            Ok(json!({"finished": true}))
        }
        _ => unreachable!("persistence dispatch guard and match must stay in sync"),
    })())
}

#[cfg(test)]
mod tests {
    use super::super::ish_invoke_json;
    use serde_json::{json, Value};

    #[test]
    fn persistence_dispatch_creates_and_uses_memory_logger() {
        let created: Value = serde_json::from_str(&ish_invoke_json(
            "persistence.create",
            r#"{"mode":"Memory"}"#,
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

        let default_create = invoke("persistence.create", json!({"mode":"Memory"}));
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

        let zero_create = invoke("persistence.create", json!({"mode":"Memory", "capacity":0}));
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
                json!({"mode":"Memory", "capacity":capacity}),
            );
            assert_eq!(invalid["ok"], false, "{invalid}");
            assert_eq!(
                invalid["error"],
                "capacity must be a non-negative integer in range"
            );
        }

        let logger = invoke("persistence.create", json!({"mode":"Memory", "capacity":8}));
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
            &json!({"path":path,"mode":"DiskSync"}).to_string(),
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

        let handle = invoke("persistence.create", json!({"mode":"Memory"}))["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let intent = |id: &str, key: &str, tier: &str| {
            json!({
                "intent_id": id,
                "step_id": "step-1",
                "idempotency_key": key,
                "tool_name": "charge",
                "arguments_json": "{\"amount\":3}",
                "capability_tier": tier,
                "status": "PendingIntent",
                "created_at": 1.0,
                "updated_at": 1.0
            })
        };

        let status_intent = intent("status-intent", "status-key", "StatusLookup");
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
                json!({"handle":handle,"intent":intent("retry","status-key","StatusLookup")})
            )["action"],
            "lookup"
        );
        let resolved = invoke(
            "persistence.side_effect.resolve_status",
            json!({"handle":handle,"intent_id":"status-intent","result_json":"\"settled\""}),
        );
        assert_eq!(resolved["action"], "completed");
        assert_eq!(resolved["result_json"], "\"settled\"");
        assert_eq!(
            invoke(
                "persistence.side_effect.prepare",
                json!({"handle":handle,"intent":intent("retry-again","status-key","StatusLookup")})
            )["action"],
            "completed"
        );

        let stable_intent = intent("stable-intent", "stable-key", "StableIdempotency");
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
                json!({"handle":handle,"intent":intent("stable-retry","stable-key","StableIdempotency")})
            )["action"],
            "execute"
        );
        let conflicting_intent = intent("conflicting-retry", "stable-key", "StableIdempotency");
        let mut conflicting_intent = conflicting_intent;
        conflicting_intent["arguments_json"] = json!("{\"amount\":99}");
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

use super::handles::UniversalHandleRegistry;
use crate::workflows::StepFn;
use async_trait::async_trait;
use serde_json::{json, Value};

struct JsonOperationStep {
    operation: String,
    base_payload: Value,
}

#[async_trait]
impl StepFn for JsonOperationStep {
    async fn execute(&self, input: Value) -> Result<Value, String> {
        // The step's input and the step's own members make the payload: neither is dropped unread.
        let object = |value: &Value, at: &str| match value {
            Value::Null => Ok(serde_json::Map::new()),
            Value::Object(members) => Ok(members.clone()),
            _ => Err(super::invalid_type(format!("{at} must be an object"))),
        };
        let mut payload = object(&input, "input")?;
        payload.extend(object(&self.base_payload, "base_payload")?);
        let response: Value = serde_json::from_str(&super::ish_invoke_json(
            &self.operation,
            &Value::Object(payload).to_string(),
        ))
        .map_err(|e| format!("Invalid workflow operation response: {e}"))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(response.get("data").cloned().unwrap_or(Value::Null))
        } else {
            Err(response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Core workflow operation failed")
                .to_string())
        }
    }
}

/// An approval or rejection of a snapshot the store does not have is a wrong `snapshot_id`.
fn require_step_snapshot(
    logger: &crate::persistence::SqliteWalLogger,
    snapshot_id: &str,
) -> Result<(), String> {
    if let Ok(None) = logger.get_step_snapshot(snapshot_id) {
        return Err(crate::ffi::invalid_argument(format!(
            "Workflow approval snapshot '{snapshot_id}' was not found"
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
        "workflow.step_key"
            | "workflow.positions.create"
            | "workflow.positions.next"
            | "workflow.step_decision"
            | "workflow.retry_policy"
            | "workflow.approve"
            | "workflow.reject"
            | "workflow.reconcile_claim"
            | "workflow.callback_step.prepare"
            | "workflow.callback_step.finish"
            | "workflow.graph.validate"
            | "workflow.run_step"
    ) {
        return None;
    }

    Some((|| match op {
        "workflow.positions.create" => {
            let handle = format!("workflow_positions_{}", uuid::Uuid::new_v4().simple());
            reg.workflow_positions
                .insert(handle.clone(), Default::default());
            Ok(json!({"handle": handle}))
        }
        "workflow.positions.next" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            // An absent step_name is the same as null: the step has no name.
            let step_name = match args.get("step_name") {
                Some(Value::String(name)) => Some(name.as_str()),
                None | Some(Value::Null) => None,
                _ => {
                    return Err(crate::ffi::invalid_argument(
                        "workflow.positions.next requires a string or null step_name",
                    ))
                }
            };
            let mut positions = reg
                .workflow_positions
                .get_mut(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid workflow positions handle"))?;
            Ok(json!({"position": positions.next_position(step_name)}))
        }
        "workflow.step_key" => {
            let name = args.get("step_name").and_then(Value::as_str).unwrap_or("");
            let position =
                super::overrides::nonnegative_u64(args, "position")?.unwrap_or(0) as usize;
            let input = args.get("input").cloned().unwrap_or(Value::Null);
            Ok(
                json!({"step_key": crate::workflows::step_replay_key(name, position, &input.to_string())?}),
            )
        }
        "workflow.graph.validate" => {
            // The graph being built (`workflow.graph.create`), validated as Rust builds it.
            let graph_value = super::workflow_graph::graph_from_handle(
                reg,
                args,
                "workflow.graph.validate",
                "handle",
            )?;
            let (node_count, max_steps) =
                crate::workflows::Workflow::validate_spec_json(&graph_value.to_string())
                    .map_err(super::invalid_argument)?;
            if let Some(registered) = args.get("registered_handlers") {
                refuse_unregistered_step_handlers(&graph_value, registered)?;
            }
            Ok(json!({"valid": true, "node_count": node_count, "max_steps": max_steps}))
        }
        "workflow.step_decision" => {
            let status = args.get("status").and_then(Value::as_str);
            let current_input = args.get("input").cloned().unwrap_or(Value::Null);
            let decision = crate::workflows::decide_step(
                status,
                args.get("stored_input"),
                args.get("stored_output"),
                &current_input,
                args.get("requires_approval")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            );
            serde_json::to_value(decision).map_err(|error| error.to_string())
        }
        "workflow.retry_policy" => {
            let retries = super::overrides::nonnegative_u64(args, "retries")?
                .unwrap_or(0)
                .min(20) as usize;
            let policy = crate::workflows::RetryPolicy::new(
                retries,
                args.get("backoff_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.5),
                args.get("backoff_factor")
                    .and_then(Value::as_f64)
                    .unwrap_or(2.0),
            );
            Ok(json!({
                "max_attempts": policy.max_attempts(),
                "delay_after_failure": args
                    .get("failed_attempt")
                    .and_then(Value::as_u64)
                    .and_then(|attempt| policy.delay_after_failure(attempt as usize)),
            }))
        }
        "workflow.approve" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            require_step_snapshot(&logger, snapshot_id)?;
            crate::workflows::approve_durable_step(&logger, snapshot_id)?;
            Ok(json!({"approved": true}))
        }
        "workflow.reject" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let feedback = args.get("feedback").and_then(Value::as_str);
            require_step_snapshot(&logger, snapshot_id)?;
            crate::workflows::reject_durable_step(&logger, snapshot_id, feedback)?;
            Ok(json!({"rejected": true}))
        }
        "workflow.reconcile_claim" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let workflow_id = args
                .get("workflow_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("workflow.reconcile_claim requires workflow_id")
                })?;
            let step_name = args
                .get("step_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("workflow.reconcile_claim requires step_name")
                })?;
            let step_key = args
                .get("step_key")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("workflow.reconcile_claim requires step_key")
                })?;
            let resolution = args
                .get("resolution")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("workflow.reconcile_claim requires resolution")
                })?;
            let output = args.get("output").cloned();
            let flag = |member| args.get(member).and_then(Value::as_bool).unwrap_or(false);
            crate::workflows::check_claim_resolution(
                resolution,
                output.as_ref(),
                flag("process_stopped"),
                flag("safe_to_retry"),
            )
            .map_err(crate::ffi::invalid_argument)?;
            let snapshot_id = crate::workflows::reconcile_workflow_step_claim(
                &logger,
                workflow_id,
                step_name,
                step_key,
                resolution,
                output,
                args.get("process_stopped")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                args.get("safe_to_retry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )?;
            Ok(json!({"resolved": true, "resolution": resolution, "snapshot_id": snapshot_id}))
        }
        "workflow.callback_step.prepare" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let store: std::sync::Arc<dyn crate::workflows::DurableStepStore> = if let Some(store) =
                reg.workflow_stores.get(handle)
            {
                store.clone()
            } else {
                std::sync::Arc::new(
                    reg.persistence
                        .get(handle)
                        .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                        .clone(),
                )
            };
            let workflow_id = args
                .get("workflow_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "workflow.callback_step.prepare requires workflow_id",
                    )
                })?;
            let step_name = args
                .get("step_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "workflow.callback_step.prepare requires step_name",
                    )
                })?;
            let step_key = args
                .get("step_key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| super::invalid_argument("step_key is required"))?;
            let input = args.get("input").cloned().unwrap_or(Value::Null);
            let preparation = crate::workflows::prepare_durable_step_with_store(
                store.as_ref(),
                workflow_id,
                step_name,
                step_key,
                input,
                args.get("requires_approval")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )?;
            serde_json::to_value(preparation).map_err(|error| error.to_string())
        }
        "workflow.callback_step.finish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let store: std::sync::Arc<dyn crate::workflows::DurableStepStore> = if let Some(store) =
                reg.workflow_stores.get(handle)
            {
                store.clone()
            } else {
                std::sync::Arc::new(
                    reg.persistence
                        .get(handle)
                        .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                        .clone(),
                )
            };
            let workflow_id = args
                .get("workflow_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "workflow.callback_step.finish requires workflow_id",
                    )
                })?;
            let step_name = args
                .get("step_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("workflow.callback_step.finish requires step_name")
                })?;
            let step_key = args
                .get("step_key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| super::invalid_argument("step_key is required"))?;
            let input = args.get("input").cloned().unwrap_or(Value::Null);
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if !duration_ms.is_finite() || duration_ms < 0.0 {
                return Err(crate::ffi::invalid_argument(
                    "workflow step duration_ms must be finite and non-negative",
                ));
            }
            let result = match args.get("status").and_then(Value::as_str) {
                Some("completed") => Ok(args.get("output").cloned().unwrap_or(Value::Null)),
                Some("failed") => Err(args
                    .get("error")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "workflow.callback_step.finish requires error for failed status",
                        )
                    })?
                    .to_string()),
                _ => {
                    return Err(super::invalid_argument(
                        "workflow.callback_step.finish status must be completed or failed",
                    ))
                }
            };
            let outcome = crate::workflows::finish_durable_step_with_store(
                store.as_ref(),
                workflow_id,
                step_name,
                step_key,
                &input,
                result,
                duration_ms,
            )?;
            serde_json::to_value(outcome).map_err(|error| error.to_string())
        }
        "workflow.run_step" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                .clone();
            let operation = args
                .get("operation")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("workflow.run_step requires operation")
                })?
                .to_owned();
            if matches!(operation.as_str(), "agent.run" | "workflow.run_step") {
                return Err(crate::ffi::invalid_argument(
                    "Workflow step cannot recursively invoke agent.run or workflow.run_step",
                ));
            }
            let input = args.get("input").cloned().unwrap_or(Value::Null);
            let step_name = args
                .get("step_name")
                .and_then(Value::as_str)
                .unwrap_or("step")
                .to_owned();
            let workflow_id = args
                .get("workflow_id")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_owned();
            let position =
                super::overrides::nonnegative_u64(args, "position")?.unwrap_or(0) as usize;
            let step_key = match args.get("step_key").and_then(Value::as_str) {
                Some(key) => key.to_string(),
                None => {
                    crate::workflows::step_replay_key(&step_name, position, &input.to_string())?
                }
            };
            let handler = JsonOperationStep {
                operation: operation.to_string(),
                base_payload: args
                    .get("base_payload")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            };
            let retries = super::overrides::nonnegative_u64(args, "retries")?
                .unwrap_or(0)
                .min(20) as usize;
            let backoff_seconds = args
                .get("backoff_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.5);
            let backoff_factor = args
                .get("backoff_factor")
                .and_then(Value::as_f64)
                .unwrap_or(2.0);
            let requires_approval = args
                .get("requires_approval")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            super::ensure_outside_tokio_runtime()?;
            let outcome = super::run_on_shared_ffi_runtime_no_enter(async move {
                crate::workflows::run_durable_step(
                    &logger,
                    &workflow_id,
                    &step_name,
                    &step_key,
                    input,
                    requires_approval,
                    retries,
                    backoff_seconds,
                    backoff_factor,
                    &handler,
                )
                .await
            })??;
            serde_json::to_value(outcome).map_err(|e| e.to_string())
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

/// The "no callback registered" refusal of a workflow graph run: every step handler must be one
/// of `registered` (the handler names the host can service). One rule for every SDK, raised
/// before any step runs (`workflow.graph.validate` and the graph run entry point).
pub(crate) fn refuse_unregistered_step_handlers(
    graph: &Value,
    registered: &Value,
) -> Result<(), String> {
    let registered = registered
        .as_array()
        .ok_or_else(|| crate::ffi::invalid_type("registered_handlers must be an array of strings"))?
        .iter()
        .map(|name| {
            name.as_str().ok_or_else(|| {
                crate::ffi::invalid_type("registered_handlers must be an array of strings")
            })
        })
        .collect::<Result<std::collections::HashSet<&str>, _>>()?;
    for node in graph["nodes"].as_array().into_iter().flatten() {
        let handler = node["handler"].as_str().unwrap_or("");
        if !registered.contains(handler) {
            return Err(format!(
                "no callback registered for workflow step '{handler}'"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod graph_validation_tests {
    use super::dispatch;
    use crate::ffi::handles::UniversalHandleRegistry;
    use serde_json::json;

    #[test]
    fn graph_validation_operation_uses_the_shared_rust_validator() {
        let registry = UniversalHandleRegistry::default();
        let call = |op: &str, args: serde_json::Value| {
            crate::ffi::workflow_graph::dispatch(op, &args, &registry)
                .or_else(|| dispatch(op, &args, &registry))
                .unwrap()
        };
        let handle = call("workflow.graph.create", json!({"entry": "start"})).unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        call(
            "workflow.graph.add_node",
            json!({"handle": handle, "name": "start", "handler": "start"}),
        )
        .unwrap();
        call(
            "workflow.graph.add_edge",
            json!({"handle": handle, "source": "start", "target": "END"}),
        )
        .unwrap();
        let valid = call("workflow.graph.validate", json!({"handle": handle})).unwrap();
        assert_eq!(valid, json!({"valid":true,"node_count":1,"max_steps":50}));

        // A graph beside the handle, or instead of it, is refused: Rust builds the graph from the handle.
        let both = call(
            "workflow.graph.validate",
            json!({"handle": handle, "graph": {"entry": "start"}}),
        )
        .unwrap_err();
        assert!(both.contains("takes the graph handle"), "{both}");
        let only_graph = call(
            "workflow.graph.validate",
            json!({"graph": {"entry": "start"}}),
        )
        .unwrap_err();
        assert!(
            only_graph.contains("takes the graph handle"),
            "{only_graph}"
        );

        let missing = call("workflow.graph.create", json!({"entry": "missing"})).unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let invalid = call("workflow.graph.validate", json!({"handle": missing})).unwrap_err();
        assert!(
            invalid.contains("entry node 'missing' does not exist"),
            "{invalid}"
        );
    }

    #[test]
    fn callback_step_prepare_and_finish_reject_an_empty_step_key() {
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "wal_empty_key".into(),
            crate::persistence::SqliteWalLogger::from_connector(
                std::sync::Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        for op in [
            "workflow.callback_step.prepare",
            "workflow.callback_step.finish",
        ] {
            for key in [json!(""), json!(null)] {
                let error = dispatch(
                    op,
                    &json!({"handle":"wal_empty_key","workflow_id":"w","step_name":"s","step_key":key,
                            "status":"completed"}),
                    &registry,
                )
                .unwrap()
                .unwrap_err();
                assert_eq!(
                    error,
                    crate::ffi::invalid_argument("step_key is required"),
                    "{op}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::handles::close_registered_handle;

    #[test]
    fn workflow_positions_are_scoped_to_each_handle_and_step_name() {
        let reg = UniversalHandleRegistry::default();
        let create = || {
            dispatch("workflow.positions.create", &json!({}), &reg)
                .unwrap()
                .unwrap()["handle"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let next = |handle: &str, step_name: Value| {
            dispatch(
                "workflow.positions.next",
                &json!({"handle": handle, "step_name": step_name}),
                &reg,
            )
            .unwrap()
        };

        let first = create();
        let second = create();
        assert_ne!(first, second);
        assert_eq!(next(&first, json!("repeat")).unwrap()["position"], 0);
        assert_eq!(next(&first, json!("other")).unwrap()["position"], 0);
        assert_eq!(next(&first, json!(null)).unwrap()["position"], 0);
        assert!(next(&first, json!(123)).is_err());
        assert_eq!(next(&first, json!("repeat")).unwrap()["position"], 1);
        assert_eq!(next(&second, json!("repeat")).unwrap()["position"], 0);
        assert!(close_registered_handle(&reg, &first).unwrap());
        assert!(!close_registered_handle(&reg, &first).unwrap());
        assert!(next(&first, json!("repeat")).is_err());
        assert_eq!(next(&second, json!("repeat")).unwrap()["position"], 1);
        assert!(close_registered_handle(&reg, &second).unwrap());
    }

    #[test]
    fn workflow_positions_allocate_concurrent_positions_once() {
        let reg = UniversalHandleRegistry::default();
        let created = dispatch("workflow.positions.create", &json!({}), &reg)
            .unwrap()
            .unwrap();
        let args = json!({"handle": created["handle"], "step_name": "repeat"});
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        dispatch("workflow.positions.next", &args, &reg)
                            .unwrap()
                            .unwrap()["position"]
                            .as_u64()
                            .unwrap()
                    })
                })
                .collect();
            let mut positions: Vec<_> = workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect();
            positions.sort_unstable();
            assert_eq!(positions, (0..8).collect::<Vec<_>>());
        });
    }
}

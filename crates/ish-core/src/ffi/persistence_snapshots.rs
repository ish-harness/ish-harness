use super::handles::UniversalHandleRegistry;
use serde_json::{json, Value};

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "approval.resume.inspect"
            | "approval.resume.begin"
            | "approval.resume.save_progress"
            | "approval.resume.finish"
            | "approval.resume.persist_reapproval"
            | "approval.resume.history"
            | "approval.resume.settle"
            | "persistence.snapshot.save"
            | "persistence.snapshot.save_claimed"
            | "persistence.snapshot.get"
            | "persistence.snapshot.claim_resume"
            | "persistence.snapshot.finish_resume"
            | "persistence.snapshot.get_resume_claim"
            | "persistence.snapshot.reconcile_resume"
    ) {
        return None;
    }

    Some((|| match op {
        "approval.resume.inspect" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let verify_environment = args
                .get("verify_environment")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let on_drift = args
                .get("on_drift")
                .and_then(Value::as_str)
                .unwrap_or("warn");
            let base_dir = args.get("base_dir").and_then(Value::as_str).unwrap_or(".");
            let inspection = crate::engine::approval_resume::ApprovalResumeSession::inspect(
                &logger,
                snapshot_id,
                verify_environment,
                on_drift,
                base_dir,
            )?;
            Ok(json!({
                "snapshot": inspection.snapshot,
                "revision": inspection.revision,
                "drift": inspection.drift,
                "warning": inspection.warning,
                "blocked": inspection.blocked
            }))
        }
        "approval.resume.begin" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?
                .clone();
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            if snapshot_id.trim().is_empty() {
                return Err("snapshot_id must not be empty".into());
            }
            let expected_revision = args.get("expected_revision").and_then(Value::as_i64);
            let approved = args
                .get("approved")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let feedback = args.get("feedback").and_then(Value::as_str);
            let session = crate::engine::approval_resume::ApprovalResumeSession::begin(
                logger,
                snapshot_id,
                expected_revision,
                approved,
                feedback,
            )?;
            Ok(json!({
                "snapshot": session.snapshot,
                "plan": session.plan,
                "revision": session.revision,
                "claim_token": session.claim_token,
            }))
        }
        "approval.resume.save_progress" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let expected_revision = args
                .get("expected_revision")
                .and_then(Value::as_i64)
                .ok_or("expected_revision is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            let approved = args
                .get("approved")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                args.get("history").cloned().ok_or("history is required")?,
            )
            .map_err(|error| format!("Invalid resumed history: {error}"))?;
            let saved =
                crate::engine::approval_resume::ApprovalResumeSession::save_claimed_progress_snapshot(
                    &logger,
                    snapshot_id,
                    expected_revision,
                    claim_token,
                    approved,
                    &history,
                )?;
            let (revision, snapshot) = saved
                .map(|(revision, snapshot)| (Some(revision), Some(snapshot)))
                .unwrap_or((None, None));
            Ok(json!({"saved": revision.is_some(), "revision": revision, "snapshot": snapshot}))
        }
        "approval.resume.finish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let finished = crate::engine::approval_resume::ApprovalResumeSession::finish_claim(
                &logger,
                snapshot_id,
                claim_token,
                status,
            )?;
            Ok(json!({"finished": finished}))
        }
        "approval.resume.history" => {
            let history = args.get("history").ok_or("history is required")?;
            let warning = args.get("warning").and_then(Value::as_str);
            let mut action_results = args
                .get("action_results")
                .and_then(Value::as_array)
                .ok_or("action_results must be an array")?;
            let normalized;
            if let Some(actions) = args.get("actions").and_then(Value::as_array) {
                normalized = crate::engine::approval_resume::normalize_resume_action_results(
                    actions,
                    action_results,
                )?;
                action_results = &normalized;
            }
            let history = crate::engine::approval_resume::append_resume_action_results(
                history,
                warning,
                action_results,
            )?;
            Ok(json!({"history": history}))
        }
        "approval.resume.settle" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?
                .clone();
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            match args.get("outcome").and_then(Value::as_str).unwrap_or("") {
                "completed" | "failed" => {
                    let status = if args["outcome"] == "completed" {
                        "completed"
                    } else {
                        "uncertain"
                    };
                    let finished =
                        crate::engine::approval_resume::ApprovalResumeSession::finish_claim(
                            &logger,
                            snapshot_id,
                            claim_token,
                            status,
                        )?;
                    if !finished {
                        return Err(
                            "Approval resume claim is no longer owned by this invocation".into(),
                        );
                    }
                    Ok(json!({"settled": true, "status": status}))
                }
                "approval_required" => {
                    let mut history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                        args.get("history").cloned().ok_or("history is required")?,
                    )
                    .map_err(|error| format!("Invalid reapproval history: {error}"))?;
                    let action = serde_json::from_value::<crate::types::ToolCall>(
                        args.get("action").cloned().ok_or("action is required")?,
                    )
                    .map_err(|error| format!("Invalid reapproval action: {error}"))?;
                    let result = crate::engine::approval_resume::persist_reapproval(
                        &logger,
                        args.get("previous_snapshot_id")
                            .and_then(Value::as_str)
                            .unwrap_or(snapshot_id),
                        claim_token,
                        args.get("next_snapshot_id").and_then(Value::as_str),
                        args.get("trace_id")
                            .and_then(Value::as_str)
                            .unwrap_or("tr_default"),
                        &mut history,
                        action,
                        args.get("source_data")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                        args.get("inherited_source_data")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    );
                    match result {
                        Ok(next_snapshot_id) => {
                            Ok(json!({"settled": true, "snapshot_id": next_snapshot_id}))
                        }
                        Err(error) => {
                            let _ =
                                crate::engine::approval_resume::ApprovalResumeSession::finish_claim(
                                    &logger,
                                    snapshot_id,
                                    claim_token,
                                    "uncertain",
                                );
                            Err(error)
                        }
                    }
                }
                other => Err(format!("unknown approval resume outcome '{other}'")),
            }
        }
        "approval.resume.persist_reapproval" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let previous_snapshot_id = args
                .get("previous_snapshot_id")
                .and_then(Value::as_str)
                .ok_or("previous_snapshot_id is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            let requested_snapshot_id = args.get("snapshot_id").and_then(Value::as_str);
            let trace_id = args
                .get("trace_id")
                .and_then(Value::as_str)
                .unwrap_or("tr_default");
            let mut history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                args.get("history").cloned().ok_or("history is required")?,
            )
            .map_err(|error| format!("Invalid reapproval history: {error}"))?;
            let action = serde_json::from_value::<crate::types::ToolCall>(
                args.get("action").cloned().ok_or("action is required")?,
            )
            .map_err(|error| format!("Invalid reapproval action: {error}"))?;
            let source_data = args
                .get("source_data")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let inherited_source_data = args
                .get("inherited_source_data")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let snapshot_id = crate::engine::approval_resume::persist_reapproval(
                &logger,
                previous_snapshot_id,
                claim_token,
                requested_snapshot_id,
                trace_id,
                &mut history,
                action,
                source_data,
                inherited_source_data,
            )?;
            Ok(json!({"saved": true, "snapshot_id": snapshot_id}))
        }
        "persistence.snapshot.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?
                .clone();
            let id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let payload = args
                .get("payload")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string();
            let updated_at = args
                .get("updated_at")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
            logger
                .save_snapshot(id, &payload, updated_at)
                .map_err(|e| e.to_string())?;
            Ok(json!({"saved": true}))
        }
        "persistence.snapshot.save_claimed" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let expected_revision = args
                .get("expected_revision")
                .and_then(Value::as_i64)
                .ok_or("expected_revision is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            let payload = args
                .get("payload")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string();
            let updated_at = args
                .get("updated_at")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
            let revision = logger
                .save_snapshot_claimed(
                    snapshot_id,
                    expected_revision,
                    claim_token,
                    &payload,
                    updated_at,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"saved": revision.is_some(), "revision": revision}))
        }
        "persistence.snapshot.get" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let snapshot = logger
                .get_snapshot_with_revision(id)
                .map_err(|e| e.to_string())?;
            let (payload, revision) = match snapshot {
                Some((payload, revision)) => {
                    (serde_json::from_str::<Value>(&payload).ok(), Some(revision))
                }
                None => (None, None),
            };
            Ok(json!({"payload": payload, "revision": revision}))
        }
        "persistence.snapshot.claim_resume" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            let expected_revision = args
                .get("expected_revision")
                .and_then(Value::as_i64)
                .ok_or("expected_revision is required")?;
            let claimed = logger
                .claim_approval_resume(
                    snapshot_id,
                    expected_revision,
                    claim_token,
                    chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"claimed": claimed}))
        }
        "persistence.snapshot.finish_resume" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or("claim_token is required")?;
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .ok_or("status is required")?;
            if !matches!(status, "completed" | "uncertain") {
                return Err("status must be completed or uncertain".into());
            }
            let finished = logger
                .finish_approval_resume(
                    snapshot_id,
                    claim_token,
                    status,
                    chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"finished": finished}))
        }
        "persistence.snapshot.get_resume_claim" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let claim = logger
                .get_approval_resume_claim(snapshot_id)
                .map_err(|e| e.to_string())?;
            Ok(match claim {
                Some((status, updated_at)) => {
                    json!({"claim": {"status": status, "updated_at": updated_at}})
                }
                None => json!({"claim": null}),
            })
        }
        "persistence.snapshot.reconcile_resume" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or("snapshot_id is required")?;
            let resolution = args
                .get("resolution")
                .and_then(Value::as_str)
                .ok_or("resolution is required")?;
            let process_stopped = args
                .get("process_stopped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let safe_to_retry = args
                .get("safe_to_retry")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reconciled = logger
                .reconcile_approval_resume(
                    snapshot_id,
                    resolution,
                    process_stopped,
                    safe_to_retry,
                    chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({"reconciled": reconciled}))
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

#[cfg(test)]
mod tests {
    use super::dispatch;
    use crate::ffi::UniversalHandleRegistry;
    use crate::persistence::SqliteWalLogger;
    use serde_json::json;

    #[test]
    fn approval_resume_begin_rejects_blank_snapshot_id_in_rust() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert("wal_1".into(), logger);

        let error = dispatch(
            "approval.resume.begin",
            &json!({"handle":"wal_1","snapshot_id":" \t ","approved":true}),
            &registry,
        )
        .unwrap()
        .unwrap_err();

        assert_eq!(error, "snapshot_id must not be empty");
    }

    #[test]
    fn approval_resume_begin_uses_rust_plan_and_atomic_claim() {
        let dir = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new(dir.path().join("resume-operation.sqlite")).unwrap();
        let snapshot = json!({
            "snapshot_id": "snap_operation",
            "trace_id": "tr_operation",
            "status": "pending_approval",
            "step_index": 0,
            "history_json": "[]",
            "pending_actions_json": "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]"
        });
        logger
            .save_snapshot("snap_operation", &snapshot.to_string(), 1.0)
            .unwrap();
        let (_, revision) = logger
            .get_snapshot_with_revision("snap_operation")
            .unwrap()
            .unwrap();
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert("wal_1".into(), logger.clone());

        let inspection = dispatch(
            "approval.resume.inspect",
            &json!({
                "handle": "wal_1",
                "snapshot_id": "snap_operation",
                "verify_environment": false,
                "on_drift": "raise"
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(inspection["revision"], revision);
        assert_eq!(inspection["snapshot"]["snapshot_id"], "snap_operation");
        assert_eq!(inspection["blocked"], false);

        let result = dispatch(
            "approval.resume.begin",
            &json!({
                "handle": "wal_1",
                "snapshot_id": "snap_operation",
                "expected_revision": revision,
                "approved": true
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            result["plan"]["actions"][0]["intent_id"],
            "approval:snap_operation:call_1"
        );
        assert_eq!(result["revision"], revision);
        assert!(result["claim_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()));

        let claim_token = result["claim_token"].as_str().unwrap();
        let history = dispatch(
            "approval.resume.history",
            &json!({
                "history": result["plan"]["history"],
                "warning": "environment changed",
                "actions": result["plan"]["actions"],
                "action_results": [{"id":"call_1","content":"written"}]
            }),
            &registry,
        )
        .unwrap()
        .unwrap()["history"]
            .clone();
        assert_eq!(history[0]["content"], "environment changed");
        assert_eq!(history[1]["tool_call_id"], "call_1");
        let stale = dispatch(
            "approval.resume.save_progress",
            &json!({
                "handle": "wal_1",
                "snapshot_id": "snap_operation",
                "expected_revision": revision + 1,
                "claim_token": claim_token,
                "approved": true,
                "history": history
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(stale["saved"], false);
        assert!(stale["snapshot"].is_null());
        let unchanged = logger
            .get_snapshot_with_revision("snap_operation")
            .unwrap()
            .unwrap();
        let unchanged: serde_json::Value = serde_json::from_str(&unchanged.0).unwrap();
        assert_eq!(unchanged["status"], "pending_approval");
        let progress = dispatch(
            "approval.resume.save_progress",
            &json!({
                "handle": "wal_1",
                "snapshot_id": "snap_operation",
                "expected_revision": revision,
                "claim_token": claim_token,
                "approved": true,
                "history": history
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(progress["saved"], true);
        assert_eq!(progress["revision"], revision + 1);
        assert_eq!(progress["snapshot"]["trace_id"], "tr_operation");
        assert_eq!(progress["snapshot"]["status"], "resumed");
        assert_eq!(progress["snapshot"]["step_index"], 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                progress["snapshot"]["history_json"].as_str().unwrap()
            )
            .unwrap(),
            history
        );
        let (saved, saved_revision) = logger
            .get_snapshot_with_revision("snap_operation")
            .unwrap()
            .unwrap();
        let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(saved["trace_id"], "tr_operation");
        assert_eq!(saved["status"], "resumed");
        assert_eq!(saved["step_index"], 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(saved["history_json"].as_str().unwrap())
                .unwrap(),
            history
        );
        assert_eq!(saved_revision, revision + 1);

        let finished = dispatch(
            "approval.resume.settle",
            &json!({
                "handle": "wal_1",
                "snapshot_id": "snap_operation",
                "claim_token": claim_token,
                "outcome": "completed"
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(finished["settled"], true);

        let second = dispatch(
            "approval.resume.begin",
            &json!({
                "handle": "wal_1",
                "snapshot_id": "snap_operation",
                "expected_revision": revision
            }),
            &registry,
        )
        .unwrap();
        assert!(second.is_err(), "a concurrent resume must not claim twice");
    }
}

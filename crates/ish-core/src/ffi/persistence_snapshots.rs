use super::handles::{ApprovalSessionState, UniversalHandleRegistry};
use super::persistence::{text, time_or_now};
use ish_data_plane::approvals::RunSpent;
use parking_lot::Mutex as ParkingMutex;
use serde_json::{json, Value};
use std::sync::Arc;

/// The stored text of a snapshot: the JSON encoding of `payload` (a snapshot is a JSON object, or
/// null when absent) or `payload_text` verbatim. Giving both is refused as invalid_argument; any other
/// JSON payload is refused as invalid_type, and a text with a bare `NaN` or `Infinity` token as
/// invalid_argument.
fn snapshot_payload(args: &Value) -> Result<String, String> {
    let text = super::json_or_text_field(args, "payload")?;
    if let Some(other) = args
        .get("payload")
        .filter(|payload| !payload.is_object() && !payload.is_null())
    {
        return Err(super::invalid_type(format!(
            "snapshot payload must be a JSON object or null, got {}",
            super::c_api::json_type_name(other)
        )));
    }
    let text = text.unwrap_or_else(|| "null".into());
    if super::has_non_finite_token(&text) {
        return Err(super::invalid_argument(
            "payload_text contains a non-finite number (NaN or Infinity)",
        ));
    }
    Ok(text)
}

fn flag(args: &Value, field: &str) -> Result<Option<bool>, String> {
    super::c_api::typed_option(args, field, "a boolean", Value::as_bool)
}

/// The revision the caller expects, if it names one: never dropped for being of the wrong type.
fn revision(args: &Value) -> Result<Option<i64>, String> {
    super::c_api::typed_option(args, "expected_revision", "an integer", Value::as_i64)
}

/// `result`, whose failure is the caller's mistake when the store does not hold the snapshot it was asked for.
fn of_a_held_snapshot<T>(
    logger: &crate::storage::SqliteWalLogger,
    snapshot_id: &str,
    result: Result<T, String>,
) -> Result<T, String> {
    result.map_err(
        |error| match logger.get_snapshot_with_revision(snapshot_id) {
            Ok(None) => crate::ffi::invalid_argument(error),
            _ => error,
        },
    )
}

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
            | "approval.resume.session.begin"
            | "approval.resume.session.state"
            | "approval.resume.session.save_progress"
            | "approval.resume.session.finish"
            | "approval.resume.session.inspect"
            | "approval.resume.session.settle"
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let verify_environment = flag(args, "verify_environment")?.unwrap_or(true);
            let on_drift = text(args, "on_drift")?.unwrap_or("warn");
            crate::engine::approval_resume::ApprovalResumeSession::check_on_drift(on_drift)
                .map_err(crate::ffi::invalid_argument)?;
            let base_dir = text(args, "base_dir")?.unwrap_or(".");
            let inspection = of_a_held_snapshot(
                &logger,
                snapshot_id,
                crate::engine::approval_resume::ApprovalResumeSession::inspect(
                    &logger,
                    snapshot_id,
                    verify_environment,
                    on_drift,
                    base_dir,
                ),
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                .clone();
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            if snapshot_id.trim().is_empty() {
                return Err(crate::ffi::invalid_argument(
                    "snapshot_id must not be empty",
                ));
            }
            let expected_revision = revision(args)?;
            let approved = super::approved(args)?;
            let feedback = text(args, "feedback")?;
            let session = of_a_held_snapshot(
                &logger,
                snapshot_id,
                crate::engine::approval_resume::ApprovalResumeSession::begin(
                    logger.clone(),
                    snapshot_id,
                    expected_revision,
                    approved,
                    feedback,
                ),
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let expected_revision = args
                .get("expected_revision")
                .and_then(Value::as_i64)
                .ok_or_else(|| crate::ffi::invalid_argument("expected_revision is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            let approved = super::approved(args)?;
            let history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                args.get("history")
                    .cloned()
                    .ok_or_else(|| crate::ffi::invalid_argument("history is required"))?,
            )
            .map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid resumed history: {error}"))
            })?;
            let saved =
                of_a_held_snapshot(&logger, snapshot_id, crate::engine::approval_resume::ApprovalResumeSession::save_claimed_progress_snapshot(
                    &logger,
                    snapshot_id,
                    expected_revision,
                    claim_token,
                    approved,
                    &history,
                ))?;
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            let status = text(args, "status")?.unwrap_or("completed");
            crate::engine::approval_resume::ApprovalResumeSession::check_claim_status(status)
                .map_err(crate::ffi::invalid_argument)?;
            let finished = crate::engine::approval_resume::ApprovalResumeSession::finish_claim(
                &logger,
                snapshot_id,
                claim_token,
                status,
            )?;
            Ok(json!({"finished": finished}))
        }
        "approval.resume.session.begin" => {
            let handle = args
                .get("persistence_handle")
                .and_then(Value::as_str)
                .unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                .clone();
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            if snapshot_id.trim().is_empty() {
                return Err(crate::ffi::invalid_argument(
                    "snapshot_id must not be empty",
                ));
            }
            let session = of_a_held_snapshot(
                &logger,
                snapshot_id,
                crate::engine::approval_resume::ApprovalResumeSession::begin(
                    logger.clone(),
                    snapshot_id,
                    revision(args)?,
                    super::approved(args)?,
                    text(args, "feedback")?,
                ),
            )?;
            let id = super::next_handle("approval_session");
            let state = approval_session_state(&session, false);
            reg.approval_sessions.insert(
                id.clone(),
                Arc::new(ParkingMutex::new(ApprovalSessionState {
                    session,
                    logger,
                    finished: false,
                })),
            );
            let mut out = state;
            out["handle"] = json!(id);
            Ok(out)
        }
        "approval.resume.session.state" => {
            let state = approval_session(args, reg)?;
            let state = state.lock();
            Ok(approval_session_state(&state.session, state.finished))
        }
        "approval.resume.session.save_progress" => {
            let state = approval_session(args, reg)?;
            let mut state = state.lock();
            if state.finished {
                return Err("Approval resume claim is already finished".into());
            }
            let history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                args.get("history")
                    .cloned()
                    .ok_or_else(|| crate::ffi::invalid_argument("history is required"))?,
            )
            .map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid resumed history: {error}"))
            })?;
            let snapshot_id = state.session.plan.snapshot_id.clone();
            let saved =
                crate::engine::approval_resume::ApprovalResumeSession::save_claimed_progress_snapshot(
                    &state.logger,
                    &snapshot_id,
                    state.session.revision,
                    &state.session.claim_token,
                    state.session.plan.approved,
                    &history,
                )?;
            Ok(match saved {
                Some((revision, snapshot)) => {
                    state.session.revision = revision;
                    state.session.snapshot = snapshot.clone();
                    json!({"saved": true, "revision": revision, "snapshot": snapshot})
                }
                None => json!({"saved": false, "revision": null, "snapshot": null}),
            })
        }
        "approval.resume.session.finish" => {
            let state = approval_session(args, reg)?;
            let mut state = state.lock();
            if state.finished {
                return Err("Approval resume claim is already finished".into());
            }
            let status = text(args, "status")?.unwrap_or("completed");
            crate::engine::approval_resume::ApprovalResumeSession::check_claim_status(status)
                .map_err(crate::ffi::invalid_argument)?;
            let finished = crate::engine::approval_resume::ApprovalResumeSession::finish_claim(
                &state.logger,
                &state.session.plan.snapshot_id,
                &state.session.claim_token,
                status,
            )?;
            state.finished = finished;
            Ok(json!({"finished": finished}))
        }
        "approval.resume.session.inspect" => {
            let state = approval_session(args, reg)?;
            let state = state.lock();
            let on_drift = text(args, "on_drift")?.unwrap_or("warn");
            crate::engine::approval_resume::ApprovalResumeSession::check_on_drift(on_drift)
                .map_err(crate::ffi::invalid_argument)?;
            let inspection = of_a_held_snapshot(
                &state.logger,
                &state.session.plan.snapshot_id,
                crate::engine::approval_resume::ApprovalResumeSession::inspect(
                    &state.logger,
                    &state.session.plan.snapshot_id,
                    flag(args, "verify_environment")?.unwrap_or(true),
                    on_drift,
                    text(args, "base_dir")?.unwrap_or("."),
                ),
            )?;
            Ok(json!({
                "snapshot": inspection.snapshot,
                "revision": inspection.revision,
                "drift": inspection.drift,
                "warning": inspection.warning,
                "blocked": inspection.blocked
            }))
        }
        "approval.resume.session.settle" => {
            let state = approval_session(args, reg)?;
            let mut state = state.lock();
            if state.finished {
                return Err("Approval resume claim is already finished".into());
            }
            let snapshot_id = state.session.plan.snapshot_id.clone();
            let claim_token = state.session.claim_token.clone();
            let (result, released) = settle_claim(&state.logger, &snapshot_id, &claim_token, args);
            // A settled claim is released, and so is one a failed re-approval finished uncertain.
            state.finished |= released;
            result
        }
        "approval.resume.history" => {
            let history = args
                .get("history")
                .ok_or_else(|| crate::ffi::invalid_argument("history is required"))?;
            let warning = text(args, "warning")?;
            let mut action_results = args
                .get("action_results")
                .and_then(Value::as_array)
                .ok_or_else(|| crate::ffi::invalid_type("action_results must be an array"))?;
            let normalized;
            let actions = super::c_api::typed_option(args, "actions", "an array", Value::as_array)?;
            if let Some(actions) = actions {
                normalized = crate::engine::approval_resume::normalize_resume_action_results(
                    actions,
                    action_results,
                )
                .map_err(crate::ffi::invalid_argument)?;
                action_results = &normalized;
            }
            let history = crate::engine::approval_resume::append_resume_action_results(
                history,
                warning,
                action_results,
            )
            .map_err(crate::ffi::invalid_argument)?;
            Ok(json!({"history": history}))
        }
        "approval.resume.settle" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                .clone();
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            settle_claim(&logger, snapshot_id, claim_token, args).0
        }
        "approval.resume.persist_reapproval" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let previous_snapshot_id = args
                .get("previous_snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("previous_snapshot_id is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            let requested_snapshot_id = text(args, "snapshot_id")?;
            let trace_id = text(args, "trace_id")?.unwrap_or("tr_default");
            let mut history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                args.get("history")
                    .cloned()
                    .ok_or_else(|| crate::ffi::invalid_argument("history is required"))?,
            )
            .map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid reapproval history: {error}"))
            })?;
            let action = serde_json::from_value::<crate::types::ToolCall>(
                args.get("action")
                    .cloned()
                    .ok_or_else(|| crate::ffi::invalid_argument("action is required"))?,
            )
            .map_err(|error| {
                crate::ffi::invalid_argument(format!("Invalid reapproval action: {error}"))
            })?;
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
                spent_member(args)?,
            )?;
            Ok(json!({"saved": true, "snapshot_id": snapshot_id}))
        }
        "persistence.snapshot.save" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                .clone();
            let id = text(args, "snapshot_id")?.unwrap_or("");
            let payload = snapshot_payload(args)?;
            let updated_at = time_or_now(args, "updated_at")?;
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let expected_revision = args
                .get("expected_revision")
                .and_then(Value::as_i64)
                .ok_or_else(|| crate::ffi::invalid_argument("expected_revision is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            let payload = snapshot_payload(args)?;
            let updated_at = time_or_now(args, "updated_at")?;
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let id = text(args, "snapshot_id")?.unwrap_or("");
            let snapshot = logger
                .get_snapshot_with_revision(id)
                .map_err(|e| e.to_string())?;
            let (payload, payload_text, revision) = match snapshot {
                Some((text, revision)) => (
                    serde_json::from_str::<Value>(&text).ok(),
                    Some(text),
                    Some(revision),
                ),
                None => (None, None, None),
            };
            Ok(json!({"payload": payload, "payload_text": payload_text, "revision": revision}))
        }
        "persistence.snapshot.claim_resume" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            let expected_revision = args
                .get("expected_revision")
                .and_then(Value::as_i64)
                .ok_or_else(|| crate::ffi::invalid_argument("expected_revision is required"))?;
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
            let claim_token = args
                .get("claim_token")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("claim_token is required"))?;
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("status is required"))?;
            if !matches!(status, "completed" | "uncertain") {
                return Err(crate::ffi::invalid_argument(
                    "status must be completed or uncertain",
                ));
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
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = args
                .get("snapshot_id")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("snapshot_id is required"))?;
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
            const OP: &str = "persistence.snapshot.reconcile_resume";
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let logger = reg
                .persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let snapshot_id = match args.get("snapshot_id") {
                None | Some(Value::Null) => {
                    return Err(super::invalid_argument(format!(
                        "{OP} requires snapshot_id"
                    )))
                }
                Some(value) => value
                    .as_str()
                    .ok_or_else(|| super::invalid_type("snapshot_id must be a string"))?,
            };
            // The schema's resolution enum is Rust's: anything else is refused, never a silent no-op.
            let resolution = match args.get("resolution") {
                None | Some(Value::Null) => {
                    return Err(super::invalid_argument(format!("{OP} requires resolution")))
                }
                Some(Value::String(text)) if matches!(text.as_str(), "retry" | "completed") => {
                    text.as_str()
                }
                Some(other) => {
                    return Err(super::invalid_argument(format!(
                        "{OP} resolution must be 'retry' or 'completed', got {other}"
                    )))
                }
            };
            // process_stopped is required (no default): the host states whether the resuming process stopped.
            let process_stopped = match args.get("process_stopped") {
                None | Some(Value::Null) => {
                    return Err(super::invalid_argument(format!(
                        "{OP} requires process_stopped"
                    )))
                }
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| super::invalid_type("process_stopped must be a boolean"))?,
            };
            // safe_to_retry is optional; the schema's default (false) is Rust's.
            let safe_to_retry = match args.get("safe_to_retry") {
                None | Some(Value::Null) => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| super::invalid_type("safe_to_retry must be a boolean"))?,
            };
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

/// Settle an approval-resume claim by outcome: `completed` and `failed` finish the claim
/// (`completed` / `uncertain`); `approval_required` persists the re-approval snapshot and, when
/// that fails, finishes the claim `uncertain`. Also returns whether the claim was released.
fn settle_claim(
    logger: &crate::persistence::SqliteWalLogger,
    snapshot_id: &str,
    claim_token: &str,
    args: &Value,
) -> (Result<Value, String>, bool) {
    let finish = |status: &str| {
        crate::engine::approval_resume::ApprovalResumeSession::finish_claim(
            logger,
            snapshot_id,
            claim_token,
            status,
        )
    };
    match args.get("outcome").and_then(Value::as_str).unwrap_or("") {
        outcome @ ("completed" | "failed") => {
            let status = if outcome == "completed" {
                "completed"
            } else {
                "uncertain"
            };
            match finish(status) {
                Ok(true) => (Ok(json!({"settled": true, "status": status})), true),
                Ok(false) => (
                    Err("Approval resume claim is no longer owned by this invocation".into()),
                    false,
                ),
                Err(error) => (Err(error), false),
            }
        }
        "approval_required" => {
            let parsed = (|| {
                let history = serde_json::from_value::<Vec<crate::types::ChatMessage>>(
                    args.get("history")
                        .cloned()
                        .ok_or_else(|| crate::ffi::invalid_argument("history is required"))?,
                )
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid reapproval history: {error}"))
                })?;
                let action = serde_json::from_value::<crate::types::ToolCall>(
                    args.get("action")
                        .cloned()
                        .ok_or_else(|| crate::ffi::invalid_argument("action is required"))?,
                )
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid reapproval action: {error}"))
                })?;
                Ok::<_, String>((
                    history,
                    action,
                    spent_member(args)?,
                    text(args, "previous_snapshot_id")?,
                    text(args, "next_snapshot_id")?,
                    text(args, "trace_id")?,
                ))
            })();
            let (mut history, action, spent, previous, next, trace_id) = match parsed {
                Ok(parsed) => parsed,
                Err(error) => return (Err(error), false),
            };
            let result = crate::engine::approval_resume::persist_reapproval(
                logger,
                previous.unwrap_or(snapshot_id),
                claim_token,
                next,
                trace_id.unwrap_or("tr_default"),
                &mut history,
                action,
                args.get("source_data")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                args.get("inherited_source_data")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                spent,
            );
            match result {
                Ok(next_snapshot_id) => (
                    Ok(json!({"settled": true, "snapshot_id": next_snapshot_id})),
                    true,
                ),
                Err(error) => {
                    let _ = finish("uncertain");
                    (Err(error), true)
                }
            }
        }
        other => (
            Err(crate::ffi::invalid_argument(format!(
                "unknown approval resume outcome '{other}'"
            ))),
            false,
        ),
    }
}

/// The request's `spent`: what a run that paused for an approval had used.
pub(super) fn spent_member(args: &Value) -> Result<Option<RunSpent>, String> {
    args.get("spent")
        .filter(|value| !value.is_null())
        .map(|value| RunSpent::parse(value).map_err(super::invalid_argument))
        .transpose()
}

fn approval_session(
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<Arc<ParkingMutex<ApprovalSessionState>>, String> {
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    reg.approval_sessions
        .get(handle)
        .map(|state| state.clone())
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid approval session handle"))
}

fn approval_session_state(
    session: &crate::engine::approval_resume::ApprovalResumeSession,
    finished: bool,
) -> Value {
    json!({
        "snapshot_id": session.plan.snapshot_id,
        "snapshot": session.snapshot,
        "plan": session.plan,
        "revision": session.revision,
        "claim_token": session.claim_token,
        "finished": finished,
    })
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

        assert_eq!(
            error,
            crate::ffi::invalid_argument("snapshot_id must not be empty")
        );
    }

    /// An answer that is left out, null or not a boolean is no approval: the resume is refused before it reads
    /// anything, and no snapshot is claimed.
    #[test]
    fn only_a_boolean_answers_an_approval() {
        let registry = UniversalHandleRegistry::default();
        registry
            .persistence
            .insert("wal_1".into(), SqliteWalLogger::in_memory().unwrap());
        for (approved, expected) in [
            (None, "invalid_argument"),
            (Some(json!(null)), "invalid_argument"),
            (Some(json!("false")), "invalid_type"),
            (Some(json!(0)), "invalid_type"),
            (Some(json!({"id": 1, "status": 4})), "invalid_type"),
        ] {
            for operation in [
                "approval.resume.begin",
                "approval.resume.save_progress",
                "approval.resume.session.begin",
            ] {
                let mut request = json!({
                    "handle": "wal_1",
                    "persistence_handle": "wal_1",
                    "snapshot_id": "snap_1",
                    "expected_revision": 1,
                    "claim_token": "claim",
                    "history": [],
                });
                if let Some(approved) = &approved {
                    request["approved"] = approved.clone();
                }
                let error = dispatch(operation, &request, &registry)
                    .unwrap()
                    .unwrap_err();
                let answered = crate::ffi::error_envelope(error);
                assert_eq!(
                    answered["code"], expected,
                    "{operation} {approved:?}: {answered}"
                );
            }
        }
    }

    #[test]
    fn approval_resume_session_threads_revision_and_claim_in_rust() {
        let dir = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new(dir.path().join("resume-session.sqlite")).unwrap();
        let snapshot = json!({
            "snapshot_id": "snap_session",
            "trace_id": "tr_session",
            "status": "pending_approval",
            "step_index": 0,
            "history_json": "[]",
            "pending_actions_json": "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]"
        });
        logger
            .save_snapshot("snap_session", &snapshot.to_string(), 1.0)
            .unwrap();
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert("wal_s".into(), logger);

        let begun = dispatch(
            "approval.resume.session.begin",
            &json!({"persistence_handle": "wal_s", "snapshot_id": "snap_session", "approved": true}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let handle = begun["handle"].as_str().unwrap().to_string();
        assert!(handle.starts_with("approval_session_"));
        assert_eq!(begun["snapshot_id"], "snap_session");
        assert_eq!(begun["finished"], false);
        let revision = begun["revision"].as_i64().unwrap();
        let token = begun["claim_token"].as_str().unwrap().to_string();

        let history = dispatch(
            "approval.resume.history",
            &json!({
                "history": begun["plan"]["history"],
                "actions": begun["plan"]["actions"],
                "action_results": [{"id": "call_1", "content": "written"}]
            }),
            &registry,
        )
        .unwrap()
        .unwrap()["history"]
            .clone();
        let saved = dispatch(
            "approval.resume.session.save_progress",
            &json!({"handle": handle, "history": history}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(saved["saved"], true);
        assert_eq!(saved["revision"], revision + 1);
        // The session now carries the new revision and snapshot; the claim token is unchanged.
        let state = dispatch(
            "approval.resume.session.state",
            &json!({"handle": handle}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(state["revision"], revision + 1);
        assert_eq!(state["claim_token"], token.as_str());
        assert_eq!(state["snapshot"]["status"], "resumed");
        // A second save in the same session still succeeds without the host passing anything back.
        let again = dispatch(
            "approval.resume.session.save_progress",
            &json!({"handle": handle, "history": history}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(again["saved"], true);
        assert_eq!(again["revision"], revision + 2);

        let finished = dispatch(
            "approval.resume.session.finish",
            &json!({"handle": handle, "status": "completed"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(finished["finished"], true);
        let after = dispatch(
            "approval.resume.session.finish",
            &json!({"handle": handle}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert!(after.contains("already finished"));
        let missing = dispatch(
            "approval.resume.session.state",
            &json!({"handle": "approval_session_missing"}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            missing,
            crate::ffi::invalid_argument("Invalid approval session handle")
        );
        assert!(super::super::handles::close_registered_handle(&registry, &handle).unwrap());
        assert!(registry.approval_sessions.is_empty());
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
        // The results follow the calls directly, as providers require; the warning comes after.
        assert_eq!(history[0]["tool_call_id"], "call_1");
        assert_eq!(
            history[1]["content"],
            json!([{"type": "text", "text": "environment changed"}])
        );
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
                "expected_revision": revision,
                "approved": true
            }),
            &registry,
        )
        .unwrap();
        assert!(second.is_err(), "a concurrent resume must not claim twice");
    }
}

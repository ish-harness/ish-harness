//! Shared state transitions for resuming a persisted approval pause.
//!
//! Host SDKs may provide the tool callback and environment policy, but snapshot
//! validation, action planning, revision-bound claiming, and claimed writes are
//! owned here so those semantics stay identical across bindings.

use crate::persistence::SqliteWalLogger;
use crate::session::SessionFiles;
use crate::types::{ChatMessage, ToolCall};
use ish_data_plane::approvals::{self, RunSpent};
use ish_data_plane::masking::{secret_tokens_in, SecretMasker, SecretVerifiers};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, serde::Serialize)]
pub struct ApprovalResumeInspection {
    pub snapshot: Value,
    pub revision: i64,
    pub drift: HashMap<String, (String, String)>,
    pub warning: Option<String>,
    pub blocked: bool,
}

pub struct ApprovalResumeSession {
    logger: SqliteWalLogger,
    pub snapshot: Value,
    pub plan: approvals::AgentResumePlan,
    pub claim_token: String,
    pub revision: i64,
    finished: bool,
}

impl ApprovalResumeSession {
    /// The rule of `on_drift`.
    pub fn check_on_drift(on_drift: &str) -> Result<(), String> {
        if matches!(on_drift, "warn" | "ignore" | "raise") {
            return Ok(());
        }
        Err("on_drift must be warn, ignore, or raise".into())
    }

    /// The rule of the `status` a claim is finished with.
    pub fn check_claim_status(status: &str) -> Result<(), String> {
        if matches!(status, "completed" | "uncertain") {
            return Ok(());
        }
        Err("status must be completed or uncertain".into())
    }

    /// Inspect a versioned approval snapshot and its captured environment before claiming it.
    pub fn inspect(
        logger: &SqliteWalLogger,
        snapshot_id: &str,
        verify_environment: bool,
        on_drift: &str,
        base_dir: &str,
    ) -> Result<ApprovalResumeInspection, String> {
        Self::check_on_drift(on_drift)?;
        let (payload, revision) = logger
            .get_snapshot_with_revision(snapshot_id)
            .map_err(|error| format!("Could not load approval snapshot: {error}"))?
            .ok_or_else(|| format!("Snapshot '{snapshot_id}' not found"))?;
        let snapshot: Value = serde_json::from_str(&payload)
            .map_err(|error| format!("Invalid approval snapshot JSON: {error}"))?;
        let drift = if verify_environment {
            snapshot
                .get("environment_json")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|fingerprint| fingerprint.get("file_hashes").cloned())
                .and_then(|hashes| serde_json::from_value::<HashMap<String, String>>(hashes).ok())
                .map(|hashes| ish_context::verify_environment_integrity(&hashes, base_dir))
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        let blocked = !drift.is_empty() && on_drift == "raise";
        let warning = (!drift.is_empty() && on_drift == "warn").then(|| {
            format!(
                "[ENVIRONMENT DRIFT WARNING: {} files modified.]",
                drift.len()
            )
        });
        Ok(ApprovalResumeInspection {
            snapshot,
            revision,
            drift,
            warning,
            blocked,
        })
    }

    /// Load, plan, and atomically claim an approval snapshot in Rust.
    pub fn begin(
        logger: SqliteWalLogger,
        snapshot_id: &str,
        expected_revision: Option<i64>,
        approved: bool,
        feedback: Option<&str>,
    ) -> Result<Self, String> {
        let (payload, revision) = logger
            .get_snapshot_with_revision(snapshot_id)
            .map_err(|error| format!("Could not load approval snapshot: {error}"))?
            .ok_or_else(|| format!("Snapshot '{snapshot_id}' not found"))?;
        if expected_revision.is_some_and(|expected| expected != revision) {
            return Err(format!(
                "Approval snapshot '{snapshot_id}' changed during resume planning"
            ));
        }
        let snapshot: Value = serde_json::from_str(&payload)
            .map_err(|error| format!("Invalid approval snapshot JSON: {error}"))?;
        let plan = approvals::plan_agent_resume(&snapshot, approved, feedback)?;
        let claim_token = uuid::Uuid::new_v4().simple().to_string();
        let now = now_seconds();
        let claimed = logger
            .claim_approval_resume(snapshot_id, revision, &claim_token, now)
            .map_err(|error| format!("Could not claim approval snapshot: {error}"))?;
        if !claimed {
            return Err(format!(
                "Approval snapshot '{snapshot_id}' changed or is already claimed/consumed; reload and reconcile before retrying"
            ));
        }
        Ok(Self {
            logger,
            snapshot,
            plan,
            claim_token,
            revision,
            finished: false,
        })
    }

    /// Persist the tool results while the resume claim still owns the snapshot.
    pub fn save_progress(&mut self, history: &[ChatMessage]) -> Result<(), String> {
        let next_revision = Self::save_claimed_progress(
            &self.logger,
            &self.plan.snapshot_id,
            self.revision,
            &self.claim_token,
            self.plan.approved,
            history,
        )?
        .ok_or_else(|| "Approval snapshot changed or resume claim was lost".to_string())?;
        self.revision = next_revision;
        Ok(())
    }

    /// Persist continuation history using plan fields recomputed by Rust.
    /// `None` means the revision changed or the claim no longer owns the row.
    pub fn save_claimed_progress(
        logger: &SqliteWalLogger,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
        approved: bool,
        history: &[ChatMessage],
    ) -> Result<Option<i64>, String> {
        Self::save_claimed_progress_snapshot(
            logger,
            snapshot_id,
            expected_revision,
            claim_token,
            approved,
            history,
        )
        .map(|saved| saved.map(|(revision, _snapshot)| revision))
    }

    /// Persist continuation history and return the canonical Rust-planned snapshot
    /// that was written by this successful compare-and-swap.
    pub fn save_claimed_progress_snapshot(
        logger: &SqliteWalLogger,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
        approved: bool,
        history: &[ChatMessage],
    ) -> Result<Option<(i64, Value)>, String> {
        let (payload, revision) = logger
            .get_snapshot_with_revision(snapshot_id)
            .map_err(|error| format!("Could not load approval snapshot: {error}"))?
            .ok_or_else(|| format!("Snapshot '{snapshot_id}' not found"))?;
        if revision != expected_revision {
            return Ok(None);
        }
        let mut snapshot: Value = serde_json::from_str(&payload)
            .map_err(|error| format!("Invalid approval snapshot JSON: {error}"))?;
        let plan = approvals::plan_agent_resume(&snapshot, approved, None)?;
        snapshot["trace_id"] = Value::String(plan.trace_id);
        snapshot["step_index"] = Value::from(plan.step_index as u64);
        snapshot["status"] = Value::String(plan.status);
        snapshot["history_json"] = Value::String(
            serde_json::to_string(history)
                .map_err(|error| format!("Could not encode resumed history: {error}"))?,
        );
        let payload = serde_json::to_string(&snapshot)
            .map_err(|error| format!("Could not encode approval snapshot: {error}"))?;
        let saved_revision = logger
            .save_snapshot_claimed(
                snapshot_id,
                expected_revision,
                claim_token,
                &payload,
                now_seconds(),
            )
            .map_err(|error| format!("Could not persist resumed snapshot: {error}"))?;
        Ok(saved_revision.map(|revision| (revision, snapshot)))
    }

    /// Finalize an approval-resume claim using the shared Rust persistence rules.
    pub fn finish_claim(
        logger: &SqliteWalLogger,
        snapshot_id: &str,
        claim_token: &str,
        status: &str,
    ) -> Result<bool, String> {
        Self::check_claim_status(status)?;
        logger
            .finish_approval_resume(snapshot_id, claim_token, status, now_seconds())
            .map_err(|error| format!("Could not finish approval resume claim: {error}"))
    }

    /// Finish the claim after continuation succeeds or reaches another approval pause.
    pub fn finish(&mut self) -> Result<(), String> {
        self.finish_with_status("completed")
    }

    /// Mark an interrupted or uncertain resume for explicit reconciliation.
    pub fn mark_uncertain(&mut self) -> Result<(), String> {
        self.finish_with_status("uncertain")
    }

    fn finish_with_status(&mut self, status: &str) -> Result<(), String> {
        if self.finished {
            return Err("Approval resume claim is already finished".into());
        }
        let finished = Self::finish_claim(
            &self.logger,
            &self.plan.snapshot_id,
            &self.claim_token,
            status,
        )?;
        if !finished {
            return Err("Approval resume claim is no longer owned by this invocation".into());
        }
        self.finished = true;
        Ok(())
    }
}

fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod reapproval_tests {
    use super::{persist_approval_pause, persist_reapproval};
    use crate::persistence::SqliteWalLogger;
    use crate::types::{ChatMessage, ToolCall};
    use serde_json::{json, Value};

    /// The files of this machine are no part of the snapshot of an agent that works in a sandbox, nor of the next one.
    #[test]
    fn a_pause_of_an_agent_apart_takes_no_fingerprint_of_this_machine() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let action = ToolCall {
            id: "call".into(),
            name: "write".into(),
            arguments: json!({"path": "note.txt"}),
        };
        let hashes = |id: &str| {
            let snapshot: Value =
                serde_json::from_str(&logger.get_snapshot(id).unwrap().unwrap()).unwrap();
            let environment: Value =
                serde_json::from_str(snapshot["environment_json"].as_str().unwrap()).unwrap();
            environment["file_hashes"].as_object().unwrap().len()
        };
        let apart = crate::session::SessionFiles::Sandbox(crate::workplace::tests::unstarted());
        for (name, files, here) in [("here", Default::default(), true), ("apart", apart, false)] {
            let (first, token) = (format!("snap_{name}"), format!("token_{name}"));
            persist_approval_pause(
                &files,
                &logger,
                &first,
                "tr",
                vec![ChatMessage::user("go")],
                action.clone(),
                json!({}),
                json!({}),
                None,
                None,
            )
            .unwrap();
            assert_eq!(hashes(&first) > 0, here, "{name}");
            assert!(logger
                .claim_approval_resume(&first, 1, &token, 1.0)
                .unwrap());
            let next = persist_reapproval(
                &logger,
                &first,
                &token,
                None,
                "tr",
                &mut vec![ChatMessage::user("go")],
                action.clone(),
                json!({}),
                json!({}),
                None,
            )
            .unwrap();
            assert_eq!(hashes(&next) > 0, here, "{name}");
        }
    }

    #[test]
    fn reapproval_keeps_the_pause_the_resumed_run_already_persisted() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let previous_id = "snap_previous";
        let claim_token = "resume-token";
        logger
            .save_snapshot(
                previous_id,
                &json!({"snapshot_id": previous_id}).to_string(),
                1.0,
            )
            .unwrap();
        assert!(logger
            .claim_approval_resume(previous_id, 1, claim_token, 1.0)
            .unwrap());
        let action = ToolCall {
            id: "call-next".into(),
            name: "write_file".into(),
            arguments: json!({"path": "note.txt"}),
        };
        // The resumed run reached a new gate and persisted it under its id.
        persist_approval_pause(
            &Default::default(),
            &logger,
            "snap_gate",
            "tr_resume",
            vec![ChatMessage::user("continue")],
            action.clone(),
            json!({}),
            json!({}),
            None,
            None,
        )
        .unwrap();
        let next_id = persist_reapproval(
            &logger,
            previous_id,
            claim_token,
            Some("snap_gate"),
            "tr_resume",
            &mut vec![ChatMessage::user("continue")],
            action,
            json!({}),
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(next_id, "snap_gate");
        assert_eq!(
            logger
                .get_approval_resume_claim(previous_id)
                .unwrap()
                .unwrap()
                .0,
            "completed"
        );
    }

    #[test]
    fn reapproval_snapshot_and_previous_claim_complete_atomically() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let now = 1.0;
        let spent = serde_json::to_string(&super::RunSpent {
            turns: 2,
            prompt_tokens: 30,
            ..Default::default()
        })
        .unwrap();
        let previous_id = "snap_previous";
        let claim_token = "resume-token";
        logger
            .save_snapshot(
                previous_id,
                &json!({"snapshot_id": previous_id, "spent_json": spent}).to_string(),
                now,
            )
            .unwrap();
        assert!(logger
            .claim_approval_resume(previous_id, 1, claim_token, now)
            .unwrap());

        let action = ToolCall {
            id: "call-next".into(),
            name: "write_file".into(),
            arguments: json!({"path": "note.txt"}),
        };
        let mut history = vec![ChatMessage::user("continue")];
        let next_id = persist_reapproval(
            &logger,
            previous_id,
            claim_token,
            Some("snap_next"),
            "tr_resume",
            &mut history,
            action,
            json!({"doc": "value"}),
            json!({"parent": "value"}),
            None,
        )
        .unwrap();

        assert_eq!(next_id, "snap_next");
        let saved: Value =
            serde_json::from_str(&logger.get_snapshot(&next_id).unwrap().unwrap()).unwrap();
        assert_eq!(saved["status"], "pending_approval");
        assert_eq!(saved["trace_id"], "tr_resume");
        // The host did not say what the resumed run had used: at least what the paused one had.
        assert_eq!(saved["spent_json"], spent.as_str());
        assert_eq!(saved["source_data_json"], "{\"doc\":\"value\"}");
        assert_eq!(
            saved["inherited_source_data_json"],
            "{\"parent\":\"value\"}"
        );
        let history: Vec<Value> =
            serde_json::from_str(saved["history_json"].as_str().unwrap()).unwrap();
        assert!(history.iter().any(|message| {
            message["role"] == "assistant" && message["tool_calls"][0]["id"] == "call-next"
        }));
        assert_eq!(
            logger
                .get_approval_resume_claim(previous_id)
                .unwrap()
                .unwrap()
                .0,
            "completed"
        );

        let error = persist_reapproval(
            &logger,
            previous_id,
            "wrong-token",
            Some("snap_orphan"),
            "tr_resume",
            &mut vec![ChatMessage::user("continue")],
            ToolCall {
                id: "call-orphan".into(),
                name: "write_file".into(),
                arguments: json!({}),
            },
            json!({}),
            json!({}),
            None,
        )
        .unwrap_err();
        assert!(error.contains("no longer owned"));
        assert!(logger.get_snapshot("snap_orphan").unwrap().is_none());
    }
}

/// Persist a follow-on approval pause and atomically complete the resume that
/// reached it. The host SDK supplies only the language-boundary values; Rust
/// owns the portable snapshot shape, environment capture, and claim transition.
#[allow(clippy::too_many_arguments)] // These values mirror the persisted approval-resume transition.
pub fn persist_reapproval(
    logger: &SqliteWalLogger,
    previous_snapshot_id: &str,
    claim_token: &str,
    requested_snapshot_id: Option<&str>,
    trace_id: &str,
    history: &mut Vec<ChatMessage>,
    action: ToolCall,
    source_data: Value,
    inherited_source_data: Value,
    spent: Option<RunSpent>,
) -> Result<String, String> {
    if previous_snapshot_id.trim().is_empty() || claim_token.trim().is_empty() {
        return Err("previous snapshot id and claim token are required".into());
    }
    // The run that reached this pause already persisted it under the requested id
    // (see `persist_approval_pause`): keep that record and complete the claim.
    if let Some(requested) = requested_snapshot_id.filter(|id| !id.trim().is_empty()) {
        if is_pending_pause_for(logger, requested, &action.id)? {
            let finished = logger
                .finish_approval_resume(
                    previous_snapshot_id,
                    claim_token,
                    "completed",
                    now_seconds(),
                )
                .map_err(|error| format!("Could not complete approval resume claim: {error}"))?;
            if !finished {
                return Err("Approval resume claim is no longer owned by this invocation".into());
            }
            return Ok(requested.to_owned());
        }
    }
    let spent = match spent {
        Some(spent) => Some(spent),
        // At least what the run had used at the previous pause.
        None => previous_spent(logger, previous_snapshot_id)?,
    };
    let (snapshot_id, snapshot) = build_approval_snapshot(
        worked_here(logger, previous_snapshot_id)?,
        requested_snapshot_id,
        trace_id,
        history,
        action,
        &source_data,
        &inherited_source_data,
        spent.as_ref(),
    )?;
    let now = now_seconds();
    let payload = serde_json::to_string(&snapshot)
        .map_err(|error| format!("Could not encode reapproval snapshot: {error}"))?;
    let saved = logger
        .save_reapproval_and_finish(
            previous_snapshot_id,
            claim_token,
            &snapshot_id,
            &payload,
            now,
        )
        .map_err(|error| format!("Could not persist reapproval snapshot: {error}"))?;
    if !saved {
        return Err("Approval resume claim is no longer owned by this invocation".into());
    }
    Ok(snapshot_id)
}

/// Whether the paused run of `snapshot_id` worked on this machine: the snapshot of one that did not has an empty
/// fingerprint, and so has the next.
fn worked_here(logger: &SqliteWalLogger, snapshot_id: &str) -> Result<bool, String> {
    let payload = logger
        .get_snapshot(snapshot_id)
        .map_err(|error| format!("Could not load approval snapshot: {error}"))?;
    let hashes = payload
        .and_then(|payload| serde_json::from_str::<Value>(&payload).ok())
        .and_then(|snapshot| {
            serde_json::from_str::<Value>(snapshot["environment_json"].as_str()?).ok()
        })
        .and_then(|environment| Some(environment["file_hashes"].as_object()?.is_empty()));
    Ok(hashes != Some(true))
}

/// The `spent_json` of an approval snapshot, when it is stored and has one.
pub(crate) fn previous_spent(
    logger: &SqliteWalLogger,
    snapshot_id: &str,
) -> Result<Option<RunSpent>, String> {
    let Some(payload) = logger
        .get_snapshot(snapshot_id)
        .map_err(|error| format!("Could not load approval snapshot: {error}"))?
    else {
        return Ok(None);
    };
    let snapshot: Value = serde_json::from_str(&payload)
        .map_err(|error| format!("Invalid approval snapshot JSON: {error}"))?;
    let Some(text) = snapshot.get("spent_json").and_then(Value::as_str) else {
        return Ok(None);
    };
    serde_json::from_str(text)
        .map(Some)
        .map_err(|error| format!("Invalid approval snapshot 'spent_json': {error}"))
}

/// Add host callback outcomes to the persisted conversation using the shared
/// tool-message shape. SDKs pass raw callback outcomes; Rust owns warning and
/// unknown-tool formatting plus history normalization.
pub fn append_resume_action_results(
    history_value: &Value,
    warning: Option<&str>,
    action_results: &[Value],
) -> Result<Vec<ChatMessage>, String> {
    let mut history = serde_json::from_value::<Vec<ChatMessage>>(history_value.clone())
        .map_err(|error| format!("Invalid resumed history: {error}"))?;
    crate::history_shape::object_arguments(&mut history);
    for result in action_results {
        let id = result
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Resume action result is missing id".to_string())?;
        let name = result
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Resume action result is missing name".to_string())?;
        let content = if result
            .get("missing_tool")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            format!("Unknown tool '{name}'")
        } else {
            result
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("Resume action '{id}' is missing content"))?
                .to_owned()
        };
        history.push(ChatMessage {
            role: "tool".into(),
            content: vec![crate::types::MessagePart::text(content)],
            name: Some(name.to_owned()),
            tool_calls: None,
            tool_call_id: Some(id.to_owned()),
        });
    }
    // The results follow their calls directly (every provider requires it): a call of the paused
    // reply that was never run gets its result too, and the warning comes after them.
    crate::history_shape::answer_open_calls(&mut history);
    if let Some(warning) = warning {
        history.push(ChatMessage::user(warning));
    }
    Ok(history)
}

/// Convert raw host callback outputs into the canonical, ordered resume results.
/// The host only reports successful callback outputs; missing registered tools
/// are inferred from the Rust-planned action list here.
pub fn normalize_resume_action_results(
    actions: &[Value],
    callback_results: &[Value],
) -> Result<Vec<Value>, String> {
    let mut by_id = HashMap::with_capacity(callback_results.len());
    for result in callback_results {
        let id = result
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "Resume callback result is missing id".to_string())?;
        let content = result
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Resume callback result '{id}' is missing content"))?;
        if by_id.insert(id.to_owned(), content.to_owned()).is_some() {
            return Err(format!(
                "Duplicate resume callback result for action '{id}'"
            ));
        }
    }

    let mut normalized = Vec::with_capacity(actions.len());
    let mut action_ids = std::collections::HashSet::with_capacity(actions.len());
    for action in actions {
        let id = action
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "Resume plan action is missing id".to_string())?;
        let name = action
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("Resume plan action '{id}' is missing name"))?;
        if !action_ids.insert(id.to_owned()) {
            return Err(format!("Duplicate resume plan action id '{id}'"));
        }
        if let Some(content) = by_id.remove(id) {
            normalized.push(json!({"id": id, "name": name, "content": content}));
        } else {
            normalized.push(json!({"id": id, "name": name, "missing_tool": true}));
        }
    }
    if let Some(unused_id) = by_id.keys().next() {
        return Err(format!(
            "Resume callback result '{unused_id}' has no planned action"
        ));
    }
    Ok(normalized)
}

#[cfg(test)]
mod resume_history_tests {
    use super::{append_resume_action_results, normalize_resume_action_results};
    use serde_json::json;

    #[test]
    fn resume_history_formats_warning_results_and_unknown_tools_in_rust() {
        let history = append_resume_action_results(
            &json!([{"role":"assistant","content":[{"type":"text","text":"Continue"}],"tool_calls":[
                {"id":"call_1","name":"write_file","arguments":{}},
                {"id":"call_2","name":"missing","arguments":{}},
                {"id":"call_3","name":"write_file","arguments":{}}
            ]}]),
            Some("[ENVIRONMENT DRIFT WARNING: 2 files modified.]"),
            &[
                json!({"id":"call_1","name":"write_file","content":"written"}),
                json!({"id":"call_2","name":"missing" ,"missing_tool":true}),
            ],
        )
        .unwrap();
        // The results follow their calls (a call that was never run gets one too) and the warning
        // comes after them, so every provider accepts the history.
        crate::history_shape::check_tool_pairing(&history).unwrap();
        let value = serde_json::to_value(history).unwrap();
        assert_eq!(value[1]["role"], "tool");
        assert_eq!(value[1]["tool_call_id"], "call_1");
        assert_eq!(
            value[1]["content"],
            json!([{"type":"text","text":"written"}])
        );
        assert_eq!(
            value[2]["content"],
            json!([{"type":"text","text":"Unknown tool 'missing'"}])
        );
        assert_eq!(value[3]["tool_call_id"], "call_3");
        assert_eq!(
            value[3]["content"][0]["text"],
            crate::history_shape::UNFINISHED_CALL_RESULT
        );
        assert_eq!(
            value[4]["content"],
            json!([{"type":"text","text":"[ENVIRONMENT DRIFT WARNING: 2 files modified.]"}])
        );
    }

    #[test]
    fn resume_results_follow_rust_plan_and_infer_missing_tools() {
        let actions = vec![
            json!({"id":"call-1","name":"write_file","arguments":{}}),
            json!({"id":"call-2","name":"missing_tool","arguments":{}}),
            json!({"id":"call-3","name":"read_file","arguments":{}}),
        ];
        // Callback completion order is intentionally different from the plan.
        let callbacks = vec![
            json!({"id":"call-3","content":"read"}),
            json!({"id":"call-1","content":"saved"}),
        ];
        let normalized = normalize_resume_action_results(&actions, &callbacks).unwrap();
        assert_eq!(
            normalized[0],
            json!({"id":"call-1","name":"write_file","content":"saved"})
        );
        assert_eq!(
            normalized[1],
            json!({"id":"call-2","name":"missing_tool","missing_tool":true})
        );
        assert_eq!(
            normalized[2],
            json!({"id":"call-3","name":"read_file","content":"read"})
        );
        assert_eq!(normalized.len(), 3);
        assert!(normalize_resume_action_results(
            &actions,
            &[json!({"id":"outside-plan","content":"unexpected"})]
        )
        .is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::{now_seconds, ApprovalResumeSession};
    use crate::persistence::SqliteWalLogger;
    use serde_json::json;

    fn pending_snapshot() -> serde_json::Value {
        json!({
            "snapshot_id": "snap_resume",
            "trace_id": "tr_resume",
            "status": "pending_approval",
            "step_index": 0,
            "history_json": "[]",
            "pending_actions_json": "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]"
        })
    }

    #[test]
    fn environment_drift_is_checked_before_a_resume_claim() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.txt");
        std::fs::write(&source, "before").unwrap();
        let hashes =
            ish_context::capture_environment_fingerprint(dir.path().to_str().unwrap(), 100);
        let logger = SqliteWalLogger::new(dir.path().join("approval-inspect.sqlite")).unwrap();
        let mut snapshot = pending_snapshot();
        snapshot["snapshot_id"] = serde_json::Value::String("snap_inspect".into());
        snapshot["environment_json"] =
            serde_json::Value::String(serde_json::json!({"file_hashes": hashes}).to_string());
        logger
            .save_snapshot("snap_inspect", &snapshot.to_string(), now_seconds())
            .unwrap();
        std::fs::write(source, "after").unwrap();

        let warning = ApprovalResumeSession::inspect(
            &logger,
            "snap_inspect",
            true,
            "warn",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(warning.drift.len(), 1);
        assert!(!warning.blocked);
        assert_eq!(
            warning.warning.as_deref(),
            Some("[ENVIRONMENT DRIFT WARNING: 1 files modified.]")
        );

        let blocked = ApprovalResumeSession::inspect(
            &logger,
            "snap_inspect",
            true,
            "raise",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert!(blocked.blocked);
        assert!(blocked.warning.is_none());
        assert!(logger
            .get_approval_resume_claim("snap_inspect")
            .unwrap()
            .is_none());

        let ignored = ApprovalResumeSession::inspect(
            &logger,
            "snap_inspect",
            false,
            "ignore",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        assert!(ignored.drift.is_empty());
        assert!(ignored.warning.is_none());
    }

    #[test]
    fn resume_session_claims_saves_and_finishes_in_rust() {
        let dir = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new(dir.path().join("approval-resume.sqlite")).unwrap();
        let snapshot = pending_snapshot();
        logger
            .save_snapshot("snap_resume", &snapshot.to_string(), now_seconds())
            .unwrap();
        let (_, revision) = logger
            .get_snapshot_with_revision("snap_resume")
            .unwrap()
            .unwrap();

        let mut session =
            ApprovalResumeSession::begin(logger.clone(), "snap_resume", Some(revision), true, None)
                .unwrap();
        assert_eq!(session.plan.actions.len(), 1);
        assert!(ApprovalResumeSession::begin(
            logger.clone(),
            "snap_resume",
            Some(revision),
            true,
            None,
        )
        .is_err());

        let history = session.plan.history.clone();
        session.save_progress(&history).unwrap();
        assert_eq!(session.revision, revision + 1);
        session.finish().unwrap();
        assert_eq!(
            logger
                .get_approval_resume_claim("snap_resume")
                .unwrap()
                .unwrap()
                .0,
            "completed"
        );
    }

    #[test]
    fn stale_revision_is_rejected_before_claiming() {
        let dir = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new(dir.path().join("approval-stale.sqlite")).unwrap();
        let snapshot = pending_snapshot();
        logger
            .save_snapshot("snap_resume", &snapshot.to_string(), now_seconds())
            .unwrap();
        assert!(
            ApprovalResumeSession::begin(logger.clone(), "snap_resume", Some(99), true, None,)
                .is_err()
        );
        assert!(logger
            .get_approval_resume_claim("snap_resume")
            .unwrap()
            .is_none());
    }
}

/// Build the portable pending-approval snapshot: the conversation (with the
/// assistant message that asked for `action`), the pending action, an
/// environment fingerprint of the working directory, and the source data.
#[allow(clippy::too_many_arguments)] // The members of the snapshot.
fn build_approval_snapshot(
    works_here: bool,
    requested_snapshot_id: Option<&str>,
    trace_id: &str,
    history: &mut Vec<ChatMessage>,
    action: ToolCall,
    source_data: &Value,
    inherited_source_data: &Value,
    spent: Option<&RunSpent>,
) -> Result<(String, Value), String> {
    if !history.iter().any(|message| {
        message.role == "assistant"
            && message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| call.id == action.id))
    }) {
        history.push(ChatMessage {
            role: "assistant".into(),
            content: Vec::new(),
            name: None,
            tool_calls: Some(vec![action.clone()]),
            tool_call_id: None,
        });
    }
    let snapshot_id = requested_snapshot_id
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("snap_{}", uuid::Uuid::new_v4().simple()));
    // Members in key order: a `HashMap` serializes in a different order on every run, and the fingerprint is part of the
    // snapshot a host reads back. Empty when the agent works elsewhere: the files here are not its own.
    let mut file_hashes = std::collections::BTreeMap::new();
    if works_here {
        let base_dir = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into());
        file_hashes.extend(ish_context::capture_environment_fingerprint(&base_dir, 100));
    }
    let mut snapshot = json!({
        "snapshot_id": snapshot_id,
        "trace_id": trace_id,
        "status": "pending_approval",
        "step_index": 0,
        "history_json": serde_json::to_string(history)
            .map_err(|error| format!("Could not encode approval history: {error}"))?,
        "pending_actions_json": serde_json::to_string(&[action])
            .map_err(|error| format!("Could not encode pending action: {error}"))?,
        "environment_json": serde_json::to_string(&json!({
            "file_hashes": file_hashes,
            "timestamp": now_seconds(),
        }))
        .map_err(|error| format!("Could not encode environment fingerprint: {error}"))?,
        "source_data_json": source_data.to_string(),
        "inherited_source_data_json": inherited_source_data.to_string(),
    });
    if let Some(spent) = spent {
        snapshot["spent_json"] = Value::String(
            serde_json::to_string(spent)
                .map_err(|error| format!("Could not encode the run's spend: {error}"))?,
        );
    }
    Ok((snapshot_id, snapshot))
}

/// Persist the first approval pause of a run under `snapshot_id`, so a host can
/// load it with `get_snapshot` and resume it. (Follow-on pauses reached while
/// resuming use [`persist_reapproval`], which also completes the resume claim.)
#[allow(clippy::too_many_arguments)] // The members of the stored pause.
pub fn persist_approval_pause(
    files: &SessionFiles,
    logger: &SqliteWalLogger,
    snapshot_id: &str,
    trace_id: &str,
    mut history: Vec<ChatMessage>,
    action: ToolCall,
    source_data: Value,
    inherited_source_data: Value,
    spent: Option<RunSpent>,
    verifiers: Option<SecretVerifiers>,
) -> Result<(), String> {
    let (snapshot_id, mut snapshot) = build_approval_snapshot(
        matches!(files, SessionFiles::Machine),
        Some(snapshot_id),
        trace_id,
        &mut history,
        action,
        &source_data,
        &inherited_source_data,
        spent.as_ref(),
    )?;
    // in the stored pause only: no error, event or trace gets them
    if let Some(verifiers) = verifiers {
        snapshot[VERIFIERS] = Value::String(verifiers.to_json().to_string());
    }
    let payload = serde_json::to_string(&snapshot)
        .map_err(|error| format!("Could not encode approval snapshot: {error}"))?;
    logger
        .save_snapshot(&snapshot_id, &payload, now_seconds())
        .map_err(|error| format!("Could not persist approval snapshot: {error}"))
}

const VERIFIERS: &str = "secret_verifiers_json";

/// For each placeholder in `written`, the arguments of a call of `tool`, the verifiers that stored
/// pauses hold of it: those of the pauses that asked for this very call, and where none did and
/// `masker` did not issue the placeholder, those of any pause that has one.
pub(crate) fn stored_secret_verifiers(
    logger: &SqliteWalLogger,
    masker: &SecretMasker,
    tool: &str,
    written: &Value,
) -> Result<BTreeMap<String, Vec<SecretVerifiers>>, String> {
    let mut stored = BTreeMap::new();
    for token in secret_tokens_in(written) {
        let (mut of_this_call, mut of_others) = (Vec::new(), Vec::new());
        for payload in logger
            .snapshots_holding(&token)
            .map_err(|error| format!("Could not load approval snapshot: {error}"))?
        {
            let Ok(snapshot) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            let Some(verifiers) = snapshot[VERIFIERS]
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| SecretVerifiers::from_json(&value))
                .filter(|verifiers| verifiers.covers(&token))
            else {
                continue;
            };
            let pending: Vec<ToolCall> = snapshot["pending_actions_json"]
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or_default();
            let asked = pending
                .iter()
                .any(|call| call.name == tool && call.arguments == *written);
            if asked {
                of_this_call.push(verifiers);
            } else {
                of_others.push(verifiers);
            }
        }
        if of_this_call.is_empty() && !masker.has_token(&token) {
            of_this_call = of_others;
        }
        stored.insert(token, of_this_call);
    }
    Ok(stored)
}

/// Whether `snapshot_id` already holds a pending approval pause for the action `action_id`.
fn is_pending_pause_for(
    logger: &SqliteWalLogger,
    snapshot_id: &str,
    action_id: &str,
) -> Result<bool, String> {
    let Some(payload) = logger
        .get_snapshot(snapshot_id)
        .map_err(|error| format!("Could not load approval snapshot: {error}"))?
    else {
        return Ok(false);
    };
    let snapshot: Value = serde_json::from_str(&payload)
        .map_err(|error| format!("Invalid approval snapshot JSON: {error}"))?;
    if snapshot.get("status").and_then(Value::as_str) != Some("pending_approval") {
        return Ok(false);
    }
    let pending: Vec<ToolCall> = snapshot
        .get("pending_actions_json")
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    Ok(pending.iter().any(|call| call.id == action_id))
}

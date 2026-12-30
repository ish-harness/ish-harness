use crate::types::{object_arguments, ChatMessage, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Return the first run-scoped approval for an exact tool name and argument
/// object. Callers remove the returned entry so an approval authorizes one
/// matching invocation, consistent across SDK adapters.
pub fn approved_action_index(
    approved_actions: &[Value],
    tool_name: &str,
    arguments: &Value,
) -> Option<usize> {
    approved_actions.iter().position(|action| {
        action.get("name").and_then(Value::as_str) == Some(tool_name)
            && action.get("arguments") == Some(arguments)
    })
}

/// Validate run-scoped approvals before adapters consume them. The host may
/// match approvals to Python callbacks, but the entry contract is portable.
pub fn validate_approved_actions(approved_actions: &[Value]) -> Result<(), String> {
    for action in approved_actions {
        if !action.is_object()
            || !action
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
            || !action.get("arguments").is_some_and(Value::is_object)
        {
            return Err(
                "approved_actions entries require a string name and object arguments".into(),
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResumeAction {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub intent_id: String,
    pub idempotency_key: String,
}

/// What a run paused for approval had used of its budgets, and the caps it ran under. The approval
/// error's details, the snapshot (`spent_json`) and the resume plan carry it; given back as the
/// resumed run's `spent`, that run counts on from here and cannot exceed the original caps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSpent {
    /// Model turns taken, the one that asked for the paused call included.
    pub turns: u64,
    /// Tool calls made, the paused one included.
    pub tool_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    /// False when some call had no known price, so `cost_usd` leaves it out.
    pub cost_estimate_complete: bool,
    /// Time the run took, without the time it waited for the approval.
    pub duration_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
}

impl RunSpent {
    /// Read a `spent` value. Its amounts must be amounts: finite and not negative.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let spent: Self =
            serde_json::from_value(value.clone()).map_err(|error| format!("spent: {error}"))?;
        for (name, amount) in [
            ("cost_usd", Some(spent.cost_usd)),
            ("duration_ms", Some(spent.duration_ms)),
            ("max_cost_usd", spent.max_cost_usd),
        ] {
            if amount.is_some_and(|amount| !amount.is_finite() || amount < 0.0) {
                return Err(format!("spent.{name} must be a non-negative number"));
            }
        }
        Ok(spent)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentResumePlan {
    pub snapshot_id: String,
    pub trace_id: String,
    pub history: Vec<ChatMessage>,
    pub actions: Vec<ResumeAction>,
    pub approved: bool,
    pub status: String,
    pub step_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_handles: Option<Vec<String>>,
    /// What the paused run had used: the resumed run's `spent`. Absent when the snapshot has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent: Option<RunSpent>,
}

fn snapshot_array<T>(snapshot: &Value, json_key: &str, value_key: &str) -> Result<Vec<T>, String>
where
    T: for<'de> Deserialize<'de>,
{
    if let Some(raw) = snapshot.get(json_key).and_then(Value::as_str) {
        return serde_json::from_str(raw)
            .map_err(|error| format!("Invalid approval snapshot '{json_key}': {error}"));
    }
    if let Some(value) = snapshot.get(value_key) {
        return serde_json::from_value(value.clone())
            .map_err(|error| format!("Invalid approval snapshot '{value_key}': {error}"));
    }
    Ok(Vec::new())
}

/// Whether a snapshot in this `status` may be resumed.
pub fn is_resumable_status(status: &str) -> bool {
    matches!(
        status,
        "pending_approval" | "pending_async_job" | "pending_event" | "resumed"
    )
}

/// Build the portable plan for continuing an agent run paused for human
/// approval. Rust validates the persisted state and owns denial, action
/// identity, and replay-key semantics; the host binding invokes language-native
/// callbacks and supplies their results to the runner.
pub fn plan_agent_resume(
    snapshot: &Value,
    approved: bool,
    feedback: Option<&str>,
) -> Result<AgentResumePlan, String> {
    let snapshot_id = snapshot
        .get("snapshot_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Approval snapshot is missing snapshot_id".to_string())?;
    let status = snapshot
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Approval snapshot '{snapshot_id}' is missing status"))?;
    if !is_resumable_status(status) {
        return Err(format!(
            "Approval snapshot '{snapshot_id}' is '{status}', not resumable"
        ));
    }

    let mut history: Vec<ChatMessage> = snapshot_array(snapshot, "history_json", "history")?;
    // (a snapshot of an earlier version may hold text; the pending actions are refused below, never rewritten)
    object_arguments(&mut history);
    let pending: Vec<ToolCall> =
        snapshot_array(snapshot, "pending_actions_json", "pending_actions")?;
    if pending.is_empty() {
        return Err("Approval snapshot contains no pending actions".into());
    }
    let completed_action_ids: std::collections::HashSet<String> = history
        .iter()
        .filter(|message| message.role == "tool")
        .filter_map(|message| message.tool_call_id.clone())
        .collect();
    let mut seen_ids = std::collections::HashSet::new();
    let mut actions = Vec::with_capacity(pending.len());
    for action in pending {
        if action.id.is_empty() || action.name.is_empty() {
            return Err("Approval snapshot contains an action without an id or name".into());
        }
        if !action.arguments.is_object() {
            return Err(format!(
                "Approval action '{}' arguments must be a JSON object",
                action.id
            ));
        }
        if !seen_ids.insert(action.id.clone()) {
            return Err(format!(
                "Approval snapshot contains duplicate action id '{}'",
                action.id
            ));
        }
        if completed_action_ids.contains(&action.id) {
            continue;
        }
        let intent_id = format!("approval:{snapshot_id}:{}", action.id);
        actions.push(ResumeAction {
            id: action.id,
            name: action.name,
            arguments: action.arguments,
            idempotency_key: intent_id.clone(),
            intent_id,
        });
    }

    if !approved {
        let reason = feedback
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("Approval denied")
            .to_string();
        for action in &actions {
            history.push(ChatMessage {
                role: "tool".into(),
                content: vec![crate::types::MessagePart::text(format!(
                    "Action rejected: {reason}"
                ))],
                name: Some(action.name.clone()),
                tool_calls: None,
                tool_call_id: Some(action.id.clone()),
            });
        }
        actions.clear();
    }

    // Handles that cannot be read are refused: a run resumed without them would not see the data it was given.
    let handles = |member: &str, value: Result<Vec<String>, serde_json::Error>| {
        value.map_err(|error| format!("Invalid approval snapshot '{member}': {error}"))
    };
    let given = |member: &str| snapshot.get(member).filter(|value| !value.is_null());
    let data_handles = match (given("data_handles"), given("data_handles_json")) {
        (Some(list), _) => Some(handles(
            "data_handles",
            serde_json::from_value(list.clone()),
        )?),
        (None, Some(Value::String(text))) => {
            Some(handles("data_handles_json", serde_json::from_str(text))?)
        }
        (None, Some(_)) => {
            return Err("Invalid approval snapshot 'data_handles_json': it is not a string".into())
        }
        (None, None) => None,
    };

    let spent = match snapshot.get("spent_json").and_then(Value::as_str) {
        None => None,
        Some(text) => Some(
            serde_json::from_str(text)
                .map_err(|error| error.to_string())
                .and_then(|value| RunSpent::parse(&value))
                .map_err(|error| format!("Invalid approval snapshot 'spent_json': {error}"))?,
        ),
    };

    Ok(AgentResumePlan {
        snapshot_id: snapshot_id.to_string(),
        trace_id: snapshot
            .get("trace_id")
            .and_then(Value::as_str)
            .unwrap_or("tr_default")
            .to_string(),
        history,
        actions,
        approved,
        status: "resumed".into(),
        step_index: (snapshot
            .get("step_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize)
            .saturating_add(usize::from(matches!(
                status,
                "pending_approval" | "pending_async_job" | "pending_event"
            ))),
        data_handles,
        spent,
    })
}

pub fn plan_agent_resume_json(
    snapshot_json: &str,
    approved: bool,
    feedback: Option<&str>,
) -> Result<Value, String> {
    let snapshot: Value = serde_json::from_str(snapshot_json)
        .map_err(|error| format!("Invalid approval snapshot JSON: {error}"))?;
    serde_json::to_value(plan_agent_resume(&snapshot, approved, feedback)?)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(status: &str) -> Value {
        json!({
            "snapshot_id": "snap_1",
            "trace_id": "tr_1",
            "status": status,
            "step_index": 4,
            "history_json": r#"[{"role":"user","content":[{"type":"text","text":"do it"}]}]"#,
            "pending_actions_json": r#"[{"id":"call_1","name":"write_file","arguments":{"path":"x"}}]"#
        })
    }

    #[test]
    fn data_handles_that_cannot_be_read_are_refused() {
        for (member, value) in [
            ("data_handles", json!("$DATA:a")),
            ("data_handles", json!(["$DATA:a", 2])),
            ("data_handles_json", json!("not json")),
            ("data_handles_json", json!(["$DATA:a"])),
        ] {
            let mut suspended = snapshot("pending_approval");
            suspended[member] = value;
            let error = plan_agent_resume(&suspended, true, None).unwrap_err();
            assert!(error.contains(member), "{error}");
        }
        let mut none = snapshot("pending_approval");
        none["data_handles"] = json!(null);
        assert_eq!(
            plan_agent_resume(&none, true, None).unwrap().data_handles,
            None
        );
    }

    #[test]
    fn approved_actions_require_name_and_object_arguments() {
        assert!(validate_approved_actions(&[
            json!({"name":"write_file", "arguments":{"path":"x"}})
        ])
        .is_ok());
        for invalid in [
            json!(null),
            json!({"name": 2, "arguments": {}}),
            json!({"name":"x", "arguments": []}),
        ] {
            assert_eq!(
                validate_approved_actions(&[invalid]).unwrap_err(),
                "approved_actions entries require a string name and object arguments"
            );
        }
    }

    #[test]
    fn approved_resume_plan_uses_stable_side_effect_identity() {
        let plan = plan_agent_resume(&snapshot("pending_approval"), true, None).unwrap();
        assert_eq!(plan.trace_id, "tr_1");
        assert_eq!(plan.step_index, 5);
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].intent_id, "approval:snap_1:call_1");
        assert_eq!(plan.actions[0].idempotency_key, "approval:snap_1:call_1");
        assert_eq!(plan.history.len(), 1);
    }

    #[test]
    fn rejected_resume_plan_appends_tool_result_without_host_execution() {
        let plan = plan_agent_resume(&snapshot("pending_approval"), false, Some("not authorized"))
            .unwrap();
        assert!(plan.actions.is_empty());
        assert_eq!(plan.history.len(), 2);
        assert_eq!(plan.history[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(plan.history[1].text(), "Action rejected: not authorized");
    }

    #[test]
    fn consumed_or_malformed_resume_state_fails_closed() {
        let mut resumed = snapshot("resumed");
        resumed["history_json"] = json!(
            r#"[{"role":"tool","tool_call_id":"call_1","name":"write_file","content":[{"type":"text","text":"done"}]}]"#
        );
        let resumed_plan = plan_agent_resume(&resumed, true, None).unwrap();
        assert!(resumed_plan.actions.is_empty());
        assert_eq!(resumed_plan.history.len(), 1);
        assert_eq!(resumed_plan.step_index, 4);
        assert!(plan_agent_resume(&snapshot("completed"), true, None)
            .unwrap_err()
            .contains("not resumable"));
        let mut invalid = snapshot("pending_approval");
        invalid["pending_actions_json"] = json!("not json");
        assert!(plan_agent_resume(&invalid, true, None)
            .unwrap_err()
            .contains("Invalid approval snapshot"));
    }

    #[test]
    fn hibernation_suspension_supports_async_job_and_event_with_data_handles() {
        let mut job_snap = snapshot("pending_async_job");
        job_snap["data_handles"] = json!(["$DATA:reg1", "$DATA:reg2"]);
        let job_plan = plan_agent_resume(&job_snap, true, None).unwrap();
        assert_eq!(job_plan.status, "resumed");
        assert_eq!(job_plan.step_index, 5);
        assert_eq!(
            job_plan.data_handles,
            Some(vec!["$DATA:reg1".into(), "$DATA:reg2".into()])
        );

        let mut event_snap = snapshot("pending_event");
        event_snap["data_handles_json"] = json!(r#"["$DATA:event_payload"]"#);
        let event_plan = plan_agent_resume(&event_snap, true, None).unwrap();
        assert_eq!(event_plan.status, "resumed");
        assert_eq!(event_plan.step_index, 5);
        assert_eq!(
            event_plan.data_handles,
            Some(vec!["$DATA:event_payload".into()])
        );
    }
}

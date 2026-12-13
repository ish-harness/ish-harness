//! Ordered callback sequences with Rust-owned durable step policy.

use crate::{step_replay_key, DurableStepOutcome, DurableStepStore};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

/// Invocation positions for one workflow run or host workflow instance.
#[derive(Default)]
pub struct WorkflowStepPositions {
    positions: BTreeMap<Option<String>, usize>,
}

impl WorkflowStepPositions {
    /// Allocate the next zero-based position for this step name.
    pub fn next_position(&mut self, step_name: Option<&str>) -> usize {
        let position = self
            .positions
            .entry(step_name.map(str::to_owned))
            .or_default();
        let next = *position;
        *position = position.saturating_add(1);
        next
    }
}

/// A host callback registered for one step in an ordered workflow sequence.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowSequenceStep {
    /// The durable identity and user-visible step name. Names may repeat.
    pub name: String,
    /// Opaque host callback key. Rust passes this back unchanged.
    pub handler_id: String,
    /// Whether the step participates in durable replay and approval state.
    pub durable: bool,
    #[serde(default)]
    pub requires_approval: bool,
    #[serde(default)]
    pub retries: usize,
    #[serde(default = "default_backoff_seconds")]
    pub backoff_seconds: f64,
    #[serde(default = "default_backoff_factor")]
    pub backoff_factor: f64,
}

fn default_backoff_seconds() -> f64 {
    0.5
}

fn default_backoff_factor() -> f64 {
    2.0
}

/// Parse the `steps` of a sequence request as hosts send them: an option given as `null` is unset
/// (its default applies) and a step without a name (`null` or missing) is named `step_<index>`.
pub fn sequence_steps_from_json(steps: Value) -> Result<Vec<WorkflowSequenceStep>, String> {
    let Value::Array(items) = steps else {
        return Err("Invalid workflow sequence: steps must be an array".into());
    };
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let mut step = match item {
                Value::Object(fields) => fields
                    .into_iter()
                    .filter(|(_, value)| !value.is_null())
                    .collect::<serde_json::Map<String, Value>>(),
                other => {
                    return serde_json::from_value(other)
                        .map_err(|error| format!("Invalid workflow sequence: {error}"))
                }
            };
            step.entry("name")
                .or_insert_with(|| Value::String(format!("step_{index}")));
            serde_json::from_value(Value::Object(step))
                .map_err(|error| format!("Invalid workflow sequence: {error}"))
        })
        .collect()
}

/// The initial state of a workflow run: `state` with the host's keyword `overrides` merged over it
/// when both are objects. Without overrides (absent, `null` or empty) the state is unchanged.
pub fn merge_state_overrides(state: Value, overrides: Option<&Value>) -> Value {
    match (state, overrides) {
        (Value::Object(mut fields), Some(Value::Object(extra))) => {
            fields.extend(
                extra
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            Value::Object(fields)
        }
        (state, _) => state,
    }
}

/// Final result of executing an ordered workflow sequence.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkflowSequenceOutcome {
    Completed {
        output: Value,
    },
    PendingApproval {
        snapshot_id: String,
        step_name: String,
        state: Value,
        /// The approval request every SDK raises as-is: `{"reason", "snapshot_id", "action":
        /// {"name", "arguments"}}`, see [`sequence_step_approval`].
        #[serde(default)]
        approval: Value,
    },
}

/// The approval request of a sequence step paused for manual approval: the reason text, the
/// snapshot to resume and the action (the step as a tool call without arguments).
pub fn sequence_step_approval(step_name: &str, snapshot_id: &str) -> Value {
    json!({
        "reason": format!("Workflow step '{step_name}' requires manual approval."),
        "snapshot_id": snapshot_id,
        "action": {"name": step_name, "arguments": {}},
    })
}

/// Host callback bridge. The Rust sequence engine owns ordering and step policy.
#[async_trait]
pub trait WorkflowSequenceHandler: Send + Sync {
    async fn execute(&self, handler_id: &str, state: Value) -> Result<Value, String>;
}

struct NamedSequenceStep<'a> {
    handler_id: &'a str,
    handler: &'a dyn WorkflowSequenceHandler,
}

#[async_trait]
impl crate::StepFn for NamedSequenceStep<'_> {
    async fn execute(&self, persisted_input: Value) -> Result<Value, String> {
        let state = persisted_input
            .get("args")
            .and_then(Value::as_array)
            .and_then(|args| args.first())
            .cloned()
            .ok_or_else(|| "workflow sequence step input is missing args[0]".to_string())?;
        self.handler.execute(self.handler_id, state).await
    }
}

/// Run ordered callback steps while Rust owns state threading, stable replay
/// keys, retries, approvals, and durable completion. Non-durable steps are
/// used for legacy plain callbacks that never opted into `StepPrimitive`.
pub async fn run_sequence(
    store: &dyn DurableStepStore,
    workflow_id: &str,
    state: Value,
    steps: &[WorkflowSequenceStep],
    handler: &dyn WorkflowSequenceHandler,
) -> Result<WorkflowSequenceOutcome, String> {
    run_sequence_cancelable(store, workflow_id, state, steps, handler, None).await
}

/// The error of a sequence run whose cancellation token was cancelled.
const SEQUENCE_CANCELLED_ERROR: &str = "workflow sequence cancelled";

/// Cancellation-aware form of [`run_sequence`]. Cancellation is observed at
/// step boundaries and by the durable step retry state machine; a run cancelled
/// while a step ran fails with "workflow sequence cancelled" even when that step failed.
pub async fn run_sequence_cancelable(
    store: &dyn DurableStepStore,
    workflow_id: &str,
    mut state: Value,
    steps: &[WorkflowSequenceStep],
    handler: &dyn WorkflowSequenceHandler,
    cancellation: Option<CancellationToken>,
) -> Result<WorkflowSequenceOutcome, String> {
    if !state.is_object() {
        return Err("workflow sequence initial state must be a JSON object".into());
    }

    // A step that fails while the run is cancelled (abandoned at the cancel, or it cancelled the
    // run itself) fails the run as cancelled: whether it finished before Rust noticed is a race.
    let cancelled = || {
        cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    };
    let run_error = |error: String| {
        if cancelled() {
            SEQUENCE_CANCELLED_ERROR.to_string()
        } else {
            error
        }
    };
    let mut positions = WorkflowStepPositions::default();
    for step in steps {
        if cancelled() {
            return Err(SEQUENCE_CANCELLED_ERROR.into());
        }
        if step.durable {
            let position = positions.next_position(Some(&step.name));
            let persisted_input = json!({"args": [state.clone()], "kwargs": {}});
            let input_json = serde_json::to_string(&persisted_input).map_err(|error| {
                format!("workflow sequence input serialization failed: {error}")
            })?;
            let step_key = step_replay_key(&step.name, position, &input_json)?;
            let callback = NamedSequenceStep {
                handler_id: &step.handler_id,
                handler,
            };
            let outcome: DurableStepOutcome = crate::run_durable_step_with_store_cancelable(
                store,
                workflow_id,
                &step.name,
                &step_key,
                persisted_input,
                step.requires_approval,
                step.retries,
                step.backoff_seconds,
                step.backoff_factor,
                &callback,
                cancellation.clone(),
            )
            .await
            .map_err(run_error)?;
            if outcome.status == "pending_approval" {
                let snapshot_id = outcome.snapshot_id.unwrap_or_default();
                return Ok(WorkflowSequenceOutcome::PendingApproval {
                    approval: sequence_step_approval(&step.name, &snapshot_id),
                    snapshot_id,
                    step_name: step.name.clone(),
                    state,
                });
            }
            state = outcome.output.unwrap_or(Value::Null);
        } else {
            state = handler
                .execute(&step.handler_id, state)
                .await
                .map_err(run_error)?;
        }
    }

    Ok(WorkflowSequenceOutcome::Completed { output: state })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::SqliteWalLogger;
    use std::sync::Mutex;

    struct TestHandler {
        calls: Mutex<BTreeMap<String, usize>>,
        fail_first: bool,
    }

    impl TestHandler {
        fn new(fail_first: bool) -> Self {
            Self {
                calls: Mutex::new(BTreeMap::new()),
                fail_first,
            }
        }

        fn count(&self, handler_id: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .get(handler_id)
                .copied()
                .unwrap_or(0)
        }
    }

    #[async_trait]
    impl WorkflowSequenceHandler for TestHandler {
        async fn execute(&self, handler_id: &str, state: Value) -> Result<Value, String> {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                let count = calls.entry(handler_id.to_string()).or_default();
                *count += 1;
                *count
            };
            if self.fail_first && handler_id == "retry" && call == 1 {
                return Err("retry once".into());
            }
            if handler_id == "first" || handler_id == "second" {
                let value = state.get("value").and_then(Value::as_i64).unwrap_or(0);
                return Ok(json!({"value": value + 1}));
            }
            Ok(json!({"handler": handler_id, "state": state}))
        }
    }

    fn durable_step(name: &str, handler_id: &str) -> WorkflowSequenceStep {
        WorkflowSequenceStep {
            name: name.into(),
            handler_id: handler_id.into(),
            durable: true,
            requires_approval: false,
            retries: 0,
            backoff_seconds: 0.0,
            backoff_factor: 1.0,
        }
    }

    #[test]
    fn host_steps_drop_null_options_and_default_names_by_position() {
        let steps = sequence_steps_from_json(json!([
            {"name": null, "handler_id": "0", "durable": false, "retries": null},
            {"name": "charge", "handler_id": "1", "durable": true, "requires_approval": true,
             "retries": 2, "backoff_seconds": null, "backoff_factor": 3.0},
        ]))
        .unwrap();
        assert_eq!(steps[0].name, "step_0");
        assert_eq!(steps[0].retries, 0);
        assert_eq!(steps[1].name, "charge");
        assert!(steps[1].requires_approval);
        assert_eq!(steps[1].retries, 2);
        assert_eq!(steps[1].backoff_seconds, 0.5);
        assert_eq!(steps[1].backoff_factor, 3.0);
        assert!(sequence_steps_from_json(json!({})).is_err());
        assert!(sequence_steps_from_json(json!([{"name": "x"}])).is_err());
    }

    #[test]
    fn state_overrides_merge_over_object_states_only() {
        let merged = merge_state_overrides(json!({"a": 1, "b": 2}), Some(&json!({"b": 3})));
        assert_eq!(merged, json!({"a": 1, "b": 3}));
        assert_eq!(
            merge_state_overrides(json!({"a": 1}), None),
            json!({"a": 1})
        );
        assert_eq!(
            merge_state_overrides(json!({"a": 1}), Some(&Value::Null)),
            json!({"a": 1})
        );
        assert_eq!(
            merge_state_overrides(json!([1]), Some(&json!({"b": 3}))),
            json!([1])
        );
    }

    #[tokio::test]
    async fn sequence_replays_completed_steps_without_reinvoking_callbacks() {
        let store = SqliteWalLogger::in_memory().unwrap();
        let handler = TestHandler::new(false);
        let steps = [durable_step("count", "count")];
        let first = run_sequence(
            &store,
            "sequence-replay",
            json!({"value": 1}),
            &steps,
            &handler,
        )
        .await
        .unwrap();
        let replay = run_sequence(
            &store,
            "sequence-replay",
            json!({"value": 1}),
            &steps,
            &handler,
        )
        .await
        .unwrap();
        assert_eq!(first, replay);
        assert_eq!(handler.count("count"), 1);
    }

    #[tokio::test]
    async fn sequence_preserves_retry_approval_and_duplicate_name_positions() {
        let store = SqliteWalLogger::in_memory().unwrap();
        let handler = TestHandler::new(true);
        let mut retry = durable_step("retry-step", "retry");
        retry.retries = 1;
        let retry_result = run_sequence(
            &store,
            "sequence-retry",
            json!({"value": 0}),
            &[retry],
            &handler,
        )
        .await
        .unwrap();
        assert!(matches!(
            retry_result,
            WorkflowSequenceOutcome::Completed { .. }
        ));
        assert_eq!(handler.count("retry"), 2);

        let mut approval = durable_step("approval-step", "approval");
        approval.requires_approval = true;
        let pending = run_sequence(
            &store,
            "sequence-approval",
            json!({"value": 0}),
            &[approval.clone()],
            &handler,
        )
        .await
        .unwrap();
        let WorkflowSequenceOutcome::PendingApproval {
            snapshot_id,
            approval: approval_request,
            ..
        } = pending
        else {
            panic!("approval step should pause before invoking its callback")
        };
        assert_eq!(
            approval_request,
            json!({
                "reason": "Workflow step 'approval-step' requires manual approval.",
                "snapshot_id": snapshot_id,
                "action": {"name": "approval-step", "arguments": {}},
            })
        );
        assert_eq!(handler.count("approval"), 0);
        crate::approve_durable_step(&store, &snapshot_id).unwrap();
        let resumed = run_sequence(
            &store,
            "sequence-approval",
            json!({"value": 0}),
            &[approval],
            &handler,
        )
        .await
        .unwrap();
        assert!(matches!(resumed, WorkflowSequenceOutcome::Completed { .. }));
        assert_eq!(handler.count("approval"), 1);

        let repeated = [
            durable_step("duplicate", "first"),
            durable_step("duplicate", "second"),
        ];
        let output = run_sequence(
            &store,
            "sequence-repeated-name",
            json!({"value": 0}),
            &repeated,
            &handler,
        )
        .await
        .unwrap();
        assert_eq!(
            output,
            WorkflowSequenceOutcome::Completed {
                output: json!({"value": 2})
            }
        );
        assert_eq!(handler.count("first"), 1);
        assert_eq!(handler.count("second"), 1);
        let replay = run_sequence(
            &store,
            "sequence-repeated-name",
            json!({"value": 0}),
            &repeated,
            &handler,
        )
        .await
        .unwrap();
        assert_eq!(replay, output);
        assert_eq!(handler.count("first"), 1);
        assert_eq!(handler.count("second"), 1);
    }

    #[tokio::test]
    async fn sequence_runs_non_durable_host_callbacks_without_claims() {
        let store = SqliteWalLogger::in_memory().unwrap();
        let handler = TestHandler::new(false);
        let mut step = durable_step("plain", "plain");
        step.durable = false;
        let first = run_sequence(
            &store,
            "sequence-plain",
            json!({}),
            &[step.clone()],
            &handler,
        )
        .await
        .unwrap();
        let second = run_sequence(&store, "sequence-plain", json!({}), &[step], &handler)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(handler.count("plain"), 2);
        let claims = store.get_workflow_step_claims("sequence-plain").unwrap();
        assert!(claims.is_empty());
    }

    /// Cancels its token and fails, as a host step Rust abandoned at the cancel.
    struct CancelThenFail(CancellationToken);

    #[async_trait]
    impl WorkflowSequenceHandler for CancelThenFail {
        async fn execute(&self, _handler_id: &str, _state: Value) -> Result<Value, String> {
            self.0.cancel();
            Err("operation cancelled".into())
        }
    }

    #[tokio::test]
    async fn a_step_that_fails_after_the_cancel_fails_the_sequence_as_cancelled() {
        let store = SqliteWalLogger::in_memory().unwrap();
        for durable in [true, false] {
            let token = CancellationToken::new();
            let mut step = durable_step("cancel", "cancel");
            step.durable = durable;
            let error = run_sequence_cancelable(
                &store,
                &format!("sequence-cancel-{durable}"),
                json!({}),
                &[step],
                &CancelThenFail(token.clone()),
                Some(token),
            )
            .await
            .unwrap_err();
            assert_eq!(error, SEQUENCE_CANCELLED_ERROR);
        }
    }
}

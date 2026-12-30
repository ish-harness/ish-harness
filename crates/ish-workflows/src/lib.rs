pub(crate) use ish_storage::wal as persistence;

pub mod fork_join;
mod graph;
pub mod nodes;
pub mod saga;
pub mod sequence;
pub mod step_store;
pub use sequence::{
    merge_state_overrides, run_sequence, run_sequence_cancelable, sequence_step_approval,
    sequence_steps_from_json, WorkflowSequenceHandler, WorkflowSequenceOutcome,
    WorkflowSequenceStep,
};
pub use step_store::DurableStepStore;

use graph::DEFAULT_GRAPH_MAX_STEPS;
pub use graph::{
    Condition, ConditionOp, ConditionalBranch, ConditionalEdges, GraphNode, GraphNodeKind,
    StateReducer, StepHandler, WorkflowGraph, WorkflowRunOutcome, GRAPH_CANCELLED_ERROR,
};

use crate::persistence::SqliteWalLogger;
use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum WorkflowStepDecision {
    Replay { output: Option<Value> },
    PendingApproval,
    Unresolved { status: String },
    Execute,
}

/// Make the replay and approval decision for a step independently of the
/// persistence backend. Custom language persistence adapters use this same
/// policy as the native SQLite path.
pub fn decide_step(
    status: Option<&str>,
    stored_input: Option<&Value>,
    stored_output: Option<&Value>,
    current_input: &Value,
    requires_approval: bool,
) -> WorkflowStepDecision {
    let same_input = stored_input == Some(current_input);
    if let Some(status @ ("running" | "uncertain" | "interrupted")) = status {
        return WorkflowStepDecision::Unresolved {
            status: status.to_string(),
        };
    }
    if status == Some("completed") && same_input {
        return WorkflowStepDecision::Replay {
            output: stored_output.cloned(),
        };
    }
    let approved_for_same_input = status == Some("approved") && same_input;
    if requires_approval && !approved_for_same_input {
        WorkflowStepDecision::PendingApproval
    } else {
        WorkflowStepDecision::Execute
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    max_attempts: usize,
    initial_delay_seconds: f64,
    backoff_factor: f64,
}

impl RetryPolicy {
    pub fn new(retries: usize, backoff_seconds: f64, backoff_factor: f64) -> Self {
        Self {
            max_attempts: retries.saturating_add(1).max(1),
            initial_delay_seconds: if backoff_seconds.is_finite() {
                backoff_seconds.clamp(0.0, 60.0)
            } else {
                0.0
            },
            backoff_factor: if backoff_factor.is_finite() {
                backoff_factor.max(0.0)
            } else {
                0.0
            },
        }
    }

    /// `failed_attempt` is one-based; returns no delay after the final try.
    pub fn delay_after_failure(&self, failed_attempt: usize) -> Option<f64> {
        if failed_attempt >= self.max_attempts {
            return None;
        }
        let exponent = failed_attempt.saturating_sub(1).min(1024) as i32;
        let delay = self.initial_delay_seconds * self.backoff_factor.powi(exponent);
        Some(if delay.is_finite() {
            delay.clamp(0.0, 60.0)
        } else {
            60.0
        })
    }

    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }
}

/// Build a stable replay key from the step identity, invocation position and
/// canonicalized input. The binding decides when to invoke a step; Rust owns
/// the identity rule shared by all language SDKs.
pub fn step_replay_key(name: &str, position: usize, input_json: &str) -> Result<String, String> {
    let input: Value = serde_json::from_str(input_json)
        .map_err(|e| format!("invalid workflow step input: {e}"))?;
    let canonical = ish_data_plane::canonical_json::to_vec(&input).map_err(|e| e.to_string())?;
    let digest = Sha256::digest(canonical);
    Ok(format!(
        "{}#{}:{}",
        name,
        position,
        hex::encode(&digest[..8])
    ))
}

/// Build the per-invocation memoization identity for a workflow step.
///
/// Unlike a caller-provided replay key, this identity also binds the in-memory
/// cache to canonical JSON input. Reusing an explicit `step_key` with changed
/// arguments must never return a result from an earlier call in the same run.
pub fn step_execution_cache_key(
    name: &str,
    step_key: &str,
    input_json: &str,
) -> Result<String, String> {
    let input: Value = serde_json::from_str(input_json)
        .map_err(|e| format!("invalid workflow step input: {e}"))?;
    let canonical = ish_data_plane::canonical_json::to_vec(&(name, step_key, input))
        .map_err(|e| e.to_string())?;
    let digest = Sha256::digest(canonical);
    Ok(format!(
        "workflow_step_cache_v1:{}",
        hex::encode(&digest[..16])
    ))
}

/// Compare serialized workflow inputs using JSON value semantics instead of
/// language-specific string formatting or map ordering.
pub fn step_input_matches(stored_json: &str, current_json: &str) -> Result<bool, String> {
    let stored: Value = serde_json::from_str(stored_json)
        .map_err(|e| format!("invalid stored workflow input: {e}"))?;
    let current: Value = serde_json::from_str(current_json)
        .map_err(|e| format!("invalid workflow step input: {e}"))?;
    Ok(stored == current)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DurableStepOutcome {
    pub status: String,
    pub output: Option<Value>,
    pub snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Shared Rust preflight result for a host-callback durable step.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DurableStepPreparation {
    Replay {
        output: Option<Value>,
        snapshot_id: Option<String>,
    },
    PendingApproval {
        snapshot_id: String,
    },
    Execute {
        input: Value,
    },
}

/// Approve a persisted step only while it is awaiting approval. Reusing the
/// snapshot identity keeps replay tied to its original input.
pub fn approve_durable_step(logger: &SqliteWalLogger, snapshot_id: &str) -> Result<(), String> {
    let record = logger
        .get_step_snapshot(snapshot_id)
        .map_err(|e| format!("Workflow approval lookup failed: {e}"))?
        .ok_or_else(|| format!("Workflow approval snapshot '{snapshot_id}' was not found"))?;
    if record.status != "pending_approval" {
        return Err(format!(
            "Workflow snapshot '{snapshot_id}' is '{}', not pending approval",
            record.status
        ));
    }
    logger
        .save_step_snapshot(
            &record.snapshot_id,
            &record.workflow_id,
            &record.step_name,
            record.step_key.as_deref(),
            "approved",
            record.input_json.as_deref(),
            record.output_json.as_deref(),
            record.error.as_deref(),
            record.duration_ms,
            now_seconds(),
        )
        .map_err(|e| format!("Workflow approval update failed: {e}"))
}

/// Reject a persisted step only while it is awaiting approval. Feedback is
/// recorded as the durable step error so every SDK observes the same outcome.
pub fn reject_durable_step(
    logger: &SqliteWalLogger,
    snapshot_id: &str,
    feedback: Option<&str>,
) -> Result<(), String> {
    let record = logger
        .get_step_snapshot(snapshot_id)
        .map_err(|e| format!("Workflow rejection lookup failed: {e}"))?
        .ok_or_else(|| format!("Workflow approval snapshot '{snapshot_id}' was not found"))?;
    if record.status != "pending_approval" {
        return Err(format!(
            "Workflow snapshot '{snapshot_id}' is '{}', not pending approval",
            record.status
        ));
    }
    let error = feedback
        .filter(|value| !value.is_empty())
        .unwrap_or("Approval denied");
    logger
        .save_step_snapshot(
            &record.snapshot_id,
            &record.workflow_id,
            &record.step_name,
            record.step_key.as_deref(),
            "rejected",
            record.input_json.as_deref(),
            record.output_json.as_deref(),
            Some(error),
            record.duration_ms,
            now_seconds(),
        )
        .map_err(|e| format!("Workflow rejection update failed: {e}"))
}

/// What a claim may be resolved with, whatever the store holds.
pub fn check_claim_resolution(
    resolution: &str,
    output: Option<&Value>,
    process_stopped: bool,
    safe_to_retry: bool,
) -> Result<(), String> {
    if !process_stopped {
        return Err(
            "claim resolution requires confirmation that the original process has stopped".into(),
        );
    }
    if resolution == "retry" && !safe_to_retry {
        return Err(
            "retry resolution requires safe_to_retry=true after external reconciliation".into(),
        );
    }
    if resolution == "completed" && output.is_none() {
        return Err("completed resolution requires an output value".into());
    }
    if !matches!(resolution, "retry" | "completed") {
        return Err(format!(
            "Unsupported workflow claim resolution '{resolution}'"
        ));
    }
    Ok(())
}

/// Resolve a crash-ambiguous workflow execution after inspecting its external
/// effects. Retrying requires explicit caller confirmation; completed
/// reconciliation writes a replayable snapshot atomically with the claim.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_workflow_step_claim(
    logger: &SqliteWalLogger,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    resolution: &str,
    output: Option<Value>,
    process_stopped: bool,
    safe_to_retry: bool,
) -> Result<Option<String>, String> {
    check_claim_resolution(resolution, output.as_ref(), process_stopped, safe_to_retry)?;

    let output_json = output
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| error.to_string())?;
    let snapshot_id =
        (resolution == "completed").then(|| format!("snap_reconcile_{}", Uuid::new_v4().simple()));
    logger
        .resolve_workflow_step_claim(
            workflow_id,
            step_name,
            step_key,
            resolution,
            snapshot_id.as_deref(),
            output_json.as_deref(),
            now_seconds(),
        )
        .map_err(|error| error.to_string())?;
    Ok(snapshot_id)
}

/// Rust-owned replay, approval, retry and snapshot policy for one step. The
/// host binding supplies the callable through `StepFn`.
#[allow(clippy::too_many_arguments)]
pub async fn run_durable_step(
    logger: &SqliteWalLogger,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: Value,
    requires_approval: bool,
    retries: usize,
    backoff_seconds: f64,
    backoff_factor: f64,
    handler: &dyn StepFn,
) -> Result<DurableStepOutcome, String> {
    run_durable_step_with_store(
        logger,
        workflow_id,
        step_name,
        step_key,
        input,
        requires_approval,
        retries,
        backoff_seconds,
        backoff_factor,
        handler,
    )
    .await
}

/// Execute a host callback with Rust-owned durable replay, approval, retry,
/// backoff, timing, and terminal-state policy against any supported store.
/// Bindings provide only the callback and persistence adapter.
#[allow(clippy::too_many_arguments)]
pub async fn run_durable_step_with_store(
    logger: &dyn DurableStepStore,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: Value,
    requires_approval: bool,
    retries: usize,
    backoff_seconds: f64,
    backoff_factor: f64,
    handler: &dyn StepFn,
) -> Result<DurableStepOutcome, String> {
    run_durable_step_with_store_cancelable(
        logger,
        workflow_id,
        step_name,
        step_key,
        input,
        requires_approval,
        retries,
        backoff_seconds,
        backoff_factor,
        handler,
        None,
    )
    .await
}

/// Cancellation-aware form of [`run_durable_step_with_store`]. An in-flight
/// host callback is allowed to return so its foreign callback state remains
/// valid; cancellation is then applied before the next retry or while waiting
/// for retry backoff.
#[allow(clippy::too_many_arguments)]
pub async fn run_durable_step_with_store_cancelable(
    logger: &dyn DurableStepStore,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: Value,
    requires_approval: bool,
    retries: usize,
    backoff_seconds: f64,
    backoff_factor: f64,
    handler: &dyn StepFn,
    cancellation: Option<tokio_util::sync::CancellationToken>,
) -> Result<DurableStepOutcome, String> {
    let prepared = prepare_durable_step_with_store(
        logger,
        workflow_id,
        step_name,
        step_key,
        input,
        requires_approval,
    )?;
    let input = match prepared {
        DurableStepPreparation::Replay {
            output,
            snapshot_id,
        } => {
            return Ok(DurableStepOutcome {
                status: "completed".into(),
                output,
                snapshot_id,
                error: None,
            });
        }
        DurableStepPreparation::PendingApproval { snapshot_id } => {
            return Ok(DurableStepOutcome {
                status: "pending_approval".into(),
                output: None,
                snapshot_id: Some(snapshot_id),
                error: None,
            });
        }
        DurableStepPreparation::Execute { input } => input,
    };

    let retry_policy = RetryPolicy::new(retries, backoff_seconds, backoff_factor);
    let attempts = retry_policy.max_attempts();
    let started = Instant::now();
    let mut last_error = String::new();
    for attempt in 0..attempts {
        if cancellation
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            let error = "workflow step cancelled".to_string();
            finish_durable_step_with_store(
                logger,
                workflow_id,
                step_name,
                step_key,
                &input,
                Err(error.clone()),
                started.elapsed().as_secs_f64() * 1000.0,
            )?;
            return Err(error);
        }
        match handler.execute(input.clone()).await {
            Ok(output) => {
                return finish_durable_step_with_store(
                    logger,
                    workflow_id,
                    step_name,
                    step_key,
                    &input,
                    Ok(output),
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            }
            Err(error) => {
                last_error = error;
                if cancellation
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled())
                {
                    finish_durable_step_with_store(
                        logger,
                        workflow_id,
                        step_name,
                        step_key,
                        &input,
                        Err(last_error.clone()),
                        started.elapsed().as_secs_f64() * 1000.0,
                    )?;
                    return Err(last_error);
                }
                if let Some(delay) = retry_policy.delay_after_failure(attempt + 1) {
                    if delay > 0.0 {
                        if let Some(token) = cancellation.as_ref() {
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => {},
                                _ = token.cancelled() => {
                                    let cancelled = last_error.clone();
                                    finish_durable_step_with_store(
                                        logger, workflow_id, step_name, step_key, &input,
                                        Err(cancelled.clone()),
                                        started.elapsed().as_secs_f64() * 1000.0,
                                    )?;
                                    return Err(cancelled);
                                }
                            }
                        } else {
                            tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                        }
                    }
                }
            }
        }
    }
    let outcome = finish_durable_step_with_store(
        logger,
        workflow_id,
        step_name,
        step_key,
        &input,
        Err(last_error),
        started.elapsed().as_secs_f64() * 1000.0,
    )?;
    Err(outcome
        .error
        .unwrap_or_else(|| "workflow step failed".into()))
}

/// Prepare a native WAL-backed step with the common persistence state machine.
pub fn prepare_durable_step(
    logger: &SqliteWalLogger,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: Value,
    requires_approval: bool,
) -> Result<DurableStepPreparation, String> {
    prepare_durable_step_with_store(
        logger,
        workflow_id,
        step_name,
        step_key,
        input,
        requires_approval,
    )
}

/// Complete a native WAL-backed step with the common persistence state machine.
#[allow(clippy::too_many_arguments)]
pub fn finish_durable_step(
    logger: &SqliteWalLogger,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: &Value,
    result: Result<Value, String>,
    duration_ms: f64,
) -> Result<DurableStepOutcome, String> {
    finish_durable_step_with_store(
        logger,
        workflow_id,
        step_name,
        step_key,
        input,
        result,
        duration_ms,
    )
}

/// Apply shared replay/approval policy and atomically claim execution before a
/// host-language callback is allowed to run.
pub fn prepare_durable_step_with_store(
    logger: &dyn DurableStepStore,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: Value,
    requires_approval: bool,
) -> Result<DurableStepPreparation, String> {
    let input_json = ish_data_plane::canonical_json::to_string(&input);
    let existing = logger
        .read(workflow_id, step_name, step_key)
        .map_err(|e| format!("Workflow persistence read failed: {e}"))?;
    let existing_values = existing
        .as_ref()
        .map(|record| {
            let should_check_input =
                record.status == "completed" || (requires_approval && record.status == "approved");
            let stored_input = if should_check_input {
                record
                    .input_json
                    .as_deref()
                    .map(serde_json::from_str::<Value>)
                    .transpose()
                    .map_err(|error| format!("Stored workflow input is invalid: {error}"))?
            } else {
                None
            };
            let stored_output =
                if record.status == "completed" && stored_input.as_ref() == Some(&input) {
                    record
                        .output_json
                        .as_deref()
                        .map(serde_json::from_str::<Value>)
                        .transpose()
                        .map_err(|error| format!("Stored workflow output is invalid: {error}"))?
                } else {
                    None
                };
            Ok::<_, String>((stored_input, stored_output))
        })
        .transpose()?;
    let decision = decide_step(
        existing.as_ref().map(|record| record.status.as_str()),
        existing_values
            .as_ref()
            .and_then(|(input, _)| input.as_ref()),
        existing_values
            .as_ref()
            .and_then(|(_, output)| output.as_ref()),
        &input,
        requires_approval,
    );
    match decision {
        WorkflowStepDecision::Replay { output } => {
            let output_json = output
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|error| error.to_string())?;
            let replay_snapshot_id = format!("memoized_replay_hit_{}", Uuid::new_v4().simple());
            logger
                .save(
                    &crate::persistence::StepSnapshotRecord {
                        snapshot_id: replay_snapshot_id,
                        workflow_id: workflow_id.into(),
                        step_name: step_name.into(),
                        step_key: Some(step_key.into()),
                        status: "completed".into(),
                        input_json: Some(input_json.clone()),
                        output_json,
                        error: None,
                        duration_ms: 0.0,
                    },
                    now_seconds(),
                )
                .map_err(|error| format!("Workflow replay hit persistence failed: {error}"))?;
            return Ok(DurableStepPreparation::Replay {
                output,
                snapshot_id: existing.map(|record| record.snapshot_id),
            });
        }
        WorkflowStepDecision::PendingApproval => {
            let outcome =
                save_pending_approval(logger, workflow_id, step_name, step_key, &input_json)?;
            return Ok(DurableStepPreparation::PendingApproval {
                snapshot_id: outcome
                    .snapshot_id
                    .ok_or_else(|| "approval snapshot was not returned".to_string())?,
            });
        }
        WorkflowStepDecision::Unresolved { status } => {
            return Err(format!(
                "Workflow step '{workflow_id}/{step_name}/{step_key}' has unresolved execution status '{status}'; reconcile its external effects before running it again"
            ));
        }
        WorkflowStepDecision::Execute => {}
    }

    let claim_time = now_seconds();
    let claimed = logger
        .claim(workflow_id, step_name, step_key, &input_json, claim_time)
        .map_err(|e| format!("Workflow execution claim failed: {e}"))?;
    if !claimed {
        // The winner may have committed since our preflight read. Re-read
        // through the same store contract rather than leaving adapters to
        // invent their own replay or conflict decision after a lost claim.
        if let Some(record) = logger.read(workflow_id, step_name, step_key)? {
            let stored_input = record
                .input_json
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()
                .map_err(|e| e.to_string())?;
            let stored_output = record
                .output_json
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()
                .map_err(|e| e.to_string())?;
            match decide_step(Some(&record.status), stored_input.as_ref(), stored_output.as_ref(), &input, requires_approval) {
                WorkflowStepDecision::Replay { output } => return Ok(DurableStepPreparation::Replay { output, snapshot_id: Some(record.snapshot_id) }),
                WorkflowStepDecision::Unresolved { status } => return Err(format!("Workflow step '{workflow_id}/{step_name}/{step_key}' has an active or unresolved prior execution with unresolved execution status '{status}'; reconcile its external effects before running it again")),
                WorkflowStepDecision::PendingApproval => return Ok(DurableStepPreparation::PendingApproval { snapshot_id: record.snapshot_id }),
                WorkflowStepDecision::Execute if stored_input.as_ref() != Some(&input) => return Err(format!("Workflow step '{workflow_id}/{step_name}/{step_key}' has an active or unresolved prior execution: it already has a claim for different input; use a new step_key")),
                WorkflowStepDecision::Execute => {},
            }
        }
        return Err(format!(
            "Workflow step '{workflow_id}/{step_name}/{step_key}' has an active or unresolved prior execution; reconcile it before retrying"
        ));
    }

    Ok(DurableStepPreparation::Execute { input })
}

/// Persist a host callback result and close its claim in one transaction.
pub fn finish_durable_step_with_store(
    logger: &dyn DurableStepStore,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input: &Value,
    result: Result<Value, String>,
    duration_ms: f64,
) -> Result<DurableStepOutcome, String> {
    if !duration_ms.is_finite() || duration_ms < 0.0 {
        return Err("workflow step duration_ms must be finite and non-negative".into());
    }
    let input_json = ish_data_plane::canonical_json::to_string(input);
    match result {
        Ok(output) => {
            let output_json = serde_json::to_string(&output).map_err(|e| e.to_string())?;
            let snapshot_id = Uuid::new_v4().simple().to_string();
            logger
                .finish(
                    &crate::persistence::StepSnapshotRecord {
                        snapshot_id: snapshot_id.clone(),
                        workflow_id: workflow_id.to_string(),
                        step_name: step_name.to_string(),
                        step_key: Some(step_key.to_string()),
                        status: "completed".into(),
                        input_json: Some(input_json),
                        output_json: Some(output_json),
                        error: None,
                        duration_ms,
                    },
                    "completed",
                    now_seconds(),
                )
                .map_err(|e| format!("Workflow result and claim commit failed: {e}"))?;
            Ok(DurableStepOutcome {
                status: "completed".into(),
                output: Some(output),
                snapshot_id: Some(snapshot_id),
                error: None,
            })
        }
        Err(error) => {
            let snapshot_id = Uuid::new_v4().simple().to_string();
            logger
                .finish(
                    &crate::persistence::StepSnapshotRecord {
                        snapshot_id: snapshot_id.clone(),
                        workflow_id: workflow_id.to_string(),
                        step_name: step_name.to_string(),
                        step_key: Some(step_key.to_string()),
                        status: "failed".into(),
                        input_json: Some(input_json),
                        output_json: None,
                        // The stored step keeps the text without a callback failure marker; the
                        // returned error keeps it, so the workflow's error names the failed step
                        // callback (ish_data_plane::callback_failure).
                        error: Some(ish_data_plane::callback_failure::strip(&error).into_owned()),
                        duration_ms,
                    },
                    "uncertain",
                    now_seconds(),
                )
                .map_err(|e| format!("Workflow failure and claim commit failed: {e}"))?;
            Ok(DurableStepOutcome {
                status: "failed".into(),
                output: None,
                snapshot_id: Some(snapshot_id),
                error: Some(error),
            })
        }
    }
}

fn save_pending_approval(
    logger: &dyn DurableStepStore,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input_json: &str,
) -> Result<DurableStepOutcome, String> {
    let snapshot_id = format!("snap_step_{}", Uuid::new_v4().simple());
    logger
        .save(
            &crate::persistence::StepSnapshotRecord {
                snapshot_id: snapshot_id.clone(),
                workflow_id: workflow_id.into(),
                step_name: step_name.into(),
                step_key: Some(step_key.into()),
                status: "pending_approval".into(),
                input_json: Some(input_json.into()),
                output_json: None,
                error: None,
                duration_ms: 0.0,
            },
            now_seconds(),
        )
        .map_err(|e| format!("Workflow approval snapshot write failed: {e}"))?;
    Ok(DurableStepOutcome {
        status: "pending_approval".into(),
        output: None,
        snapshot_id: Some(snapshot_id),
        error: None,
    })
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[async_trait]
pub trait StepFn: Send + Sync {
    async fn execute(&self, state: Value) -> Result<Value, String>;
    async fn compensate(&self, state: Value) -> Result<(), String> {
        let _ = self.execute(state).await?;
        Ok(())
    }
}

pub type StepId = String;

#[derive(Clone)]
pub enum StepKind {
    Single(Arc<dyn StepFn>),
    ForkJoin(Vec<StepId>),
}

#[derive(Clone)]
pub struct WorkflowStepDefinition {
    pub id: StepId,
    pub name: String,
    pub kind: StepKind,
    pub compensate: Option<Arc<dyn StepFn>>,
    pub dependencies: Vec<StepId>,
}

impl WorkflowStepDefinition {
    pub fn new(id: impl Into<StepId>, name: impl Into<String>, handler: Arc<dyn StepFn>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind: StepKind::Single(handler),
            compensate: None,
            dependencies: Vec::new(),
        }
    }

    pub fn fork_join(
        id: impl Into<StepId>,
        name: impl Into<String>,
        step_ids: Vec<StepId>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind: StepKind::ForkJoin(step_ids),
            compensate: None,
            dependencies: Vec::new(),
        }
    }

    pub fn with_compensation(mut self, compensate: Arc<dyn StepFn>) -> Self {
        self.compensate = Some(compensate);
        self
    }

    pub fn with_dependencies(mut self, deps: Vec<StepId>) -> Self {
        self.dependencies = deps;
        self
    }
}

pub struct SagaWorkflow {
    pub steps: Vec<WorkflowStepDefinition>,
}

impl SagaWorkflow {
    pub fn new(steps: Vec<WorkflowStepDefinition>) -> Self {
        Self { steps }
    }

    /// Sort steps into topological order based on their declared dependencies.
    pub fn topological_order(&self) -> Result<Vec<usize>, String> {
        let mut in_degrees = vec![0usize; self.steps.len()];
        let mut id_to_index = std::collections::HashMap::new();
        for (i, step) in self.steps.iter().enumerate() {
            if id_to_index.insert(step.id.clone(), i).is_some() {
                return Err(format!("Duplicate step id '{}' in saga workflow", step.id));
            }
        }

        let mut adj = vec![Vec::new(); self.steps.len()];
        for (i, step) in self.steps.iter().enumerate() {
            for dep in &step.dependencies {
                let dep_idx = id_to_index.get(dep).copied().ok_or_else(|| {
                    format!("Step '{}' depends on unknown step '{}'", step.id, dep)
                })?;
                adj[dep_idx].push(i);
                in_degrees[i] += 1;
            }
        }

        let mut queue = std::collections::VecDeque::new();
        for (i, &deg) in in_degrees.iter().enumerate() {
            if deg == 0 {
                queue.push_back(i);
            }
        }

        let mut order = Vec::with_capacity(self.steps.len());
        while let Some(idx) = queue.pop_front() {
            order.push(idx);
            for &next in &adj[idx] {
                in_degrees[next] = in_degrees[next].saturating_sub(1);
                if in_degrees[next] == 0 {
                    queue.push_back(next);
                }
            }
        }

        if order.len() != self.steps.len() {
            return Err("Cycle detected in saga workflow dependencies".into());
        }

        Ok(order)
    }

    /// Run the saga workflow. On failure, triggers compensations for all executed
    /// steps in reverse topological order.
    pub async fn run(&self, initial_state: Value) -> Result<Value, String> {
        let order = self.topological_order()?;
        let id_to_step: std::collections::HashMap<String, WorkflowStepDefinition> = self
            .steps
            .iter()
            .map(|s| (s.id.clone(), s.clone()))
            .collect();

        let mut current_state = initial_state;
        let mut executed_compensations: Vec<(Arc<dyn StepFn>, Value)> = Vec::new();

        for &step_idx in &order {
            let step = &self.steps[step_idx];
            let state_before = current_state.clone();

            let step_result = match &step.kind {
                StepKind::Single(handler) => handler.execute(current_state).await,
                StepKind::ForkJoin(sub_ids) => {
                    let mut join_set = tokio::task::JoinSet::new();
                    for sub_id in sub_ids {
                        let sub_step = id_to_step.get(sub_id).cloned().ok_or_else(|| {
                            format!("ForkJoin references unknown step '{}'", sub_id)
                        })?;
                        let input = state_before.clone();
                        let sub_id_owned = sub_id.clone();
                        join_set.spawn(async move {
                            match &sub_step.kind {
                                StepKind::Single(h) => {
                                    h.execute(input).await.map(|v| (sub_id_owned, v))
                                }
                                _ => Err("Nested ForkJoin is not supported".into()),
                            }
                        });
                    }

                    let mut fork_results = serde_json::Map::new();
                    let mut fork_error = None;
                    while let Some(res) = join_set.join_next().await {
                        match res {
                            Ok(Ok((id, val))) => {
                                fork_results.insert(id, val);
                            }
                            Ok(Err(e)) => {
                                if fork_error.is_none() {
                                    fork_error = Some(e);
                                }
                            }
                            Err(e) => {
                                if fork_error.is_none() {
                                    fork_error =
                                        Some(format!("Task execution panicked or failed: {e}"));
                                }
                            }
                        }
                    }

                    if let Some(err) = fork_error {
                        Err(err)
                    } else {
                        Ok(Value::Object(fork_results))
                    }
                }
            };

            match step_result {
                Ok(next_state) => {
                    if let Some(ref comp) = step.compensate {
                        executed_compensations.push((comp.clone(), state_before));
                    }
                    current_state = next_state;
                }
                Err(err) => {
                    let mut comp_errors = Vec::new();
                    for (comp_fn, saved_state) in executed_compensations.into_iter().rev() {
                        if let Err(comp_err) = comp_fn.compensate(saved_state).await {
                            comp_errors.push(comp_err);
                        }
                    }
                    if comp_errors.is_empty() {
                        return Err(err);
                    } else {
                        return Err(format!(
                            "{err} (and compensation failed: {})",
                            comp_errors.join("; ")
                        ));
                    }
                }
            }
        }

        Ok(current_state)
    }
}

pub struct Step {
    pub name: String,
    pub handler: Arc<dyn StepFn>,
}

impl Step {
    pub fn new(name: impl Into<String>, handler: Arc<dyn StepFn>) -> Self {
        Self {
            name: name.into(),
            handler,
        }
    }
}

pub struct Workflow {
    pub steps: Vec<Step>,
    declarative: Option<WorkflowGraph>,
}

impl Workflow {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps,
            declarative: None,
        }
    }

    /// Validate a declarative workflow JSON specification without exposing its
    /// internal serialized representation as a separate public graph type.
    pub fn validate_spec_json(spec_json: &str) -> Result<(usize, usize), String> {
        let workflow = Self::from_spec_json(spec_json)?;
        let spec = workflow
            .declarative
            .as_ref()
            .ok_or("workflow is not configured for declarative execution")?;
        Ok((spec.nodes.len(), spec.max_steps))
    }

    /// Execute a declarative workflow JSON specification through the unified
    /// `Workflow` primitive. The spec format is an internal serialization
    /// detail; callers provide named step callbacks only.
    pub async fn run_spec_json(
        logger: &SqliteWalLogger,
        workflow_id: &str,
        initial_state: Value,
        spec_json: &str,
        handlers: &dyn StepHandler,
    ) -> Result<WorkflowRunOutcome, String> {
        Self::run_spec_json_cancelable(
            logger,
            workflow_id,
            initial_state,
            spec_json,
            handlers,
            None,
        )
        .await
    }

    /// Cancellation-aware form of [`Workflow::run_spec_json`]: a cancelled token stops the run
    /// before its next step with [`GRAPH_CANCELLED_ERROR`].
    pub async fn run_spec_json_cancelable(
        logger: &SqliteWalLogger,
        workflow_id: &str,
        initial_state: Value,
        spec_json: &str,
        handlers: &dyn StepHandler,
        cancellation: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<WorkflowRunOutcome, String> {
        let workflow = Self::from_spec_json(spec_json)?;
        workflow
            .declarative
            .as_ref()
            .ok_or("workflow is not configured for declarative execution")?
            .run_cancelable(logger, workflow_id, initial_state, handlers, cancellation)
            .await
    }

    fn from_spec_json(spec_json: &str) -> Result<Self, String> {
        let spec: WorkflowGraph = serde_json::from_str(spec_json)
            .map_err(|error| format!("Invalid workflow graph: {error}"))?;
        spec.validate()?;
        Ok(Self {
            steps: Vec::new(),
            declarative: Some(spec),
        })
    }

    /// Start a declarative durable workflow using the same workflow object and
    /// Rust-owned execution engine as sequential step pipelines.
    pub fn declarative(entry: impl Into<String>) -> Self {
        Self {
            steps: Vec::new(),
            declarative: Some(WorkflowGraph {
                entry: entry.into(),
                max_steps: DEFAULT_GRAPH_MAX_STEPS,
                nodes: Vec::new(),
                edges: Default::default(),
                conditional_edges: Default::default(),
                parallel_edges: Default::default(),
                reducers: Default::default(),
                compensate_on_failure: false,
            }),
        }
    }

    fn graph_mut(&mut self) -> &mut WorkflowGraph {
        self.declarative.get_or_insert_with(|| WorkflowGraph {
            entry: String::new(),
            max_steps: DEFAULT_GRAPH_MAX_STEPS,
            nodes: Vec::new(),
            edges: Default::default(),
            conditional_edges: Default::default(),
            parallel_edges: Default::default(),
            reducers: Default::default(),
            compensate_on_failure: false,
        })
    }

    pub fn entry(&mut self, entry: impl Into<String>) -> &mut Self {
        self.graph_mut().entry = entry.into();
        self
    }

    pub fn add_step(&mut self, id: impl Into<String>, handler: impl Into<String>) -> &mut Self {
        self.graph_mut().nodes.push(GraphNode {
            id: id.into(),
            kind: GraphNodeKind::Step,
            handler: handler.into(),
            output_key: None,
            items_path: None,
            max_concurrency: None,
            max_visits: None,
            requires_approval: false,
            compensate: None,
            join: false,
        });
        self
    }

    /// Add a named step and configure its portable approval, visit, output, and
    /// compensation controls. Routing and policy evaluation remain Rust-owned.
    pub fn add_step_with_options(
        &mut self,
        id: impl Into<String>,
        handler: impl Into<String>,
        options: WorkflowStepOptions,
    ) -> &mut Self {
        let id = id.into();
        let handler = handler.into();
        self.graph_mut().nodes.push(GraphNode {
            id,
            kind: GraphNodeKind::Step,
            handler,
            output_key: options.output_key,
            items_path: None,
            max_concurrency: None,
            max_visits: options.max_visits,
            requires_approval: options.requires_approval,
            compensate: options.compensate,
            join: false,
        });
        self
    }

    pub fn add_join_step(
        &mut self,
        id: impl Into<String>,
        handler: impl Into<String>,
    ) -> &mut Self {
        let id = id.into();
        self.add_step(id.clone(), handler);
        self.graph_mut().nodes.last_mut().unwrap().join = true;
        self
    }

    pub fn add_map_step(
        &mut self,
        id: impl Into<String>,
        handler: impl Into<String>,
        items_path: impl Into<String>,
        output_key: impl Into<String>,
        max_concurrency: usize,
    ) -> &mut Self {
        self.add_map_step_with_options(
            id,
            handler,
            items_path,
            output_key,
            max_concurrency,
            WorkflowStepOptions::default(),
        )
    }

    /// Add a map step with the same portable controls as a regular workflow
    /// step. Execution, visit bounds, approvals, compensation, and reductions
    /// remain in the Rust workflow engine.
    pub fn add_map_step_with_options(
        &mut self,
        id: impl Into<String>,
        handler: impl Into<String>,
        items_path: impl Into<String>,
        output_key: impl Into<String>,
        max_concurrency: usize,
        options: WorkflowStepOptions,
    ) -> &mut Self {
        let id = id.into();
        let handler = handler.into();
        let items_path = items_path.into();
        let output_key = options.output_key.unwrap_or_else(|| output_key.into());
        let node = GraphNode {
            id,
            kind: GraphNodeKind::MapFanOut,
            handler,
            output_key: Some(output_key),
            items_path: Some(items_path),
            max_concurrency: Some(max_concurrency),
            max_visits: options.max_visits,
            requires_approval: options.requires_approval,
            compensate: options.compensate,
            join: false,
        };
        self.graph_mut().nodes.push(node);
        self
    }

    pub fn add_edge(&mut self, from: impl Into<String>, to: impl Into<String>) -> &mut Self {
        self.graph_mut()
            .edges
            .entry(from.into())
            .or_default()
            .push(to.into());
        self
    }

    pub fn add_parallel(&mut self, from: impl Into<String>, targets: Vec<String>) -> &mut Self {
        self.graph_mut().parallel_edges.insert(from.into(), targets);
        self
    }

    pub fn add_conditional(
        &mut self,
        from: impl Into<String>,
        branches: Vec<ConditionalBranch>,
        default: impl Into<String>,
    ) -> &mut Self {
        self.graph_mut().conditional_edges.insert(
            from.into(),
            ConditionalEdges {
                branches,
                default: default.into(),
            },
        );
        self
    }

    pub fn set_reducer(&mut self, field: impl Into<String>, reducer: StateReducer) -> &mut Self {
        self.graph_mut().reducers.insert(field.into(), reducer);
        self
    }

    pub fn max_steps(&mut self, value: usize) -> &mut Self {
        self.graph_mut().max_steps = value;
        self
    }
    pub fn compensate_on_failure(&mut self, enabled: bool) -> &mut Self {
        self.graph_mut().compensate_on_failure = enabled;
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        self.declarative
            .as_ref()
            .ok_or("workflow is not configured for declarative execution")?
            .validate()
    }

    pub async fn run_declarative(
        &self,
        logger: &SqliteWalLogger,
        workflow_id: &str,
        initial_state: Value,
        handlers: &dyn StepHandler,
    ) -> Result<WorkflowRunOutcome, String> {
        self.declarative
            .as_ref()
            .ok_or("workflow is not configured for declarative execution")?
            .run(logger, workflow_id, initial_state, handlers)
            .await
    }

    pub async fn run(&self, initial_state: Value) -> Result<Value, String> {
        let mut state = initial_state;
        for step in &self.steps {
            state = step.handler.execute(state).await?;
        }
        Ok(state)
    }
}

/// Data-only controls for a declarative durable workflow step.
#[derive(Clone, Debug, Default)]
pub struct WorkflowStepOptions {
    pub max_visits: Option<usize>,
    pub requires_approval: bool,
    pub compensate: Option<String>,
    pub output_key: Option<String>,
}

#[cfg(test)]
mod durable_recovery_tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn step_input_is_stored_with_sorted_keys_whatever_the_host_order() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let input = serde_json::json!({"z": 1, "a": {"y": 2, "b": 3}});
        let sorted = r#"{"a":{"b":3,"y":2},"z":1}"#;
        assert!(matches!(
            prepare_durable_step(&logger, "wf", "step", "key", input.clone(), false).unwrap(),
            DurableStepPreparation::Execute { .. }
        ));
        assert_eq!(
            logger.get_workflow_step_claims("wf").unwrap()[0].input_json,
            sorted
        );
        finish_durable_step(
            &logger,
            "wf",
            "step",
            "key",
            &input,
            Ok(serde_json::json!(1)),
            1.0,
        )
        .unwrap();
        let steps = logger.get_workflow_steps("wf").unwrap();
        assert!(!steps.is_empty());
        for step in steps {
            assert_eq!(step.input_json.as_deref(), Some(sorted));
        }
    }

    #[test]
    fn workflow_facade_builds_and_validates_declarative_control_flow() {
        let mut workflow = Workflow::declarative("start");
        workflow
            .add_step("start", "prepare")
            .add_step_with_options(
                "verify",
                "verify",
                WorkflowStepOptions {
                    max_visits: Some(3),
                    requires_approval: false,
                    compensate: None,
                    output_key: None,
                },
            )
            .add_edge("start", "verify")
            .add_edge("verify", "END")
            .max_steps(4);
        assert!(workflow.validate().is_ok());
    }

    #[test]
    fn rust_workflow_map_step_exposes_portable_step_options() {
        let mut workflow = Workflow::declarative("map");
        workflow.add_map_step_with_options(
            "map",
            "process_item",
            "items",
            "results",
            4,
            WorkflowStepOptions {
                max_visits: Some(3),
                requires_approval: true,
                compensate: Some("undo_map".to_string()),
                output_key: Some("normalized_results".to_string()),
            },
        );

        let node = &workflow.declarative.as_ref().unwrap().nodes[0];
        assert_eq!(node.kind, GraphNodeKind::MapFanOut);
        assert_eq!(node.max_concurrency, Some(4));
        assert_eq!(node.max_visits, Some(3));
        assert!(node.requires_approval);
        assert_eq!(node.compensate.as_deref(), Some("undo_map"));
        assert_eq!(node.output_key.as_deref(), Some("normalized_results"));
    }

    struct CountingStep(Arc<AtomicUsize>);

    #[async_trait]
    impl StepFn for CountingStep {
        async fn execute(&self, input: Value) -> Result<Value, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(input)
        }
    }

    struct SideEffectThenFail(Arc<AtomicUsize>);

    #[test]
    fn execution_cache_key_is_canonical_and_binds_step_and_input() {
        let first = step_execution_cache_key("lookup", "stable", r#"{"a":1,"b":2}"#).unwrap();
        let reordered = step_execution_cache_key("lookup", "stable", r#"{"b":2,"a":1}"#).unwrap();
        let changed_input =
            step_execution_cache_key("lookup", "stable", r#"{"a":2,"b":2}"#).unwrap();
        let changed_name = step_execution_cache_key("other", "stable", r#"{"a":1,"b":2}"#).unwrap();
        let changed_key = step_execution_cache_key("lookup", "other", r#"{"a":1,"b":2}"#).unwrap();

        assert_eq!(first, reordered);
        assert_ne!(first, changed_input);
        assert_ne!(first, changed_name);
        assert_ne!(first, changed_key);
        assert!(step_execution_cache_key("lookup", "stable", "not-json").is_err());
    }

    #[test]
    fn replay_policy_fails_closed_for_unresolved_execution_states() {
        for status in ["running", "uncertain", "interrupted"] {
            assert_eq!(
                decide_step(
                    Some(status),
                    Some(&serde_json::json!({"amount": 5})),
                    None,
                    &serde_json::json!({"amount": 5}),
                    false,
                ),
                WorkflowStepDecision::Unresolved {
                    status: status.to_string(),
                }
            );
        }
    }

    #[test]
    fn staged_host_callback_step_shares_replay_approval_and_failure_state() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let input = serde_json::json!({"path": "note.txt", "body": "hello"});
        let prepared =
            prepare_durable_step(&logger, "wf", "write", "step-a", input.clone(), false).unwrap();
        assert!(matches!(prepared, DurableStepPreparation::Execute { .. }));
        let completed = finish_durable_step(
            &logger,
            "wf",
            "write",
            "step-a",
            &input,
            Ok(serde_json::json!({"written": true})),
            2.0,
        )
        .unwrap();
        assert_eq!(completed.status, "completed");

        let replay =
            prepare_durable_step(&logger, "wf", "write", "step-a", input.clone(), false).unwrap();
        assert!(matches!(
            replay,
            DurableStepPreparation::Replay { output: Some(ref value), .. }
                if value["written"] == true
        ));
        let replay_record = logger
            .get_step_result("wf", "write", Some("step-a"))
            .unwrap()
            .unwrap();
        assert!(replay_record
            .snapshot_id
            .starts_with("memoized_replay_hit_"));
        assert_eq!(
            replay_record.output_json.as_deref(),
            Some(r#"{"written":true}"#)
        );

        let pending =
            prepare_durable_step(&logger, "wf", "write", "step-b", input.clone(), true).unwrap();
        let DurableStepPreparation::PendingApproval { snapshot_id } = pending else {
            panic!("approval-gated callback step should pause before execution");
        };
        approve_durable_step(&logger, &snapshot_id).unwrap();
        assert!(matches!(
            prepare_durable_step(&logger, "wf", "write", "step-b", input.clone(), true).unwrap(),
            DurableStepPreparation::Execute { .. }
        ));
        let failed = finish_durable_step(
            &logger,
            "wf",
            "write",
            "step-b",
            &input,
            Err("callback failed".into()),
            3.0,
        )
        .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error.as_deref(), Some("callback failed"));
        assert!(
            prepare_durable_step(&logger, "wf", "write", "step-b", input, false)
                .unwrap_err()
                .contains("active or unresolved prior execution")
        );
    }

    struct Echo;

    #[async_trait]
    impl StepHandler for Echo {
        async fn execute(&self, handler: &str, input: Value) -> Result<Value, String> {
            Ok(match input.get("item") {
                Some(item) if handler == "each" => item.clone(),
                _ => Value::String(handler.to_string()),
            })
        }
    }

    #[tokio::test]
    async fn every_pending_branch_and_item_is_listed_and_completed_items_are_kept() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let spec = serde_json::json!({
            "entry": "start",
            "nodes": [
                {"id": "start", "handler": "start", "output_key": "start"},
                {"id": "one", "handler": "one", "output_key": "one", "requires_approval": true},
                {"id": "many", "kind": "map_fan_out", "handler": "each", "items_path": "items",
                 "output_key": "many", "requires_approval": true},
                {"id": "join", "handler": "join", "output_key": "join", "join": true}
            ],
            "edges": {"one": ["join"], "many": ["join"], "join": ["END"]},
            "parallel_edges": {"start": ["one", "many"]}
        })
        .to_string();
        let run = || async {
            let outcome = Workflow::run_spec_json(
                &logger,
                "wf",
                serde_json::json!({"items": [10, 11, 12]}),
                &spec,
                &Echo,
            )
            .await
            .unwrap();
            serde_json::to_value(outcome).unwrap()
        };
        let approvals = |outcome: &Value| {
            outcome["approvals"]
                .as_array()
                .unwrap()
                .iter()
                .map(|approval| {
                    (
                        approval["action"]["name"].as_str().unwrap().to_string(),
                        approval["snapshot_id"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        };

        let first = run().await;
        let pending = approvals(&first);
        let nodes: Vec<&str> = pending.iter().map(|(node, _)| node.as_str()).collect();
        assert_eq!(nodes, ["one", "many", "many", "many"]);
        assert_eq!(first["approval"], first["approvals"][0]);
        assert_eq!(first["snapshot_id"], pending[0].1.as_str());

        // The branch and the first and last item.
        for at in [0, 1, 3] {
            approve_durable_step(&logger, &pending[at].1).unwrap();
        }
        let second = run().await;
        assert_eq!(second["state"]["one"], "one");
        assert_eq!(second["state"]["many"], serde_json::json!([10, null, 12]));
        let pending = approvals(&second);
        assert_eq!(pending.len(), 1);

        approve_durable_step(&logger, &pending[0].1).unwrap();
        let last = run().await;
        assert_eq!(last["status"], "completed");
        assert_eq!(last["state"]["many"], serde_json::json!([10, 11, 12]));
    }

    #[test]
    fn pending_workflow_approval_can_be_rejected_with_feedback() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let pending = prepare_durable_step(
            &logger,
            "wf-reject",
            "publish",
            "publish-1",
            serde_json::json!({"draft": "hello"}),
            true,
        )
        .unwrap();
        let DurableStepPreparation::PendingApproval { snapshot_id } = pending else {
            panic!("approval-gated step should pause before execution");
        };

        reject_durable_step(&logger, &snapshot_id, Some("policy denied")).unwrap();

        let rejected = logger.get_step_snapshot(&snapshot_id).unwrap().unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(rejected.error.as_deref(), Some("policy denied"));
        assert!(reject_durable_step(&logger, &snapshot_id, None)
            .unwrap_err()
            .contains("not pending approval"));
    }

    #[async_trait]
    impl StepFn for SideEffectThenFail {
        async fn execute(&self, input: Value) -> Result<Value, String> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("external side effect may have occurred".into())
            } else {
                Ok(input)
            }
        }
    }

    #[test]
    fn durable_step_claim_is_atomic_across_sqlite_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.db");
        let logger_a = SqliteWalLogger::new(&path).unwrap();
        let logger_b = SqliteWalLogger::new(&path).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let spawn_claim = |logger: SqliteWalLogger, barrier: Arc<std::sync::Barrier>| {
            std::thread::spawn(move || {
                barrier.wait();
                logger
                    .claim_workflow_step("wf", "charge", "step-1", "{\"amount\":5}", 1.0)
                    .unwrap()
            })
        };
        let thread_a = spawn_claim(logger_a, barrier.clone());
        let thread_b = spawn_claim(logger_b, barrier);

        let claims = [thread_a.join().unwrap(), thread_b.join().unwrap()];
        assert_eq!(claims.iter().filter(|claimed| **claimed).count(), 1);
    }

    #[tokio::test]
    async fn unresolved_claim_after_restart_does_not_replay_handler() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restart.db");
        let logger = SqliteWalLogger::new(&path).unwrap();
        assert!(logger
            .claim_workflow_step("wf", "charge", "step-1", "{\"amount\":5}", 1.0)
            .unwrap());
        drop(logger); // Simulate process loss after the external call boundary.

        let reopened = SqliteWalLogger::new(&path).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = CountingStep(calls.clone());
        let error = run_durable_step(
            &reopened,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap_err();

        assert!(error.contains("unresolved prior execution"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let claims = reopened.get_workflow_step_claims("wf").unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].status, "running");
        assert_eq!(claims[0].input_json, "{\"amount\":5}");

        assert!(reconcile_workflow_step_claim(
            &reopened, "wf", "charge", "step-1", "retry", None, true, false
        )
        .is_err());
        reconcile_workflow_step_claim(
            &reopened, "wf", "charge", "step-1", "retry", None, true, true,
        )
        .unwrap();
        let handler = CountingStep(calls.clone());
        let result = run_durable_step(
            &reopened,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn process_termination_keeps_workflow_claim_unresolved_until_reconciled() {
        const CHILD_DB_ENV: &str = "ISH_WORKFLOW_CRASH_TEST_DB";
        const TEST_NAME: &str = "durable_recovery_tests::process_termination_keeps_workflow_claim_unresolved_until_reconciled";

        if let Some(path) = std::env::var_os(CHILD_DB_ENV) {
            let logger = SqliteWalLogger::new(path).unwrap();
            logger
                .claim_workflow_step("wf", "charge", "step-1", "{\"amount\":5}", 1.0)
                .unwrap();
            // Abrupt exit models a process dying at the host callback boundary.
            std::process::exit(0);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("process-crash.db");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_DB_ENV, &path)
            .status()
            .unwrap();
        assert!(status.success(), "crash-test child failed: {status}");

        let logger = SqliteWalLogger::new(&path).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = CountingStep(calls.clone());
        let error = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap_err();
        assert!(error.contains("unresolved prior execution"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        reconcile_workflow_step_claim(&logger, "wf", "charge", "step-1", "retry", None, true, true)
            .unwrap();
        let result = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &CountingStep(calls.clone()),
        )
        .await
        .unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_handler_requires_explicit_reconciliation_before_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed-handler-uncertain.db");
        let logger = SqliteWalLogger::new(&path).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = SideEffectThenFail(calls.clone());

        let error = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "external side effect may have occurred");

        let next_handler = SideEffectThenFail(calls.clone());
        let retry_error = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &next_handler,
        )
        .await
        .unwrap_err();
        assert!(
            retry_error.contains("unresolved prior execution"),
            "{retry_error}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            logger.get_workflow_step_claims("wf").unwrap()[0].status,
            "uncertain"
        );

        reconcile_workflow_step_claim(&logger, "wf", "charge", "step-1", "retry", None, true, true)
            .unwrap();
        let reconciled_retry_handler = SideEffectThenFail(calls.clone());
        let recovered = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &reconciled_retry_handler,
        )
        .await
        .unwrap();

        assert_eq!(recovered.status, "completed");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            logger.get_workflow_step_claims("wf").unwrap()[0].status,
            "completed"
        );
    }

    #[tokio::test]
    async fn generic_store_runner_owns_retry_terminal_state_and_replay() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = SideEffectThenFail(calls.clone());
        let input = serde_json::json!({"value": 7});

        let first = run_durable_step_with_store(
            &logger,
            "wf-generic",
            "host-step",
            "key-1",
            input.clone(),
            false,
            1,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap();
        assert_eq!(first.status, "completed");
        assert_eq!(first.output, Some(input.clone()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let replay = run_durable_step_with_store(
            &logger,
            "wf-generic",
            "host-step",
            "key-1",
            input.clone(),
            false,
            1,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap();
        assert_eq!(replay.status, "completed");
        assert_eq!(replay.output, Some(input));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "replay must skip callback");
    }

    struct AlwaysFailStep;

    #[async_trait]
    impl StepFn for AlwaysFailStep {
        async fn execute(&self, _input: Value) -> Result<Value, String> {
            Err("host cancellation requested".into())
        }
    }

    #[tokio::test]
    async fn callback_step_cancellation_during_backoff_preserves_error_and_uncertain_claim() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let cancel_after = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_after.cancel();
        });

        let error = run_durable_step_with_store_cancelable(
            &logger,
            "wf-cancel",
            "host-step",
            "key-1",
            serde_json::json!({"value": 1}),
            false,
            3,
            1.0,
            2.0,
            &AlwaysFailStep,
            Some(cancellation),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "host cancellation requested");
        assert_eq!(
            logger.get_workflow_step_claims("wf-cancel").unwrap()[0].status,
            "uncertain"
        );
    }

    #[tokio::test]
    async fn completed_reconciliation_creates_replayable_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reconciled.db");
        let logger = SqliteWalLogger::new(&path).unwrap();
        assert!(logger
            .claim_workflow_step("wf", "charge", "step-1", "{\"amount\":5}", 1.0)
            .unwrap());
        let snapshot_id = reconcile_workflow_step_claim(
            &logger,
            "wf",
            "charge",
            "step-1",
            "completed",
            Some(serde_json::json!({"receipt": "r-1"})),
            true,
            false,
        )
        .unwrap()
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = CountingStep(calls.clone());
        let replay = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap();

        assert_eq!(replay.snapshot_id.as_deref(), Some(snapshot_id.as_str()));
        assert_eq!(replay.output, Some(serde_json::json!({"receipt": "r-1"})));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn completed_step_replays_snapshot_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("completed.db");
        let calls = Arc::new(AtomicUsize::new(0));
        let input = serde_json::json!({"amount": 5});
        let first_logger = SqliteWalLogger::new(&path).unwrap();
        let first_handler = CountingStep(calls.clone());
        let first = run_durable_step(
            &first_logger,
            "wf",
            "charge",
            "step-1",
            input.clone(),
            false,
            0,
            0.0,
            1.0,
            &first_handler,
        )
        .await
        .unwrap();
        drop(first_logger);

        let reopened = SqliteWalLogger::new(&path).unwrap();
        let replay_handler = CountingStep(calls.clone());
        let replay = run_durable_step(
            &reopened,
            "wf",
            "charge",
            "step-1",
            input.clone(),
            false,
            0,
            0.0,
            1.0,
            &replay_handler,
        )
        .await
        .unwrap();

        assert_eq!(first.output, replay.output);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reopened.get_workflow_step_claims("wf").unwrap()[0].status,
            "completed"
        );
    }

    #[tokio::test]
    async fn terminal_snapshot_failure_keeps_claim_unresolved_after_side_effect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-write-failure.db");
        let logger = SqliteWalLogger::new(&path).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = CountingStep(calls.clone());

        // Fail the atomic snapshot + claim-finalization transaction after the
        // handler returns, modeling storage failure in the crash window after
        // an external side effect but before its durable result is recorded.
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_terminal_snapshot BEFORE INSERT ON step_snapshots
                 BEGIN SELECT RAISE(ABORT, 'simulated snapshot storage failure'); END;",
            )
            .unwrap();
        drop(connection);

        let error = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap_err();

        assert!(
            error.contains("Workflow result and claim commit failed"),
            "{error}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let claims = logger.get_workflow_step_claims("wf").unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].status, "running");
        let connection = rusqlite::Connection::open(&path).unwrap();
        let snapshot_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM step_snapshots WHERE workflow_id = 'wf'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(snapshot_count, 0);

        // A retry must remain gated until an operator reconciles the external
        // effect; the handler must never be replayed automatically.
        let retry_error = run_durable_step(
            &logger,
            "wf",
            "charge",
            "step-1",
            serde_json::json!({"amount": 5}),
            false,
            0,
            0.0,
            1.0,
            &handler,
        )
        .await
        .unwrap_err();
        assert!(
            retry_error.contains("unresolved prior execution"),
            "{retry_error}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn saga_workflow_compensates_in_reverse_topological_order_on_failure() {
        let compensation_log = Arc::new(std::sync::Mutex::new(Vec::new()));

        struct ActionStep {
            name: &'static str,
            should_fail: bool,
            log: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl StepFn for ActionStep {
            async fn execute(&self, state: Value) -> Result<Value, String> {
                if self.should_fail {
                    Err(format!("Step '{}' failed", self.name))
                } else {
                    self.log.lock().unwrap().push(format!("exec:{}", self.name));
                    Ok(state)
                }
            }

            async fn compensate(&self, _state: Value) -> Result<(), String> {
                self.log.lock().unwrap().push(format!("comp:{}", self.name));
                Ok(())
            }
        }

        let step1_handler = Arc::new(ActionStep {
            name: "book_flight",
            should_fail: false,
            log: compensation_log.clone(),
        });
        let step2_handler = Arc::new(ActionStep {
            name: "book_hotel",
            should_fail: false,
            log: compensation_log.clone(),
        });
        let step3_handler = Arc::new(ActionStep {
            name: "charge_card",
            should_fail: true,
            log: compensation_log.clone(),
        });

        let step1 = WorkflowStepDefinition::new("s1", "flight", step1_handler.clone())
            .with_compensation(step1_handler);
        let step2 = WorkflowStepDefinition::new("s2", "hotel", step2_handler.clone())
            .with_dependencies(vec!["s1".into()])
            .with_compensation(step2_handler);
        let step3 = WorkflowStepDefinition::new("s3", "charge", step3_handler)
            .with_dependencies(vec!["s2".into()]);

        let saga = SagaWorkflow::new(vec![step1, step2, step3]);
        let err = saga
            .run(serde_json::json!({"trip": "tokyo"}))
            .await
            .unwrap_err();
        assert!(err.contains("Step 'charge_card' failed"));

        let log = compensation_log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "exec:book_flight",
                "exec:book_hotel",
                "comp:book_hotel",
                "comp:book_flight"
            ]
        );
    }

    #[tokio::test]
    async fn saga_workflow_fork_join_executes_branches_concurrently() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DelayStep {
            id: &'static str,
            delay_ms: u64,
            active: Arc<AtomicUsize>,
            max_active: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl StepFn for DelayStep {
            async fn execute(&self, _state: Value) -> Result<Value, String> {
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(serde_json::json!({"result": format!("done_{}", self.id)}))
            }
        }

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let branch_a = WorkflowStepDefinition::new(
            "b_a",
            "branch_a",
            Arc::new(DelayStep {
                id: "a",
                delay_ms: 50,
                active: active.clone(),
                max_active: max_active.clone(),
            }),
        );
        let branch_b = WorkflowStepDefinition::new(
            "b_b",
            "branch_b",
            Arc::new(DelayStep {
                id: "b",
                delay_ms: 50,
                active: active.clone(),
                max_active: max_active.clone(),
            }),
        );
        let fork_join = WorkflowStepDefinition::fork_join(
            "parallel",
            "run_parallel",
            vec!["b_a".into(), "b_b".into()],
        )
        .with_dependencies(vec!["b_a".into(), "b_b".into()]);

        let saga = SagaWorkflow::new(vec![branch_a, branch_b, fork_join]);
        let res = saga.run(serde_json::json!({})).await.unwrap();

        let map = res.as_object().unwrap();
        assert_eq!(map.get("b_a").unwrap().get("result").unwrap(), "done_a");
        assert_eq!(map.get("b_b").unwrap().get("result").unwrap(), "done_b");
        assert_eq!(max_active.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn saga_workflow_detects_cyclic_dependencies() {
        struct Dummy;
        #[async_trait]
        impl StepFn for Dummy {
            async fn execute(&self, s: Value) -> Result<Value, String> {
                Ok(s)
            }
        }

        let s1 = WorkflowStepDefinition::new("s1", "s1", Arc::new(Dummy))
            .with_dependencies(vec!["s2".into()]);
        let s2 = WorkflowStepDefinition::new("s2", "s2", Arc::new(Dummy))
            .with_dependencies(vec!["s1".into()]);
        let saga = SagaWorkflow::new(vec![s1, s2]);
        assert!(saga.topological_order().is_err());
    }
}

use serde::{Deserialize, Serialize};

/// The durable execution boundary represented by a runner checkpoint.
///
/// `ModelInFlight`, `ToolInFlight`, and `Uncertain` records must never be
/// resumed automatically. A crash in those states may have incurred provider
/// cost or external side effects that cannot be inferred from the checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerCheckpointStatus {
    Ready,
    ModelInFlight,
    ToolInFlight,
    Uncertain,
    Completed,
    PendingAsyncJob,
    PendingEvent,
}

impl RunnerCheckpointStatus {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::ModelInFlight => "model_in_flight",
            Self::ToolInFlight => "tool_in_flight",
            Self::Uncertain => "uncertain",
            Self::Completed => "completed",
            Self::PendingAsyncJob => "pending_async_job",
            Self::PendingEvent => "pending_event",
        }
    }

    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "ready" => Ok(Self::Ready),
            "model_in_flight" => Ok(Self::ModelInFlight),
            "tool_in_flight" => Ok(Self::ToolInFlight),
            "uncertain" => Ok(Self::Uncertain),
            "completed" => Ok(Self::Completed),
            "pending_async_job" => Ok(Self::PendingAsyncJob),
            "pending_event" => Ok(Self::PendingEvent),
            _ => Err(format!("unknown runner checkpoint status '{value}'")),
        }
    }
}

/// Latest durable state for one runner execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerCheckpointRecord {
    pub run_id: String,
    pub revision: u64,
    pub sequence: u64,
    pub status: RunnerCheckpointStatus,
    /// Versioned finite JSON state, capped at 16 MiB and digest checked on read.
    pub state_json: String,
    pub digest: String,
    pub updated_at: f64,
}

/// One host-independent session-history row atomically committed with a
/// completed runner checkpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerSessionMessage {
    pub role: String,
    /// The message's typed parts (text, images, reasoning), stored as they are.
    pub content: Vec<ish_data_plane::types::MessagePart>,
    pub tool_calls_json: Option<String>,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}

const MAX_RUNNER_CHECKPOINT_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn validate_runner_checkpoint_state(state_json: &str) -> Result<String, String> {
    if state_json.len() > MAX_RUNNER_CHECKPOINT_BYTES {
        return Err(format!(
            "runner checkpoint state exceeds {MAX_RUNNER_CHECKPOINT_BYTES} bytes"
        ));
    }
    let state: serde_json::Value = serde_json::from_str(state_json)
        .map_err(|error| format!("runner checkpoint state is invalid JSON: {error}"))?;
    if !state.is_object() {
        return Err("runner checkpoint state must be a JSON object".into());
    }
    if state
        .get("checkpoint_version")
        .and_then(|value| value.as_u64())
        != Some(1)
    {
        return Err("runner checkpoint state must declare checkpoint_version 1".into());
    }
    Ok(crate::crypto::hash_sha256(state_json.as_bytes()))
}

pub(super) fn strictly_later_timestamp(candidate: f64, previous: f64) -> Result<f64, String> {
    if !candidate.is_finite() || !previous.is_finite() {
        return Err("session message timestamps must be finite".into());
    }
    if candidate > previous {
        return Ok(candidate);
    }
    // Session timestamps are normally positive Unix seconds, but use bitwise
    // next-up so ordering remains strict even for large values where adding a
    // fixed epsilon would round back to the same f64.
    let next = f64::from_bits(previous.to_bits().saturating_add(1));
    if next.is_finite() && next > previous {
        Ok(next)
    } else {
        Err("cannot represent a strictly increasing session timestamp".into())
    }
}

pub(super) fn runner_checkpoint_record_from_row(
    run_id: String,
    revision: i64,
    sequence: i64,
    status: String,
    state_json: String,
    digest: String,
    updated_at: f64,
) -> Result<RunnerCheckpointRecord, String> {
    if revision <= 0 || sequence < 0 {
        return Err("runner checkpoint revision or sequence is invalid".into());
    }
    if !updated_at.is_finite() || updated_at < 0.0 {
        return Err("runner checkpoint updated_at is invalid".into());
    }
    let actual_digest = validate_runner_checkpoint_state(&state_json)?;
    if digest != actual_digest {
        return Err(format!(
            "runner checkpoint digest mismatch for run '{run_id}'"
        ));
    }
    Ok(RunnerCheckpointRecord {
        run_id,
        revision: revision as u64,
        sequence: sequence as u64,
        status: RunnerCheckpointStatus::parse(&status)?,
        state_json,
        digest,
        updated_at,
    })
}

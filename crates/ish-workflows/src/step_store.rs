//! Persistence callbacks used by the shared durable-step state machine.
//!
//! Adapters provide storage operations only. Replay, approvals, claims, retry
//! policy and completion records are always planned by the Rust workflow engine.
use ish_storage::wal::{SqliteWalLogger, StepSnapshotRecord};

/// JSON payload type passed between the Rust step state machine and host adapters.
pub type WorkflowAdapterValue = serde_json::Value;

pub trait DurableStepStore: Send + Sync {
    fn read(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
    ) -> Result<Option<StepSnapshotRecord>, String>;
    fn save(&self, record: &StepSnapshotRecord, timestamp: f64) -> Result<(), String>;
    fn claim(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
        input: &str,
        timestamp: f64,
    ) -> Result<bool, String>;
    /// Atomically persist completion and close the claim. A failed write must
    /// leave execution unresolved rather than authorize another side effect.
    fn finish(
        &self,
        record: &StepSnapshotRecord,
        claim_status: &str,
        timestamp: f64,
    ) -> Result<(), String>;
}

impl DurableStepStore for SqliteWalLogger {
    fn read(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
    ) -> Result<Option<StepSnapshotRecord>, String> {
        self.get_step_result(workflow, step, Some(key))
            .map_err(|e| e.to_string())
    }
    fn save(&self, record: &StepSnapshotRecord, timestamp: f64) -> Result<(), String> {
        self.save_step_snapshot(
            &record.snapshot_id,
            &record.workflow_id,
            &record.step_name,
            record.step_key.as_deref(),
            &record.status,
            record.input_json.as_deref(),
            record.output_json.as_deref(),
            record.error.as_deref(),
            record.duration_ms,
            timestamp,
        )
        .map_err(|e| e.to_string())
    }
    fn claim(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
        input: &str,
        timestamp: f64,
    ) -> Result<bool, String> {
        self.claim_workflow_step(workflow, step, key, input, timestamp)
            .map_err(|e| e.to_string())
    }
    fn finish(
        &self,
        record: &StepSnapshotRecord,
        claim_status: &str,
        timestamp: f64,
    ) -> Result<(), String> {
        self.finish_workflow_step_claim(record, claim_status, timestamp)
            .map_err(|e| e.to_string())
    }
}

/// Normalize the callback persistence record format used by host adapters.
pub fn decode_adapter_record(
    workflow: &str,
    step: &str,
    key: &str,
    value: serde_json::Value,
) -> Result<Option<StepSnapshotRecord>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let object = value
        .as_object()
        .ok_or("workflow persistence record must be an object or null")?;
    let encode = |name: &str| {
        object
            .get(name)
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| e.to_string())
    };
    Ok(Some(StepSnapshotRecord {
        snapshot_id: object
            .get("snapshot_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .into(),
        workflow_id: workflow.into(),
        step_name: step.into(),
        step_key: Some(key.into()),
        status: object
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .into(),
        input_json: encode("input")?,
        output_json: encode("output")?,
        error: object
            .get("error")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        duration_ms: object
            .get("duration_ms")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
    }))
}

/// Canonical keyword payload for the legacy host persistence callback.
pub fn encode_adapter_record(record: &StepSnapshotRecord) -> Result<serde_json::Value, String> {
    let decode = |value: &Option<String>| {
        value
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()
            .map_err(|e| e.to_string())
    };
    Ok(
        serde_json::json!({"snapshot_id":record.snapshot_id, "workflow_id":record.workflow_id,
        "step_name":record.step_name, "step_key":record.step_key, "status":record.status,
        "input_payload":decode(&record.input_json)?, "output_payload":decode(&record.output_json)?,
        "error":record.error, "duration_ms":record.duration_ms}),
    )
}

/// Adapter for host persistence callbacks. Bindings only dispatch `(method,
/// payload)`; the core owns method names, record shapes and claim validation.
pub struct CallbackStepStore<F>(pub F);

impl<F> DurableStepStore for CallbackStepStore<F>
where
    F: Fn(&str, serde_json::Value) -> Result<serde_json::Value, String> + Send + Sync,
{
    fn read(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
    ) -> Result<Option<StepSnapshotRecord>, String> {
        let value = (self.0)(
            "get_step_result",
            serde_json::json!({"workflow_id":workflow,"step_name":step,"step_key":key}),
        )?;
        decode_adapter_record(workflow, step, key, value)
    }
    fn save(&self, record: &StepSnapshotRecord, _timestamp: f64) -> Result<(), String> {
        (self.0)("save_step_result", encode_adapter_record(record)?).map(|_| ())
    }
    fn claim(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
        input: &str,
        _timestamp: f64,
    ) -> Result<bool, String> {
        (self.0)("claim_workflow_step", serde_json::json!({
            "snapshot_id":format!("snap_{}", uuid::Uuid::new_v4().simple()),
            "workflow_id":workflow,"step_name":step,"step_key":key,
            "input_payload":serde_json::from_str::<serde_json::Value>(input).map_err(|e| e.to_string())?
        }))?.as_bool().ok_or_else(|| "claim_workflow_step must return bool".into())
    }
    fn finish(
        &self,
        record: &StepSnapshotRecord,
        claim_status: &str,
        timestamp: f64,
    ) -> Result<(), String> {
        let mut record = record.clone();
        if claim_status == "uncertain" {
            record.status = claim_status.into();
        }
        self.save(&record, timestamp)
    }
}

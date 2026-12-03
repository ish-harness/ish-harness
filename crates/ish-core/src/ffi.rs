use crate::data_plane::{BlobTable, ObjectTable};
use crate::events::{
    encode_mailbox_payload, BoundedMailbox, EventOverflowPolicy, FlowControlQuota, MessageClass,
    SqliteMailbox,
};
use crate::interceptors::{
    build_otlp_span_json, project_otel_value, CycleDetector, GuardrailChecker, MetricsAccumulator,
};
use crate::persistence::{SharedStorageConnector, StorageConnector};
use crate::protocols::{
    plan_http_route, validate_http_request, validate_http_request_framing,
    validate_http_server_bind, A2AMessageLog, AcpSessionManager,
};
use crate::runner::{
    assemble_system_prompt, CoreRunner, PlanState, RunnerCheckpointOptions, RunnerConfig,
    ToolBackend,
};
use crate::search::{capture_environment_fingerprint, verify_environment_integrity, Bm25Index};
use async_trait::async_trait;
use parking_lot::Mutex as ParkingMutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::future::Future;
use std::os::raw::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DEFAULT_HTTP_MAX_BODY_BYTES: usize = 1_048_576;

fn shared_ffi_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build shared Tokio runtime for the C ABI")
    })
}

/// Run asynchronous FFI work on a Rust-owned thread. Do not call
/// `Runtime::block_on` on the foreign caller thread: runtimes such as cgo can
/// migrate goroutines between OS threads while a synchronous ABI call waits.
fn run_on_shared_ffi_runtime<T, F>(future: F) -> Result<T, String>
where
    T: Send,
    F: Future<Output = T> + Send,
{
    std::thread::scope(|scope| {
        let task = scope.spawn(move || shared_ffi_runtime().block_on(future));
        task.join()
            .map_err(|_| "Tokio FFI task panicked".to_string())
    })
}

/// Execute owned callback-capable FFI work on the shared runtime without
/// entering Tokio on the foreign caller thread. `Runtime::block_on` installs
/// a thread-local enter guard for its whole wait; that is unsafe around cgo
/// callbacks on Windows, where host callback activity can interleave with
/// synchronous FFI calls. Waiting on the spawned task with a plain executor
/// keeps the caller thread outside Tokio while Rust workers drive the task.
fn run_on_shared_ffi_runtime_no_enter<T, F>(future: F) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    futures::executor::block_on(shared_ffi_runtime().spawn(future))
        .map_err(|error| format!("Tokio FFI task failed: {error}"))
}

/// Run callback-driven workflow execution on a dedicated Rust-owned runtime
/// thread. Storage and step callbacks are dispatched to separate host threads,
/// so no Tokio enter guard crosses the C callback boundary. Isolating these
/// workflows from the shared runtime also avoids Windows cgo thread-local
/// context corruption when the workflow performs concurrent connector calls.
fn run_on_ffi_current_thread_runtime<T, F>(future: F) -> Result<T, String>
where
    T: Send,
    F: Future<Output = T> + Send,
{
    std::thread::scope(|scope| {
        let task = scope.spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("failed to build workflow FFI runtime: {error}"))
                .map(|runtime| runtime.block_on(future))
        });
        task.join()
            .map_err(|_| "Tokio workflow FFI task panicked".to_string())?
    })
}

async fn run_on_host_callback_thread<T, F>(name: &'static str, callback: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = result_tx.send(callback());
        })
        .map_err(|error| format!("failed to start {name} thread: {error}"))?;
    result_rx
        .await
        .map_err(|_| format!("{name} thread exited without returning a result"))
}

fn run_on_host_callback_thread_sync<T, F>(name: &'static str, callback: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.into())
        .spawn(callback)
        .map_err(|error| format!("failed to start {name} thread: {error}"))?
        .join()
        .map_err(|_| format!("{name} thread panicked"))
}

fn ensure_outside_tokio_runtime() -> Result<(), String> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("synchronous C ABI operations cannot be invoked from a Tokio runtime context; call them from a blocking thread".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod host_callback_thread_tests {
    use super::{
        run_on_ffi_current_thread_runtime, run_on_host_callback_thread,
        run_on_host_callback_thread_sync, run_on_shared_ffi_runtime_no_enter,
    };

    #[test]
    fn host_callbacks_run_without_tokio_context_even_when_called_inside_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());
            let async_callback = run_on_host_callback_thread("test-async-host-callback", || {
                tokio::runtime::Handle::try_current().is_ok()
            })
            .await
            .unwrap();
            let sync_callback = run_on_host_callback_thread_sync("test-sync-host-callback", || {
                tokio::runtime::Handle::try_current().is_ok()
            })
            .unwrap();
            assert!(!async_callback);
            assert!(!sync_callback);
        });
    }

    #[test]
    fn ffi_future_dispatch_does_not_enter_tokio_on_the_host_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());
            let callback_saw_runtime = run_on_shared_ffi_runtime_no_enter(async {
                run_on_host_callback_thread("test-isolated-ffi-callback", || {
                    tokio::runtime::Handle::try_current().is_ok()
                })
                .await
                .unwrap()
            })
            .unwrap();
            assert!(!callback_saw_runtime);
            assert!(tokio::runtime::Handle::try_current().is_ok());
        });
    }

    #[test]
    fn callback_workflow_runtime_isolated_from_host_and_callback_threads() {
        let result = run_on_ffi_current_thread_runtime(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());
            run_on_host_callback_thread("test-current-thread-workflow-callback", || {
                tokio::runtime::Handle::try_current().is_ok()
            })
            .await
            .unwrap()
        })
        .unwrap();
        assert!(
            !result,
            "host callback must not inherit Tokio runtime context"
        );
        assert!(tokio::runtime::Handle::try_current().is_err());
    }
}

pub fn validate_unique_tool_names(tools: &[Value]) -> Result<(), String> {
    let mut names = HashSet::new();
    for tool in tools {
        ish_data_plane::tool_backend::normalize_tool_execution_metadata(tool)?;
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        if !name.is_empty() && !names.insert(name) {
            return Err(format!("Duplicate tool name: {name}"));
        }
    }
    Ok(())
}

fn normalize_webhook_timeout_seconds(timeout_seconds: Option<f64>) -> Result<f64, String> {
    let timeout_seconds = timeout_seconds.unwrap_or(5.0);
    if !timeout_seconds.is_finite() {
        return Err("server.notify_webhook timeout_seconds must be a finite number".into());
    }
    Ok(timeout_seconds.clamp(0.1, 30.0))
}
use uuid::Uuid;

mod agent_request;
mod async_jobs;
mod context_memory;
mod eval;
mod events;
pub mod handles;
mod mcp;
mod permissions;
mod persistence;
mod persistence_snapshots;
mod sandbox_fs;
mod ssrf;
mod workflow;
use handles::close_registered_handle;
pub use handles::{global_registry, EventSubscription, UniversalHandleRegistry};

/// Attach process-local handles named by an `agent.run` request to its shared
/// runner configuration. All language bindings use this helper so opaque
/// handles are resolved and validated consistently.
pub fn configure_agent_handles(
    args: &Value,
    reg: &UniversalHandleRegistry,
    config: &mut RunnerConfig,
) -> Result<(), String> {
    let context_handle = args
        .get("context_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| {
                    tool.get("operation")
                        .and_then(Value::as_str)
                        .is_some_and(|operation| operation.starts_with("context."))
                })
                .and_then(|tool| tool.pointer("/base_payload/handle"))
                .and_then(Value::as_str)
        });
    if let Some(handle) = context_handle {
        config.context_store = Some(
            reg.contexts
                .get(handle)
                .ok_or("Invalid context handle")?
                .clone(),
        );
    }
    config.context_publish_excluded_tools = args
        .get("subagents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|subagent| subagent.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();

    if let Some(handle) = args.get("blob_table_handle").and_then(Value::as_str) {
        config.blob_table = Some(
            reg.blob_tables
                .get(handle)
                .ok_or("Invalid blob table handle")?
                .clone(),
        );
    }
    if let Some(handle) = args.get("object_table_handle").and_then(Value::as_str) {
        config.object_table = Some(
            reg.object_tables
                .get(handle)
                .ok_or("Invalid object table handle")?
                .clone(),
        );
    }
    if let Some(handle) = args.get("persistence_handle").and_then(Value::as_str) {
        config.wal_logger = Some(
            reg.persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?
                .clone(),
        );
    }
    if let Some(handle) = args.get("data_policy_handle").and_then(Value::as_str) {
        config.data_plane_policy = Some(
            reg.data_plane_policies
                .get(handle)
                .ok_or("Invalid data policy handle")?
                .clone(),
        );
    }
    if let Some(handle) = args.get("secret_masker_handle").and_then(Value::as_str) {
        config.secret_masker = Some(
            reg.maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?
                .clone(),
        );
    }
    Ok(())
}

/// Apply shared request defaults and validation before any language binding
/// constructs a runner. This keeps presets and cost controls consistent.
pub fn normalize_agent_request(args: &Value) -> Result<Value, String> {
    let mut normalized = args.clone();
    validate_shared_agent_options(&normalized)?;
    crate::engine::agent_presets::apply_agent_preset(&mut normalized)?;
    // The output limit is provider configuration, so derive the compaction
    // reply reserve here for every binding that enters through the shared
    // request normalizer. An explicit internal value remains authoritative.
    if let Some(object) = normalized.as_object_mut() {
        if !object.contains_key("context_max_output_tokens") {
            if let Some(limit) = model_output_limit(object.get("model")) {
                object.insert("context_max_output_tokens".into(), Value::from(limit));
            }
        }
    }
    validate_cost_configuration(&normalized)?;
    Ok(normalized)
}

/// Validate option values whose policy is shared by all host-language agent
/// builders. Bindings may call this during construction for early feedback;
/// agent execution calls it again through `normalize_agent_request`.
pub fn validate_shared_agent_options(args: &Value) -> Result<(), String> {
    if let Some(value) = args
        .get("on_budget_exceeded")
        .filter(|value| !value.is_null())
    {
        if !value
            .as_str()
            .is_some_and(|behavior| matches!(behavior, "raise" | "summarize_and_exit"))
        {
            return Err("on_budget_exceeded must be 'raise' or 'summarize_and_exit'".into());
        }
    }
    if let Some(value) = args
        .get("context_window_tokens")
        .filter(|value| !value.is_null())
    {
        if !value
            .as_u64()
            .is_some_and(|number| number > 0 && number <= usize::MAX as u64)
        {
            return Err("context_window_tokens must be a positive integer or None".into());
        }
    }
    if let Some(value) = args
        .get("max_unfolded_calls")
        .filter(|value| !value.is_null())
    {
        if value
            .as_u64()
            .is_none_or(|number| number > usize::MAX as u64)
        {
            return Err("max_unfolded_calls must be a non-negative integer".into());
        }
    }
    Ok(())
}

fn model_output_limit(config: Option<&Value>) -> Option<u64> {
    fn visit(value: &Value, limits: &mut Vec<u64>) {
        if let Some(limit) = value
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0 && *n <= u32::MAX as u64)
        {
            limits.push(limit);
        }
        if let Some(object) = value.as_object() {
            for (key, child) in object {
                if key != "max_output_tokens" {
                    visit(child, limits);
                }
            }
        } else if let Some(array) = value.as_array() {
            for child in array {
                visit(child, limits);
            }
        }
    }
    let mut limits = Vec::new();
    if let Some(config) = config {
        visit(config, &mut limits);
    }
    limits.into_iter().max()
}

/// Build the Rust-owned base system prompt and include portable subagent
/// descriptions for model-facing dispatch. If a host already assembled the
/// same descriptions through `prompt.assemble`, retain that prompt as-is.
pub fn prepare_agent_system_prompt(args: &Value) -> String {
    let mut prompt = args
        .get("system_prompt")
        .or_else(|| args.get("instructions"))
        .and_then(Value::as_str)
        .unwrap_or(crate::engine::DEFAULT_AGENT_SYSTEM_PROMPT)
        .to_string();
    let Some(definitions) = args.get("subagents").and_then(Value::as_array) else {
        return prompt;
    };
    let configured = definitions
        .iter()
        .filter_map(|definition| {
            let name = definition.get("name")?.as_str()?;
            let description = definition
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Subagent {name}"));
            Some((name.to_string(), description))
        })
        .collect::<Vec<_>>();
    let missing = configured
        .into_iter()
        .filter(|(name, description)| !prompt.contains(&format!("- `{name}`: {description}")))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        if prompt.contains("### Available Subagents") {
            for (name, description) in missing {
                prompt.push_str(&format!("\n- `{name}`: {description}"));
            }
        } else {
            prompt = assemble_system_prompt(&prompt, &missing, &[], None);
        }
    }
    prompt
}

fn default_checkpoint_execution_fingerprint(args: &Value) -> String {
    let mut identity = args.clone();
    if let Value::Object(map) = &mut identity {
        map.remove("checkpoint_run_id");
        map.remove("resume_checkpoint");
        map.remove("execution_fingerprint");
    }
    crate::fingerprint::hash_json_without_credentials(&identity)
}

/// Parse the optional W3C parent context from a normalized agent request.
/// Both the C ABI and native language adapters use this validation path.
pub fn parse_agent_trace_context(
    args: &Value,
) -> Result<Option<ish_data_plane::interceptors::TraceContext>, String> {
    match args.get("trace_context") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let traceparent = value
                .get("traceparent")
                .and_then(Value::as_str)
                .ok_or("trace_context.traceparent is required and must be a string")?;
            let tracestate = value
                .get("tracestate")
                .map(|value| {
                    value
                        .as_str()
                        .ok_or("trace_context.tracestate must be a string or null")
                })
                .transpose()?;
            ish_data_plane::interceptors::TraceContext::parse(traceparent, tracestate)
                .map(Some)
                .map_err(|error| format!("Invalid trace context: {error}"))
        }
    }
}

/// Parse the runner checkpoint controls from a normalized `agent.run` request.
/// The C ABI and native language adapters use this helper so checkpoint
/// validation and default execution fingerprints stay consistent.
pub fn validate_runner_checkpoint_controls(
    checkpoint_run_id: Option<&str>,
    checkpoint_resume: bool,
    checkpoint_fingerprint: Option<&str>,
) -> Result<(), String> {
    match checkpoint_run_id {
        Some(run_id) if run_id.trim().is_empty() || run_id.len() > 128 => {
            Err("checkpoint_run_id must be non-empty and at most 128 bytes".into())
        }
        None if checkpoint_resume || checkpoint_fingerprint.is_some() => Err(
            "checkpoint_run_id is required when resume_checkpoint or execution_fingerprint is set"
                .into(),
        ),
        _ => Ok(()),
    }
}

pub fn runner_checkpoint_options(args: &Value) -> Result<Option<RunnerCheckpointOptions>, String> {
    let checkpoint_run_id = args.get("checkpoint_run_id").and_then(Value::as_str);
    let checkpoint_resume = args
        .get("resume_checkpoint")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let checkpoint_fingerprint = args
        .get("execution_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    validate_runner_checkpoint_controls(
        checkpoint_run_id,
        checkpoint_resume,
        checkpoint_fingerprint.as_deref(),
    )?;
    match checkpoint_run_id {
        Some(run_id) => {
            let derived = default_checkpoint_execution_fingerprint(args);
            Ok(Some(RunnerCheckpointOptions {
                run_id: run_id.to_string(),
                resume: checkpoint_resume,
                execution_fingerprint: checkpoint_fingerprint.unwrap_or(derived),
            }))
        }
        None => Ok(None),
    }
}

static ABI_OPERATION_SCHEMAS: OnceLock<Value> = OnceLock::new();

fn abi_operation_schemas() -> &'static Value {
    ABI_OPERATION_SCHEMAS.get_or_init(|| {
        let catalog: Value =
            serde_json::from_str(include_str!("../schemas/operation-schemas.json"))
                .expect("embedded ISH ABI operation schemas must be valid JSON");
        let errors = crate::abi::validate_operation_catalog(&catalog);
        assert!(
            errors.is_empty(),
            "embedded ISH ABI operation catalog is invalid: {}",
            errors.join("; ")
        );
        catalog
    })
}

fn strip_provider_annotations(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .filter(|(key, _)| key != "x-ish-unfoldable" && key != "x-ish-unfold-strategy")
                .map(|(key, value)| (key, strip_provider_annotations(value)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(strip_provider_annotations).collect())
        }
        other => other,
    }
}

/// JSON-configured tool adapter for language-neutral agent calls. A host SDK
/// can describe tools using a Rust core operation and schema without moving
/// agent loop or policy decisions into that SDK.
struct JsonOperationTool {
    name: String,
    description: String,
    operation: String,
    result_text_field: Option<String>,
    base_payload: Value,
    schema: Value,
    secret_paths: Vec<String>,
    approval_required: bool,
    approved_arguments: Arc<ParkingMutex<Vec<Value>>>,
    exposed: bool,
    handles_are_raw: bool,
    read_only: bool,
    return_direct: bool,
    parallel_safe: bool,
    mutates: bool,
    unfoldable: bool,
    unfold_strategy: Option<String>,
    skill_gate: Option<(crate::skills::SkillCatalog, String)>,
}

/// Construct the shared Rust operation-backed tool used by every language
/// binding. `spec` follows the `agent.run` tool descriptor contract.
pub fn json_operation_tool(
    spec: &Value,
    approved_actions: &[Value],
) -> Result<Arc<dyn ToolBackend>, String> {
    json_operation_tool_with_skill_gate(spec, approved_actions, None)
}

pub fn json_operation_tool_with_skill_gate(
    spec: &Value,
    approved_actions: &[Value],
    skill_gate: Option<(crate::skills::SkillCatalog, String)>,
) -> Result<Arc<dyn ToolBackend>, String> {
    let name = spec
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or("Rust operation tool requires a non-empty name")?;
    let operation = spec
        .get("operation")
        .and_then(Value::as_str)
        .filter(|operation| !operation.is_empty())
        .ok_or_else(|| format!("Rust operation tool '{name}' requires an operation"))?;
    if matches!(operation, "agent.run" | "workflow.run_step") {
        return Err(format!(
            "{operation} cannot recursively invoke itself as a tool"
        ));
    }
    let secret_paths = spec
        .get("secret_inputs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let approval_required = spec
        .get("requires_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let approved_arguments = approved_actions
        .iter()
        .filter(|action| action.get("name").and_then(Value::as_str) == Some(name))
        .filter_map(|action| action.get("arguments").cloned())
        .collect();
    let metadata = ish_data_plane::tool_backend::normalize_tool_execution_metadata(spec)?;
    Ok(Arc::new(JsonOperationTool {
        name: name.to_string(),
        description: spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        operation: operation.to_string(),
        result_text_field: spec
            .get("result_text_field")
            .and_then(Value::as_str)
            .map(str::to_string),
        base_payload: spec
            .get("base_payload")
            .cloned()
            .unwrap_or_else(|| json!({})),
        schema: spec
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type":"object","properties":{}})),
        secret_paths,
        approval_required,
        approved_arguments: Arc::new(ParkingMutex::new(approved_arguments)),
        exposed: spec
            .get("exposed_to_model")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        handles_are_raw: spec
            .get("raw_handles")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        read_only: metadata.read_only,
        return_direct: spec
            .get("return_direct")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        parallel_safe: metadata.parallel_safe.unwrap_or(metadata.read_only),
        mutates: metadata.mutates,
        unfoldable: spec
            .get("unfoldable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        unfold_strategy: spec
            .get("unfold_strategy")
            .and_then(Value::as_str)
            .map(str::to_string),
        skill_gate,
    }))
}

/// Adapter for a tool implemented in the host SDK. The callback contract is
/// deliberately synchronous and JSON-based so it can be implemented by any
/// C-ABI consumer; agent scheduling and lifecycle remain in the Rust runner.
struct HostCallbackTool {
    name: String,
    description: String,
    schema: Value,
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    read_only: bool,
    return_direct: bool,
    exposed: bool,
    approval_required: bool,
    secret_paths: Vec<String>,
    raw_handles: bool,
    parallel_safe: bool,
    mutates: bool,
    unfoldable: bool,
    unfold_strategy: Option<String>,
    skill_gate: Option<(crate::skills::SkillCatalog, String)>,
    approved_arguments: Arc<ParkingMutex<Vec<Value>>>,
}

// The C ABI contract requires callback state to be safe for concurrent calls.
unsafe impl Send for HostCallbackTool {}
unsafe impl Sync for HostCallbackTool {}

#[async_trait]
impl ToolBackend for HostCallbackTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn return_direct(&self) -> bool {
        self.return_direct
    }
    fn exposed_to_model(&self) -> bool {
        self.exposed
    }

    fn available_to_model(&self) -> bool {
        self.skill_gate.as_ref().is_none_or(|(catalog, name)| {
            catalog.active_skills().iter().any(|active| active == name)
        })
    }
    fn requires_approval(&self) -> Result<bool, String> {
        Ok(self.approval_required)
    }
    fn approval_granted(&self) -> bool {
        false
    }
    fn approval_granted_for(&self, arguments: &Value) -> bool {
        let mut approved = self.approved_arguments.lock();
        if let Some(index) = approved.iter().position(|value| value == arguments) {
            approved.remove(index);
            true
        } else {
            false
        }
    }
    fn secret_input_paths(&self) -> Vec<String> {
        self.secret_paths.clone()
    }
    fn raw_handles(&self) -> bool {
        self.raw_handles
    }
    fn parallel_safe(&self) -> bool {
        self.parallel_safe
    }
    fn mutates(&self) -> bool {
        self.mutates
    }

    fn is_unfoldable(&self) -> bool {
        self.unfoldable
    }

    fn unfold_strategy(&self) -> Option<String> {
        self.unfold_strategy.clone()
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        false
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        let name = CString::new(self.name.as_str())
            .map_err(|error| format!("Invalid host tool name: {error}"))?;
        let arguments = CString::new(arguments.to_string())
            .map_err(|error| format!("Invalid host tool arguments: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        // Keep foreign host callbacks off Tokio workers. A dedicated native
        // thread also avoids leaving Tokio runtime TLS attached to threads that
        // a host runtime (notably Go's cgo bridge on Windows) temporarily adopts.
        let (status, output) = run_on_host_callback_thread("ish-host-tool-callback", move || {
            let mut result = std::ptr::null();
            // SAFETY: the ABI contract requires callback state to outlive the
            // run, and the blocking task is joined before this call completes.
            let status = unsafe {
                callback(
                    name.as_ptr(),
                    arguments.as_ptr(),
                    &mut result,
                    user_data as *mut c_void,
                )
            };
            if result.is_null() {
                return Err("Host tool callback returned a null result".to_string());
            }
            // SAFETY: the host owns the NUL-terminated result until release.
            let output = unsafe { CStr::from_ptr(result) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: release receives the exact pointer returned by callback.
            unsafe { release(result, user_data as *mut c_void) };
            Ok((status, output))
        })
        .await??;
        if status == 0 {
            Ok(output)
        } else {
            Err(output)
        }
    }
}

#[cfg(test)]
mod host_tool_callback_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn shared_agent_option_validation_is_strict() {
        assert!(validate_shared_agent_options(
            &json!({"context_window_tokens": 1, "max_unfolded_calls": 0, "on_budget_exceeded":"raise"})
        )
        .is_ok());
        assert_eq!(
            validate_shared_agent_options(&json!({"on_budget_exceeded":"ignore"})).unwrap_err(),
            "on_budget_exceeded must be 'raise' or 'summarize_and_exit'"
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"context_window_tokens": 0})).unwrap_err(),
            "context_window_tokens must be a positive integer or None"
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"context_window_tokens": true})).unwrap_err(),
            "context_window_tokens must be a positive integer or None"
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"max_unfolded_calls": -1})).unwrap_err(),
            "max_unfolded_calls must be a non-negative integer"
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"max_unfolded_calls": true})).unwrap_err(),
            "max_unfolded_calls must be a non-negative integer"
        );
    }

    #[test]
    fn normalized_context_reserve_uses_largest_valid_model_output_limit() {
        let request = json!({
            "model": {"providers": [
                {"provider": "openai_chat", "max_output_tokens": 32},
                {"provider": "anthropic", "max_output_tokens": 48}
            ]}
        });
        let normalized = normalize_agent_request(&request).unwrap();
        assert_eq!(normalized["context_max_output_tokens"], 48);

        let explicit = json!({"model":{"max_output_tokens":48},"context_max_output_tokens":7});
        assert_eq!(
            normalize_agent_request(&explicit).unwrap()["context_max_output_tokens"],
            7
        );

        // At a 64-token context window, a 40-token output cap plus the
        // six-token safety reserve puts compaction exactly at 18 tokens.
        let normalized = normalize_agent_request(&json!({
            "context_window_tokens": 64,
            "model": {"max_output_tokens": 40}
        }))
        .unwrap();
        let limit = normalized["context_window_tokens"].as_u64().unwrap();
        let reply = normalized["context_max_output_tokens"].as_u64().unwrap();
        let threshold = limit - reply - (limit / 10).max(1);
        assert_eq!(threshold, 18);
    }

    struct ConcurrentCallState {
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    #[test]
    fn duplicate_agent_tool_names_are_rejected_before_dispatch() {
        let tools = vec![json!({"name":"lookup"}), json!({"name":"lookup"})];
        assert_eq!(
            validate_unique_tool_names(&tools).unwrap_err(),
            "Duplicate tool name: lookup"
        );
        assert!(validate_unique_tool_names(&[json!({"name":"lookup"})]).is_ok());
        assert_eq!(
            validate_unique_tool_names(&[json!({"name":"lookup", "read_only":"false"})])
                .unwrap_err(),
            "read_only must be a boolean or None"
        );
    }

    unsafe extern "C" fn tool_callback(
        name: *const c_char,
        arguments: *const c_char,
        result: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        let name = CStr::from_ptr(name).to_string_lossy();
        let arguments = CStr::from_ptr(arguments).to_string_lossy();
        let output = CString::new(format!("{name}:{arguments}"))
            .unwrap()
            .into_raw();
        *result = output;
        0
    }

    unsafe extern "C" fn release_result(result: *const c_char, user_data: *mut c_void) {
        drop(CString::from_raw(result as *mut c_char));
        (*(user_data as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn concurrent_tool_callback(
        _name: *const c_char,
        _arguments: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let state = &*(user_data as *const ConcurrentCallState);
        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_active.fetch_max(active, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(40));
        state.active.fetch_sub(1, Ordering::SeqCst);
        *result = CString::new("ok").unwrap().into_raw();
        0
    }

    unsafe extern "C" fn release_concurrent_result(result: *const c_char, _user_data: *mut c_void) {
        drop(CString::from_raw(result as *mut c_char));
    }

    #[tokio::test]
    async fn host_callback_results_are_copied_and_released_once() {
        let releases = AtomicUsize::new(0);
        let tool = HostCallbackTool {
            name: "echo".into(),
            description: "Echo JSON arguments".into(),
            schema: json!({"type":"object"}),
            callback: tool_callback,
            release: release_result,
            user_data: &releases as *const AtomicUsize as usize,
            read_only: true,
            return_direct: false,
            exposed: true,
            approval_required: false,
            secret_paths: Vec::new(),
            raw_handles: false,
            parallel_safe: true,
            mutates: false,
            unfoldable: true,
            unfold_strategy: Some("zip".into()),
            skill_gate: None,
            approved_arguments: Arc::new(ParkingMutex::new(Vec::new())),
        };

        assert!(tool.is_unfoldable());
        assert_eq!(tool.unfold_strategy().as_deref(), Some("zip"));
        let result = tool.call(json!({"value": 7})).await.unwrap();
        assert_eq!(result, r#"echo:{"value":7}"#);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn synchronous_host_callbacks_can_overlap_on_the_blocking_pool() {
        let state = ConcurrentCallState {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        };
        let user_data = &state as *const ConcurrentCallState as usize;
        let make_tool = |name: &str| HostCallbackTool {
            name: name.to_string(),
            description: "Concurrent callback test".into(),
            schema: json!({"type":"object"}),
            callback: concurrent_tool_callback,
            release: release_concurrent_result,
            user_data,
            read_only: true,
            return_direct: false,
            exposed: true,
            approval_required: false,
            secret_paths: Vec::new(),
            raw_handles: false,
            parallel_safe: true,
            mutates: false,
            unfoldable: false,
            unfold_strategy: None,
            skill_gate: None,
            approved_arguments: Arc::new(ParkingMutex::new(Vec::new())),
        };
        let first = make_tool("first");
        let second = make_tool("second");

        let (first_result, second_result) = tokio::join!(
            first.call(json!({"value":"a"})),
            second.call(json!({"value":"b"}))
        );

        assert_eq!(first_result.unwrap(), "ok");
        assert_eq!(second_result.unwrap(), "ok");
        assert_eq!(state.max_active.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rust_operation_tool_uses_portable_unfold_settings() {
        let tool = json_operation_tool(
            &json!({
                "name": "lookup_many",
                "operation": "memory.search",
                "unfoldable": true,
                "unfold_strategy": "cartesian_product"
            }),
            &[],
        )
        .unwrap();
        assert!(tool.is_unfoldable());
        assert_eq!(tool.unfold_strategy().as_deref(), Some("cartesian_product"));
    }

    #[test]
    fn skill_bound_rust_operation_tool_tracks_shared_activation_state() {
        let catalog = crate::skills::SkillCatalog::new();
        catalog.register("review", "Review documents", "Use the review tool.");
        let tool = json_operation_tool_with_skill_gate(
            &json!({"name":"review_document","operation":"context.list"}),
            &[],
            Some((catalog.clone(), "review".to_string())),
        )
        .unwrap();

        assert!(!tool.available_to_model());
        assert!(catalog.activate("review", None).is_some());
        assert!(tool.available_to_model());
        catalog.deactivate("review");
        assert!(!tool.available_to_model());
    }

    #[tokio::test]
    async fn rust_operation_tool_returns_configured_text_field_verbatim() {
        let created: Value = serde_json::from_str(&ish_invoke_json("memory.create", "{}"))
            .expect("memory.create returns JSON");
        let handle = created["data"]["handle"].as_str().unwrap();
        let stored = json!({
            "handle": handle,
            "key": "router",
            "content": "Preserve the route configuration.",
            "scope": "ops"
        });
        let stored: Value =
            serde_json::from_str(&ish_invoke_json("memory.store", &stored.to_string()))
                .expect("memory.store returns JSON");
        assert_eq!(stored["ok"], true);

        let tool = json_operation_tool(
            &json!({
                "name": "recall_memory",
                "operation": "memory.recall",
                "result_text_field": "text",
                "base_payload": {"handle": handle}
            }),
            &[],
        )
        .unwrap();
        assert_eq!(
            tool.call(json!({"query":"router","scope":"ops"}))
                .await
                .unwrap(),
            "[OPS] router: Preserve the route configuration."
        );
        let _ = ish_invoke_json("handle.close", &json!({"handle":handle}).to_string());
    }
}

#[async_trait]
impl ToolBackend for JsonOperationTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn return_direct(&self) -> bool {
        self.return_direct
    }

    fn parallel_safe(&self) -> bool {
        self.parallel_safe
    }

    fn mutates(&self) -> bool {
        self.mutates
    }
    fn is_unfoldable(&self) -> bool {
        self.unfoldable
    }
    fn unfold_strategy(&self) -> Option<String> {
        self.unfold_strategy.clone()
    }

    fn secret_input_paths(&self) -> Vec<String> {
        self.secret_paths.clone()
    }

    fn exposed_to_model(&self) -> bool {
        self.exposed
    }

    fn available_to_model(&self) -> bool {
        self.skill_gate.as_ref().is_none_or(|(catalog, name)| {
            catalog.active_skills().iter().any(|active| active == name)
        })
    }

    fn raw_handles(&self) -> bool {
        self.handles_are_raw
    }

    fn requires_approval(&self) -> Result<bool, String> {
        Ok(self.approval_required)
    }

    fn approval_granted(&self) -> bool {
        false
    }

    fn approval_granted_for(&self, arguments: &Value) -> bool {
        let mut approved = self.approved_arguments.lock();
        if let Some(index) = approved.iter().position(|value| value == arguments) {
            approved.remove(index);
            true
        } else {
            false
        }
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        let mut payload = arguments.as_object().cloned().unwrap_or_default();
        // Fixed host configuration (for example a sandbox handle) takes
        // precedence over values supplied by model-generated arguments.
        if let Some(base) = self.base_payload.as_object() {
            payload.extend(base.clone());
        }
        let response: Value = serde_json::from_str(&ish_invoke_json(
            &self.operation,
            &Value::Object(payload.clone()).to_string(),
        ))
        .map_err(|e| format!("Invalid core operation response: {e}"))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            let data = response.get("data").cloned().unwrap_or(Value::Null);
            if let Some(field) = &self.result_text_field {
                return data
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        format!("Core tool operation omitted text result field '{field}'")
                    });
            }
            Ok(data.to_string())
        } else {
            Err(response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Core tool operation failed")
                .to_string())
        }
    }
}

pub(super) fn next_handle(prefix: &str) -> String {
    format!("{}_{}", prefix, &Uuid::new_v4().simple().to_string()[..8])
}

fn error_envelope(error: String) -> Value {
    if let Some(payload) = error.strip_prefix("ISH_APPROVAL_REQUIRED:") {
        if let Ok(details) = serde_json::from_str::<Value>(payload) {
            return json!({
                "ok": false,
                "error": "Approval required",
                "code": "approval_required",
                "details": details,
            });
        }
    }
    json!({"ok": false, "error": error})
}

pub type IshPolicyCheckCallback = unsafe extern "C" fn(*const c_char, *mut c_void) -> i32;
pub type IshStreamEventCallback = unsafe extern "C" fn(*const c_char, *mut c_void);
/// Host policy callback that writes a borrowed JSON decision through `result`.
/// Return 0 on success; the matching free callback releases the result.
pub type IshPolicyDecisionCallback =
    unsafe extern "C" fn(*const c_char, *mut *const c_char, *mut c_void) -> i32;
pub type IshPolicyDecisionFreeCallback = unsafe extern "C" fn(*const c_char, *mut c_void);
/// Lifecycle callback. The borrowed JSON request contains `event`, `context`,
/// and optional `chunk`. Return 0 and write a JSON `LifecycleContext` through
/// `result` to apply mutations; return 1 for no changes; other values fail.
pub type IshLifecycleCallback =
    unsafe extern "C" fn(*const c_char, *mut *const c_char, *mut c_void) -> i32;
pub type IshLifecycleResultFreeCallback = unsafe extern "C" fn(*const c_char, *mut c_void);
/// Host-language tool callback. Status 0 means success; a nonzero status turns
/// the result text into a recoverable tool error. The matching release callback
/// is invoked after Rust copies the result.
pub type IshToolCallCallback =
    unsafe extern "C" fn(*const c_char, *const c_char, *mut *const c_char, *mut c_void) -> i32;
pub type IshToolResultFreeCallback = unsafe extern "C" fn(*const c_char, *mut c_void);
/// Host storage operation callback. It receives one JSON request and writes
/// one JSON response. The response is copied before its release callback runs.
pub type IshStorageCallback =
    unsafe extern "C" fn(*const c_char, *mut *const c_char, *mut c_void) -> i32;
pub type IshStorageResultFreeCallback = unsafe extern "C" fn(*const c_char, *mut c_void);
/// Called exactly once when the last Rust reference to a registered connector
/// is dropped after its persistence handle is closed.
pub type IshStorageCloseCallback = unsafe extern "C" fn(*mut c_void);
/// Host model callback. Receives a serialized HostModelRequest and writes a
/// serialized ModelResponse. Status zero means success; the paired release
/// callback is invoked after Rust copies the response. It may be called on a
/// native callback thread and concurrently with other callbacks.
pub type IshModelCallCallback =
    unsafe extern "C" fn(*const c_char, *mut *const c_char, *mut c_void) -> i32;
pub type IshModelResultFreeCallback = unsafe extern "C" fn(*const c_char, *mut c_void);
/// Opaque, thread-safe cancellation handle for a Rust-owned agent stream.
pub struct IshCancellationToken {
    token: CancellationToken,
}

struct CDataPlaneAccessControl {
    callback: IshPolicyCheckCallback,
    user_data: usize,
}

// The public C contract requires callback state to be valid and thread-safe
// for concurrent invocation; storing the opaque pointer as an integer avoids
// exposing a raw pointer to Rust's Send/Sync auto-trait analysis.
unsafe impl Send for CDataPlaneAccessControl {}
unsafe impl Sync for CDataPlaneAccessControl {}

impl crate::permissions::DataPlaneAccessControl for CDataPlaneAccessControl {
    fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String> {
        let request = json!({
            "calling_agent": calling_agent,
            "source_tool": source_tool,
            "target_tool": target_tool,
            "payload_length": payload_length,
        });
        let request = CString::new(request.to_string())
            .map_err(|error| format!("Invalid policy request JSON: {error}"))?;
        let callback = self.callback;
        let user_data = self.user_data;
        let decision = run_on_host_callback_thread_sync("ish-policy-callback", move || unsafe {
            callback(request.as_ptr(), user_data as *mut c_void)
        })?;
        match decision {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err("C policy callback returned an invalid decision; expected 0 or 1".into()),
        }
    }
}

struct CJsonDataPlaneAccessControl {
    callback: IshPolicyDecisionCallback,
    release: IshPolicyDecisionFreeCallback,
    user_data: usize,
}

unsafe impl Send for CJsonDataPlaneAccessControl {}
unsafe impl Sync for CJsonDataPlaneAccessControl {}

impl CJsonDataPlaneAccessControl {
    fn decision(
        &self,
        action: crate::permissions::PolicyCallbackAction,
        request: Value,
    ) -> Result<crate::permissions::PolicyCallbackDecision, String> {
        let request = CString::new(request.to_string())
            .map_err(|error| format!("Invalid policy request JSON: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let (status, result_text) =
            run_on_host_callback_thread_sync("ish-policy-decision-callback", move || {
                let mut result_ptr = std::ptr::null();
                let status = unsafe {
                    callback(request.as_ptr(), &mut result_ptr, user_data as *mut c_void)
                };
                if result_ptr.is_null() {
                    return Ok((status, None));
                }
                let result_text = unsafe { CStr::from_ptr(result_ptr) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| format!("C policy callback returned invalid UTF-8: {error}"));
                unsafe { release(result_ptr, user_data as *mut c_void) };
                result_text.map(|text| (status, Some(text)))
            })??;
        if status != 0 {
            return Err(format!(
                "C policy decision callback failed with status {status}"
            ));
        }
        let result_text = result_text
            .ok_or_else(|| format!("C policy decision callback failed with status {status}"))?;
        let parsed = serde_json::from_str::<Value>(&result_text)
            .map_err(|error| format!("C policy callback returned invalid JSON: {error}"));
        crate::permissions::normalize_policy_callback_result(action, &parsed?)
    }
}

impl crate::permissions::DataPlaneAccessControl for CJsonDataPlaneAccessControl {
    fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String> {
        Ok(self
            .decision(
                crate::permissions::PolicyCallbackAction::Authorize,
                json!({
                    "action": "authorize",
                    "calling_agent": calling_agent,
                    "source_tool": source_tool,
                    "target_tool": target_tool,
                    "payload_length": payload_length,
                }),
            )?
            .allowed)
    }

    fn sanitize_payload(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        let decision = self.decision(
            crate::permissions::PolicyCallbackAction::Sanitize,
            json!({
                "action": "sanitize",
                "calling_agent": calling_agent,
                "source_tool": source_tool,
                "target_tool": target_tool,
                "payload": payload,
            }),
        )?;
        if !decision.allowed {
            return Err(decision
                .reason
                .unwrap_or_else(|| "Custom policy denied sanitization".to_string()));
        }
        Ok(decision.sanitized_payload)
    }
}

struct CJsonLifecycleObserver {
    callback: IshLifecycleCallback,
    release: IshLifecycleResultFreeCallback,
    user_data: usize,
}

unsafe impl Send for CJsonLifecycleObserver {}
unsafe impl Sync for CJsonLifecycleObserver {}

#[async_trait::async_trait]
impl crate::interceptors::LifecycleObserver for CJsonLifecycleObserver {
    async fn dispatch(
        &self,
        event: crate::interceptors::LifecycleEvent,
        context: &mut crate::interceptors::LifecycleContext,
        chunk: Option<&str>,
    ) -> Result<(), String> {
        let request = CString::new(
            json!({
                "event": event.as_str(),
                "context": context,
                "chunk": chunk,
            })
            .to_string(),
        )
        .map_err(|error| format!("Invalid lifecycle request JSON: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let (status, result_text) =
            run_on_host_callback_thread("ish-lifecycle-callback", move || {
                let mut result_ptr = std::ptr::null();
                let status = unsafe {
                    callback(request.as_ptr(), &mut result_ptr, user_data as *mut c_void)
                };
                if result_ptr.is_null() {
                    return Ok((status, None));
                }
                let text = unsafe { CStr::from_ptr(result_ptr) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| format!("Lifecycle context is not UTF-8: {error}"));
                unsafe { release(result_ptr, user_data as *mut c_void) };
                text.map(|text| (status, Some(text)))
            })
            .await??;
        if status == 0 {
            let result_text =
                result_text.ok_or("C lifecycle callback returned success without a context")?;
            *context = serde_json::from_str::<crate::interceptors::LifecycleContext>(&result_text)
                .map_err(|error| format!("Invalid lifecycle context JSON: {error}"))?;
            Ok(())
        } else {
            if status == 1 {
                Ok(())
            } else {
                Err(format!("C lifecycle callback failed with status {status}"))
            }
        }
    }

    fn dispatch_chunk(
        &self,
        context: &crate::interceptors::LifecycleContext,
        chunk: &str,
    ) -> Result<(), String> {
        let request = CString::new(
            json!({
                "event": "model_chunk",
                "context": context,
                "chunk": chunk,
            })
            .to_string(),
        )
        .map_err(|error| format!("Invalid lifecycle chunk request JSON: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let status = run_on_host_callback_thread_sync("ish-lifecycle-chunk-callback", move || {
            let mut result_ptr = std::ptr::null();
            let status =
                unsafe { callback(request.as_ptr(), &mut result_ptr, user_data as *mut c_void) };
            if !result_ptr.is_null() {
                unsafe { release(result_ptr, user_data as *mut c_void) };
            }
            status
        })?;
        match status {
            0 | 1 => Ok(()),
            status => Err(format!(
                "C lifecycle chunk callback failed with status {status}"
            )),
        }
    }
}

/// Synchronous C-ABI adapter for host model providers. The Rust model trait is
/// async, while the callback stays synchronous so C-ABI hosts share one buffer
/// ownership and lifetime contract.
struct CHostModelCallback {
    callback: IshModelCallCallback,
    release: IshModelResultFreeCallback,
    user_data: usize,
}

/// Fill optional host-model response fields with the shared defaults before
/// deserializing into the engine's required ModelResponse representation.
pub fn normalize_host_model_response(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.entry("content").or_insert(Value::Null);
        object.entry("tool_calls").or_insert_with(|| json!([]));
        object.entry("prompt_tokens").or_insert_with(|| json!(0));
        object
            .entry("cached_prompt_tokens")
            .or_insert_with(|| json!(0));
        object
            .entry("cache_write_tokens")
            .or_insert_with(|| json!(0));
        object
            .entry("completion_tokens")
            .or_insert_with(|| json!(0));
        object.entry("reasoning_tokens").or_insert_with(|| json!(0));
        let prompt = object
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion = object
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        object
            .entry("total_tokens")
            .or_insert_with(|| json!(prompt.saturating_add(completion)));
        object.entry("latency_ms").or_insert_with(|| json!(0.0));
        object.entry("provider").or_insert_with(|| json!("host"));
        object.entry("model").or_insert_with(|| json!("custom"));
    }
}

#[cfg(test)]
mod host_model_response_tests {
    use super::normalize_host_model_response;
    use serde_json::{json, Value};

    #[test]
    fn host_model_defaults_are_normalized_in_rust() {
        let mut response: Value = json!({"prompt_tokens": 2, "completion_tokens": 3});
        normalize_host_model_response(&mut response);
        assert_eq!(response["content"], Value::Null);
        assert_eq!(response["tool_calls"], json!([]));
        assert_eq!(response["prompt_tokens"], 2);
        assert_eq!(response["completion_tokens"], 3);
        assert_eq!(response["total_tokens"], 5);
        assert_eq!(response["provider"], "host");
        assert_eq!(response["model"], "custom");
    }
}

unsafe impl Send for CHostModelCallback {}
unsafe impl Sync for CHostModelCallback {}

#[async_trait]
impl crate::models::HostModelCallback for CHostModelCallback {
    async fn generate(
        &self,
        request: crate::models::HostModelRequest,
    ) -> Result<crate::types::ModelResponse, String> {
        let request = CString::new(
            serde_json::to_string(&request)
                .map_err(|error| format!("Could not serialize host model request: {error}"))?,
        )
        .map_err(|error| format!("Host model request contains a null byte: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let response_text = run_on_host_callback_thread("ish-host-model-callback", move || {
            let user_data = user_data as *mut c_void;
            let mut response_ptr = std::ptr::null();
            let status = unsafe { callback(request.as_ptr(), &mut response_ptr, user_data) };
            if response_ptr.is_null() {
                return Err(format!(
                    "Host model callback returned no response (status {status})"
                ));
            }
            let response_text = unsafe { CStr::from_ptr(response_ptr) }
                .to_str()
                .map(str::to_owned);
            unsafe { release(response_ptr, user_data) };
            let response_text = response_text
                .map_err(|error| format!("Host model callback returned invalid UTF-8: {error}"))?;
            if status != 0 {
                return Err(response_text);
            }
            Ok(response_text)
        })
        .await??;
        let mut value: Value = serde_json::from_str(&response_text)
            .map_err(|error| format!("Host model callback returned invalid JSON: {error}"))?;
        normalize_host_model_response(&mut value);
        serde_json::from_value(value).map_err(|error| {
            format!("Host model callback returned an invalid ModelResponse: {error}")
        })
    }
}

#[allow(clippy::too_many_arguments)] // The internal adapter keeps distinct FFI callback families explicit.
fn run_agent(
    args: &Value,
    reg: &UniversalHandleRegistry,
    stream_callback: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    access_control: Option<Arc<dyn crate::permissions::DataPlaneAccessControl>>,
    cancellation: Option<CancellationToken>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    lifecycle_callbacks: Option<(IshLifecycleCallback, IshLifecycleResultFreeCallback, usize)>,
    host_model_callbacks: Option<(IshModelCallCallback, IshModelResultFreeCallback, usize)>,
) -> Result<Value, String> {
    if let Some(value) = args
        .get("approved_actions")
        .filter(|value| !value.is_null())
    {
        let actions = value
            .as_array()
            .ok_or("approved_actions must be an array or None")?;
        ish_data_plane::approvals::validate_approved_actions(actions)?;
    }
    let mut normalized_args = normalize_agent_request(args)?;
    let planned_request = agent_request::plan_agent_request(&normalized_args, reg)?;
    if let Some(object) = normalized_args.as_object_mut() {
        object.insert("tools".into(), planned_request["tools"].clone());
        object.insert("subagents".into(), planned_request["subagents"].clone());
        object.insert(
            "system_prompt".into(),
            planned_request["system_prompt"].clone(),
        );
    }
    let args = &normalized_args;
    let model_cfg = args.get("model").cloned().unwrap_or_else(|| json!({}));
    let skill_catalog_handle = args
        .get("skill_catalog_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| {
                    tool.get("operation").and_then(Value::as_str) == Some("skills.activate")
                })
                .and_then(|tool| tool.pointer("/base_payload/handle"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| tool.get("requires_skill").and_then(Value::as_str).is_some())
                .and_then(|tool| tool.get("skill_catalog_handle"))
                .and_then(Value::as_str)
        });
    let skill_catalog = skill_catalog_handle
        .map(|handle| {
            reg.skills
                .get(handle)
                .map(|catalog| catalog.clone())
                .ok_or_else(|| format!("Invalid skill catalog handle: {handle}"))
        })
        .transpose()?;
    validate_unique_tool_names(
        args.get("tools")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )?;
    let tools: Vec<Arc<dyn ToolBackend>> = args
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tool| {
            let metadata = ish_data_plane::tool_backend::normalize_tool_execution_metadata(tool)?;
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let operation = tool.get("operation").and_then(Value::as_str).unwrap_or("");
            let skill_gate = tool
                .get("requires_skill")
                .and_then(Value::as_str)
                .map(|skill_name| {
                    let catalog = skill_catalog
                        .as_ref()
                        .ok_or_else(|| format!("Tool '{name}' requires a skill catalog"))?;
                    if catalog.get(skill_name).is_none() {
                        return Err(format!("Tool '{name}' references unknown skill '{skill_name}'"));
                    }
                    Ok((catalog.clone(), skill_name.to_string()))
                })
                .transpose()?;
            let schema = tool
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type":"object","properties":{}}));
            if name.is_empty() {
                return Err("Each agent tool requires a non-empty 'name' field".to_string());
            }
            if matches!(operation, "agent.run" | "workflow.run_step") {
                return Err(
                    "agent.run and workflow.run_step cannot recursively invoke themselves as tools"
                        .to_string(),
                );
            }
            if operation.is_empty() {
                let Some((callback, release, user_data)) = host_tool_callbacks else {
                    return Err(format!(
                        "Tool '{name}' has no Rust operation; this run requires a host tool callback"
                    ));
                };
                return Ok(Arc::new(HostCallbackTool {
                    name: name.clone(),
                    description: tool.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
                    schema,
                    callback,
                    release,
                    user_data,
                    read_only: metadata.read_only,
                    return_direct: tool.get("return_direct").and_then(Value::as_bool).unwrap_or(false),
                    exposed: tool.get("exposed_to_model").and_then(Value::as_bool).unwrap_or(true),
                    approval_required: tool.get("requires_approval").and_then(Value::as_bool).unwrap_or(false),
                    secret_paths: tool.get("secret_inputs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
                    raw_handles: tool.get("raw_handles").and_then(Value::as_bool).unwrap_or(false),
                    parallel_safe: metadata.parallel_safe.unwrap_or(metadata.read_only),
                    mutates: metadata.mutates,
                    unfoldable: tool.get("unfoldable").and_then(Value::as_bool).unwrap_or(false),
                    unfold_strategy: tool.get("unfold_strategy").and_then(Value::as_str).map(str::to_string),
                    skill_gate,
                    approved_arguments: Arc::new(ParkingMutex::new(
                        args.get("approved_actions")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|action| {
                                action.get("name").and_then(Value::as_str) == Some(name.as_str())
                            })
                            .filter_map(|action| action.get("arguments").cloned())
                            .collect(),
                    )),
                }) as Arc<dyn ToolBackend>);
            }
            json_operation_tool_with_skill_gate(
                tool,
                args.get("approved_actions")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                skill_gate,
            )
        })
        .collect::<Result<Vec<_>, String>>()?;

    let max_turns = args
        .get("max_turns")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 256) as usize;
    let agent_name = args
        .get("agent_name")
        .and_then(Value::as_str)
        .unwrap_or("agent")
        .to_string();
    let mut config = RunnerConfig::from_json(&args.to_string());
    config.agent_name = agent_name;
    config.data_plane_access_control = access_control;
    config.lifecycle_observer = lifecycle_callbacks.map(|(callback, release, user_data)| {
        Arc::new(CJsonLifecycleObserver {
            callback,
            release,
            user_data,
        }) as Arc<dyn crate::interceptors::LifecycleObserver>
    });
    configure_agent_handles(args, reg, &mut config)?;
    let model: Arc<dyn crate::models::ModelBackend> =
        if let Some((callback, release, user_data)) = host_model_callbacks {
            Arc::new(crate::models::HostModelBackend::with_options(
                Arc::new(CHostModelCallback {
                    callback,
                    release,
                    user_data,
                }),
                model_cfg.clone(),
            ))
        } else {
            crate::models::model_backend_from_config(
                &model_cfg,
                args.get("timeout").and_then(Value::as_f64),
            )?
        };
    let mut tools = tools;
    if let Some(definitions) = args.get("subagents") {
        let max_depth = args.get("max_depth").and_then(Value::as_i64).unwrap_or(3);
        let pass_by_reference = args
            .get("pass_by_reference")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(dispatch) = crate::engine::subagents::build_dispatch_tool(
            definitions,
            &model,
            &tools,
            &config,
            0,
            Vec::new(),
            max_depth,
            pass_by_reference,
            0,
        )? {
            if tools.iter().any(|tool| tool.name() == "task") {
                return Err(
                    "agent.run cannot mix native subagents with a host tool named 'task'".into(),
                );
            }
            tools.push(dispatch);
        }
    }
    let artifact_barrier = config.artifact_barrier.clone().unwrap_or_default();
    let runner = CoreRunner::with_config(model, tools, max_turns, artifact_barrier, config);
    let trace_id = args
        .get("trace_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let trace_id = if trace_id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        trace_id
    };
    let parent_context = parse_agent_trace_context(args)?;
    let system_prompt = Some(prepare_agent_system_prompt(args));
    let user_prompt = args
        .get("user_prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let history = args
        .get("history")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("Invalid history: {e}"))?;
    let session_id = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    // The generic ABI owns provider configuration, so derive a stable
    // fingerprint while excluding credentials. Hosts with opaque callbacks
    // should supply execution_fingerprint explicitly.
    let checkpoint = runner_checkpoint_options(args)?;
    ensure_outside_tokio_runtime()?;
    let result = if let Some(parent_context) = parent_context {
        if let Some(on_event) = stream_callback {
            run_on_shared_ffi_runtime(runner.run_with_trace_context(
                parent_context,
                system_prompt,
                user_prompt,
                history,
                session_id,
                Some(on_event),
                cancellation,
                checkpoint,
            ))??
        } else {
            run_on_shared_ffi_runtime_no_enter(async move {
                runner
                    .run_with_trace_context(
                        parent_context,
                        system_prompt,
                        user_prompt,
                        history,
                        session_id,
                        None,
                        cancellation,
                        checkpoint,
                    )
                    .await
            })??
        }
    } else if let Some(on_event) = stream_callback {
        if let Some(cancellation) = cancellation {
            if checkpoint.is_some() {
                run_on_shared_ffi_runtime(runner.run_with_session_history_streaming_checkpoint(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    on_event,
                    cancellation,
                    checkpoint,
                ))??
            } else {
                run_on_shared_ffi_runtime(runner.run_with_session_history_streaming(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    on_event,
                    cancellation,
                ))??
            }
        } else {
            if checkpoint.is_some() {
                run_on_shared_ffi_runtime(runner.run_with_session_history_streaming_checkpoint(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    on_event,
                    CancellationToken::default(),
                    checkpoint,
                ))??
            } else {
                run_on_shared_ffi_runtime(runner.run_with_session_history_streaming(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    on_event,
                    CancellationToken::default(),
                ))??
            }
        }
    } else if checkpoint.is_some() {
        run_on_shared_ffi_runtime_no_enter(async move {
            runner
                .run_with_session_history_checkpoint_cancellable(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    checkpoint,
                    cancellation,
                )
                .await
        })??
    } else {
        run_on_shared_ffi_runtime_no_enter(async move {
            runner
                .run_with_session_history_cancellable(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    cancellation,
                )
                .await
        })??
    };
    serde_json::to_value(result).map_err(|e| e.to_string())
}

fn validate_cost_configuration(args: &Value) -> Result<(), String> {
    fn validate_rate_fields(value: &Value, prefix: &str) -> Result<(), String> {
        for key in [
            "prompt_cost_per_million_tokens",
            "completion_cost_per_million_tokens",
            "cached_prompt_cost_per_million_tokens",
            "cache_write_cost_per_million_tokens",
        ] {
            if let Some(raw) = value.get(key).filter(|raw| !raw.is_null()) {
                let valid = raw
                    .as_f64()
                    .is_some_and(|rate| rate.is_finite() && rate >= 0.0);
                if !valid {
                    return Err(format!(
                        "CostConfigurationError: {prefix}.{key} must be a finite non-negative number"
                    ));
                }
            }
        }
        if let Some(raw) = value
            .get("cost_rate_provenance")
            .filter(|raw| !raw.is_null())
        {
            let provenance: crate::types::CostRateProvenance = serde_json::from_value(raw.clone())
                .map_err(|error| {
                    format!(
                        "CostConfigurationError: {prefix}.cost_rate_provenance is invalid: {error}"
                    )
                })?;
            provenance.validate(0.0).map_err(|error| {
                format!("CostConfigurationError: {prefix}.cost_rate_provenance {error}")
            })?;
        }
        Ok(())
    }

    validate_rate_fields(args, "agent")?;
    if let Some(max_cost) = args.get("max_cost_usd").filter(|raw| !raw.is_null()) {
        if !max_cost
            .as_f64()
            .is_some_and(|limit| limit.is_finite() && limit >= 0.0)
        {
            return Err(
                "CostConfigurationError: max_cost_usd must be a finite non-negative number".into(),
            );
        }
    }
    let model = args.get("model").unwrap_or(&Value::Null);
    validate_rate_fields(model, "model")?;
    if let Some(providers) = model.get("providers").and_then(Value::as_array) {
        for (index, provider) in providers.iter().enumerate() {
            validate_rate_fields(provider, &format!("model.providers[{index}]"))?;
        }
    }
    Ok(())
}

/// JSON-in / JSON-out entry point for language bindings.
/// Operations are added here when they can be expressed across language boundaries;
/// host callbacks and language-specific transports belong in the binding layer.
pub fn ish_invoke_json(op: &str, payload_json: &str) -> String {
    const MAX_EVAL_DIFF_REQUEST_BYTES: usize =
        crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES * 4 + 4 * 1024;
    const MAX_WASM_REQUEST_BYTES: usize = 34 * 1024 * 1024;
    if op == "sandbox.wasm.execute" && payload_json.len() > MAX_WASM_REQUEST_BYTES {
        return error_envelope(format!(
            "sandbox.wasm.execute request exceeds {MAX_WASM_REQUEST_BYTES} bytes"
        ))
        .to_string();
    }
    if op == "eval.diff" && payload_json.len() > MAX_EVAL_DIFF_REQUEST_BYTES {
        return error_envelope(format!(
            "eval.diff request exceeds {MAX_EVAL_DIFF_REQUEST_BYTES} bytes"
        ))
        .to_string();
    }
    let max_eval_quality_request_bytes =
        crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES + 128 * 1024;
    if op == "eval.quality_gate" && payload_json.len() > max_eval_quality_request_bytes {
        return error_envelope(format!(
            "eval.quality_gate request exceeds {max_eval_quality_request_bytes} bytes"
        ))
        .to_string();
    }
    let max_eval_tag_request_bytes = crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES + 128 * 1024;
    if op == "eval.aggregate_by_tag" && payload_json.len() > max_eval_tag_request_bytes {
        return error_envelope(format!(
            "eval.aggregate_by_tag request exceeds {} bytes",
            max_eval_tag_request_bytes
        ))
        .to_string();
    }
    let args: Value = match serde_json::from_str(payload_json) {
        Ok(value) => value,
        Err(error) => {
            return json!({"ok": false, "error": format!("Invalid JSON payload: {error}")})
                .to_string()
        }
    };
    if op == "abi.validate" {
        let schema = abi_operation_schemas()
            .get("operations")
            .and_then(|operations| operations.get("abi.validate"))
            .and_then(|entry| entry.get("request_schema"));
        if let Some(schema) = schema {
            let errors = crate::abi::validate_json(&args, schema);
            if !errors.is_empty() {
                return error_envelope(format!(
                    "Invalid abi.validate request: {}",
                    errors.join("; ")
                ))
                .to_string();
            }
        }
    }
    let reg = global_registry();

    let res: Result<Value, String> = match agent_request::dispatch(op, &args, reg)
        .or_else(|| eval::dispatch(op, &args, reg))
        .or_else(|| mcp::dispatch(op, &args, reg))
        .or_else(|| workflow::dispatch(op, &args, reg))
        .or_else(|| events::dispatch(op, &args, reg))
        .or_else(|| context_memory::dispatch(op, &args, reg))
        .or_else(|| persistence_snapshots::dispatch(op, &args, reg))
        .or_else(|| persistence::dispatch(op, &args, reg))
        .or_else(|| async_jobs::dispatch(op, &args, reg))
        .or_else(|| sandbox_fs::dispatch(op, &args, reg))
        .or_else(|| permissions::dispatch(op, &args, reg))
    {
        Some(result) => result,
        None => (|| match op {
            "schema.provider.normalize" => {
                let schema = args
                    .get("schema")
                    .cloned()
                    .ok_or("schema.provider.normalize requires schema")?;
                Ok(json!({"schema": strip_provider_annotations(schema)}))
            }
            "persistence.plan_run_spans" => {
                let history = args
                    .get("history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let usages = args
                    .get("model_usages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let assistant_count = history
                    .iter()
                    .filter(|item| item.get("role").and_then(Value::as_str) == Some("assistant"))
                    .count();
                let missing = usages.len().saturating_sub(assistant_count);
                let mut spans = Vec::new();
                for (index, usage) in usages.iter().take(missing).enumerate() {
                    spans.push(json!({"entity_type":"model","entity_name":"model_generate","output":{"usage":usage,"history_compacted":true},"index":format!("compacted_{index}")}));
                }
                let mut model_index = missing;
                for (index, message) in history.iter().enumerate() {
                    match message.get("role").and_then(Value::as_str).unwrap_or("") {
                        "assistant" => {
                            let usage = usages.get(model_index).cloned().unwrap_or_else(|| json!({"prompt_tokens":0,"completion_tokens":0}));
                            model_index += 1;
                            spans.push(json!({"entity_type":"model","entity_name":"model_generate","output":{"content":message.get("content").cloned().unwrap_or(Value::Null),"tool_calls":message.get("tool_calls").cloned().unwrap_or_else(|| json!([])),"usage":usage},"index":index}));
                        }
                        "tool" => spans.push(json!({"entity_type":"tool","entity_name":message.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("tool"),"output":{"result":message.get("content").cloned().unwrap_or(Value::Null)},"index":index})),
                        _ => {}
                    }
                }
                Ok(json!({"spans":spans}))
            }
            "server.notify_webhook" => {
                const MAX_WEBHOOK_IN_FLIGHT: usize = 16;
                static WEBHOOK_SEMAPHORE: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
                const MAX_WEBHOOK_REDIRECTS: usize = 5;
                let url = args
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "server.notify_webhook requires url".to_string())?;
                let url = reqwest::Url::parse(url)
                    .map_err(|error| format!("server.notify_webhook URL is invalid: {error}"))?;
                let allow_private_hosts = match args.get("allow_private_hosts") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(value)) => *value,
                    Some(_) => return Err("allow_private_hosts must be a boolean".into()),
                };
                let target = ssrf::validate_target(url, allow_private_hosts)
                    .map_err(|error| format!("server.notify_webhook target rejected: {error}"))?;
                let timeout = normalize_webhook_timeout_seconds(
                    args.get("timeout_seconds").and_then(Value::as_f64),
                )?;
                let max_redirects = args
                    .get("max_redirects")
                    .and_then(Value::as_u64)
                    .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
                    .unwrap_or(MAX_WEBHOOK_REDIRECTS);
                if max_redirects > MAX_WEBHOOK_REDIRECTS {
                    return Err(format!(
                        "server.notify_webhook max_redirects must be between 0 and {MAX_WEBHOOK_REDIRECTS}"
                    ));
                }
                let initial_client = ssrf::pin_builder(
                    reqwest::Client::builder()
                        .timeout(Duration::from_secs_f64(timeout))
                        .redirect(reqwest::redirect::Policy::none()),
                    &target,
                )
                .build()
                .map_err(|error| format!("server.notify_webhook client error: {error}"))?;
                let semaphore = WEBHOOK_SEMAPHORE
                    .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_WEBHOOK_IN_FLIGHT)));
                let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                    return Ok(json!({"accepted":false,"reason":"saturated"}));
                };
                let base = crate::http_server::webhook_approval_base(&args);
                let plan_args = json!({
                    "snapshot_id": args.get("snapshot_id"), "reason": args.get("reason"),
                    "action": args.get("action"), "public_base_url": base,
                });
                let planned = crate::http_server::response_plan("approval_required", &plan_args)?;
                let body = &planned["data"];
                let payload = json!({
                    "event": "approval_required",
                    "snapshot_id": body.get("snapshot_id"),
                    "reason": body.get("reason"),
                    "action": body.get("action"),
                    "resume_url": body.get("resume_url"),
                });
                shared_ffi_runtime().spawn(async move {
                    let _permit = permit;
                    let mut target = target;
                    let mut client = initial_client;
                    for redirect_count in 0..=max_redirects {
                        let Ok(response) = client
                            .post(target.url.clone())
                            .timeout(Duration::from_secs_f64(timeout))
                            .json(&payload)
                            .send()
                            .await
                        else {
                            break;
                        };
                        if !response.status().is_redirection() {
                            break;
                        }
                        let Some(location) = response
                            .headers()
                            .get(reqwest::header::LOCATION)
                            .and_then(|value| value.to_str().ok())
                        else {
                            break;
                        };
                        if redirect_count == max_redirects {
                            break;
                        }
                        let source = target.url.clone();
                        let status = response.status();
                        let location = location.to_owned();
                        let allow_private_hosts = allow_private_hosts;
                        let Ok(next_target) = tokio::task::spawn_blocking(move || {
                            ssrf::validate_redirect(
                                &source,
                                status,
                                &location,
                                allow_private_hosts,
                            )
                        })
                        .await
                        .unwrap_or_else(|_| Err("redirect DNS validation worker failed".into()))
                        else {
                            break;
                        };
                        let Ok(next_client) = ssrf::pin_builder(
                            reqwest::Client::builder()
                                .timeout(Duration::from_secs_f64(timeout))
                                .redirect(reqwest::redirect::Policy::none()),
                            &next_target,
                        )
                        .build()
                        else {
                            break;
                        };
                        target = next_target;
                        client = next_client;
                    }
                });
                Ok(json!({"accepted":true,"resume_url":body.get("resume_url")}))
            }
            "agui.event.validate" | "agui.event.sse" => {
                const EVENT_TYPES: &[&str] = &[
                    "thought",
                    "token",
                    "tool_call",
                    "tool_result",
                    "todos_updated",
                    "subagent_event",
                    "approval_required",
                    "widget",
                    "status",
                    "done",
                ];
                let event_type = args
                    .get("event_type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "AG-UI event type must be a string".to_string())?;
                if !EVENT_TYPES.contains(&event_type) {
                    return Err(format!("Unsupported AG-UI event type: '{event_type}'"));
                }
                let timestamp = match args.get("timestamp") {
                    None | Some(Value::Null) => std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_err(|error| format!("Could not read system clock: {error}"))?
                        .as_secs_f64(),
                    Some(value) => value.as_f64().ok_or_else(|| {
                        "AG-UI event timestamp must be a finite number".to_string()
                    })?,
                };
                if !timestamp.is_finite() {
                    return Err("AG-UI event timestamp must be a finite number".to_string());
                }
                if op == "agui.event.validate" {
                    Ok(json!({"valid": true, "timestamp": timestamp}))
                } else {
                    let data = args.get("data").cloned().unwrap_or(Value::Null);
                    let event_json = format!(
                        "{{\"event_type\": {}, \"data\": {}, \"timestamp\": {}}}",
                        serde_json::to_string(event_type).map_err(|error| error.to_string())?,
                        serde_json::to_string(&data).map_err(|error| error.to_string())?,
                        serde_json::to_string(&timestamp).map_err(|error| error.to_string())?,
                    );
                    Ok(
                        json!({"sse": format!("event: {event_type}\ndata: {event_json}\n\n"), "timestamp": timestamp}),
                    )
                }
            }
            "tool.accepts_secret_path" => {
                let paths: Vec<String> = serde_json::from_value(
                    args.get("secret_input_paths")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )
                .map_err(|error| format!("Invalid secret input paths: {error}"))?;
                let schema = args.get("schema");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"accepted": crate::runner::accepts_secret_at_path(&paths, schema, path)}))
            }
            "model.supports_temperature" => {
                let model = args.get("model").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"supported": crate::models::model_supports_temperature(model)}))
            }
            "model.cacheable_text" => {
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"block": crate::models::mark_prompt_cacheable(content)}))
            }
            "id.generate" => {
                let prefix = args.get("prefix").and_then(Value::as_str).unwrap_or("");
                let length = args.get("hex_chars").and_then(Value::as_u64).unwrap_or(32) as usize;
                Ok(json!({"id": crate::protocols::new_id(prefix, length)}))
            }
            "remote_agent.run" => {
                let base = args
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or("RemoteAgent url must be a string")?
                    .trim_end_matches('/')
                    .to_owned();
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or("RemoteAgent prompt must be a string")?
                    .to_owned();
                let api_key = args
                    .get("api_key")
                    .and_then(Value::as_str)
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned);
                let timeout = args
                    .get("timeout")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(60.0);
                let request = run_on_shared_ffi_runtime_no_enter(async move {
                    let client = reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs_f64(
                            timeout.clamp(0.001, 86400.0),
                        ))
                        .build()
                        .map_err(|error| error.to_string())?;
                    let mut request = client
                        .post(format!("{base}/run"))
                        .json(&json!({"prompt":prompt}));
                    if let Some(key) = api_key {
                        request = request.bearer_auth(key);
                    }
                    let response = request.send().await.map_err(|error| error.to_string())?;
                    let status = response.status();
                    let body = response.text().await.map_err(|error| error.to_string())?;
                    if !status.is_success() {
                        return Err(format!("RemoteAgent error ({}): {}", status.as_u16(), body));
                    }
                    serde_json::from_str::<Value>(&body)
                        .map_err(|error| format!("RemoteAgent returned invalid JSON: {error}"))
                })??;
                if !request.is_object() {
                    return Err("RemoteAgent response must be a JSON object".into());
                }
                Ok(json!({"result": request}))
            }
            "abi.schema" => {
                let catalog = abi_operation_schemas();
                if let Some(operation) = args.get("operation").and_then(Value::as_str) {
                    let schema = catalog
                        .get("operations")
                        .and_then(|operations| operations.get(operation))
                        .ok_or_else(|| {
                            format!("No published request/response schema for '{operation}'")
                        })?;
                    Ok(json!({
                        "abi_version": catalog.get("abi_version").cloned().unwrap_or(Value::Null),
                        "operation": operation,
                        "schema": schema,
                    }))
                } else {
                    Ok(catalog.clone())
                }
            }
            "abi.validate" => {
                let operation = args
                    .get("operation")
                    .and_then(Value::as_str)
                    .ok_or("abi.validate requires a string 'operation'")?;
                let payload = args
                    .get("payload")
                    .ok_or("abi.validate requires 'payload'")?;
                let schema = abi_operation_schemas()
                    .get("operations")
                    .and_then(|operations| operations.get(operation))
                    .and_then(|entry| entry.get("request_schema"));
                match schema {
                    Some(schema) => {
                        let errors = crate::abi::validate_json(payload, schema);
                        Ok(json!({
                            "operation": operation,
                            "schema_available": true,
                            "valid": errors.is_empty(),
                            "errors": errors,
                        }))
                    }
                    None => Ok(json!({
                        "operation": operation,
                        "schema_available": false,
                        "valid": false,
                        "errors": [format!("No request schema published for '{operation}'")],
                    })),
                }
            }
            "agent.run" => run_agent(&args, reg, None, None, None, None, None, None),
            "runner.checkpoint.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let run_id = args.get("run_id").and_then(Value::as_str).unwrap_or("");
                if run_id.is_empty() {
                    return Err("runner.checkpoint.get requires run_id".into());
                }
                let logger = reg
                    .persistence
                    .get(handle)
                    .ok_or("Invalid persistence handle")?;
                Ok(json!({"checkpoint": logger.get_runner_checkpoint(run_id)?}))
            }
            "runner.checkpoint.reconcile" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let run_id = args.get("run_id").and_then(Value::as_str).unwrap_or("");
                let revision = args
                    .get("expected_revision")
                    .and_then(Value::as_u64)
                    .ok_or("expected_revision is required")?;
                let sequence = args
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .ok_or("sequence is required")?;
                let state = args.get("state").ok_or("state object is required")?;
                let logger = reg
                    .persistence
                    .get(handle)
                    .ok_or("Invalid persistence handle")?;
                let record = logger.reconcile_runner_checkpoint(
                    run_id,
                    revision,
                    sequence,
                    &state.to_string(),
                    chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
                )?;
                Ok(json!({"checkpoint": record}))
            }
            "agent.resume.plan" => {
                let snapshot = args
                    .get("snapshot")
                    .ok_or("agent.resume.plan requires a snapshot object")?;
                let snapshot_json = serde_json::to_string(snapshot).map_err(|e| e.to_string())?;
                crate::approvals::plan_agent_resume_json(
                    &snapshot_json,
                    args.get("approved")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    args.get("feedback").and_then(Value::as_str),
                )
            }
            // 1. Sandbox
            "data.object.create" => {
                let id = next_handle("obj");
                reg.object_tables.insert(id.clone(), ObjectTable::new());
                Ok(json!({"handle": id}))
            }
            "data.object.store" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                let bytes = match args.get("bytes").and_then(Value::as_array) {
                    Some(bytes) => bytes
                        .iter()
                        .map(|v| {
                            v.as_u64()
                                .and_then(|n| u8::try_from(n).ok())
                                .ok_or_else(|| {
                                    "bytes must contain values from 0 to 255".to_string()
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    None => args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .as_bytes()
                        .to_vec(),
                };
                Ok(json!({"reference": table.store(&bytes)}))
            }
            "data.object.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                let bytes = table.get(reference);
                let text = bytes
                    .as_ref()
                    .and_then(|payload| String::from_utf8(payload.clone()).ok());
                Ok(json!({"bytes": bytes, "text": text}))
            }
            "data.object.get_str" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                Ok(json!({"text": table.get_str(reference)}))
            }
            "data.object.contains" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                Ok(json!({"contains": table.contains(reference)}))
            }
            "data.object.len" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                Ok(json!({"count": table.len()}))
            }
            "data.object.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                table.clear();
                Ok(json!({"cleared": true}))
            }
            "data.object.delete" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or("Invalid object table handle")?;
                Ok(json!({"deleted": table.delete(reference)}))
            }
            "data.blob.create" => {
                let directory = args
                    .get("directory")
                    .and_then(Value::as_str)
                    .map(std::path::PathBuf::from);
                let cache_capacity_bytes = match args.get("cache_capacity_bytes") {
                    None | Some(Value::Null) => {
                        crate::data_plane::DEFAULT_BLOB_CACHE_CAPACITY_BYTES
                    }
                    Some(value) => {
                        let capacity = value
                            .as_i64()
                            .map(i128::from)
                            .or_else(|| value.as_u64().map(i128::from))
                            .ok_or("cache_capacity_bytes must be a non-negative integer")?;
                        crate::data_plane::normalize_blob_cache_capacity_bytes(capacity)?
                    }
                };
                let id = next_handle("blob");
                let table =
                    BlobTable::with_cache_capacity(directory.as_deref(), cache_capacity_bytes);
                reg.blob_tables.insert(id.clone(), table);
                Ok(json!({"handle": id}))
            }
            "data.blob.store" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                let bytes = match args.get("bytes").and_then(Value::as_array) {
                    Some(bytes) => bytes
                        .iter()
                        .map(|v| {
                            v.as_u64()
                                .and_then(|n| u8::try_from(n).ok())
                                .ok_or_else(|| {
                                    "bytes must contain values from 0 to 255".to_string()
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    None => args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .as_bytes()
                        .to_vec(),
                };
                let reference = table
                    .store_with_metadata(
                        &bytes,
                        args.get("mime_type")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream"),
                        args.get("filename").and_then(Value::as_str),
                    )
                    .map_err(|error| error.to_string())?;
                Ok(json!({"reference": reference, "metadata": table.metadata(&reference)}))
            }
            "data.blob.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                let bytes = table.get(reference).ok_or("Blob reference not found")?;
                Ok(json!({"bytes": bytes, "text": String::from_utf8(bytes).ok()}))
            }
            "data.blob.delete" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                Ok(json!({"deleted": table.delete(reference)}))
            }
            "data.blob.metadata" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                let metadata = table
                    .metadata(reference)
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .map(|mut metadata| {
                        if let (Some(path), Some(object)) =
                            (table.path_for(reference).ok(), metadata.as_object_mut())
                        {
                            object.insert("path".to_string(), json!(path.to_string_lossy()));
                        }
                        metadata
                    });
                Ok(json!({"metadata": metadata}))
            }
            "data.blob.contains" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                Ok(json!({"contains": table.contains(reference)}))
            }
            "data.blob.path" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                let path = table.path_for(reference)?;
                Ok(json!({"path": path.to_string_lossy()}))
            }
            "data.blob.cache_stats" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                Ok(
                    json!({"cached_bytes": table.cached_bytes(), "cache_capacity_bytes": table.cache_capacity_bytes()}),
                )
            }
            "data.blob.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or("Invalid blob table handle")?;
                table.clear();
                Ok(json!({"cleared": true}))
            }
            "events.mailbox.create" => {
                let defaults = FlowControlQuota::default();
                let quota = FlowControlQuota {
                    max_queue_messages: crate::storage::mailbox::parse_flow_control_limit(
                        "max_queue_messages",
                        args.get("max_queue_messages"),
                        defaults.max_queue_messages,
                    )?,
                    max_queue_bytes: crate::storage::mailbox::parse_flow_control_limit(
                        "max_queue_bytes",
                        args.get("max_queue_bytes"),
                        defaults.max_queue_bytes,
                    )?,
                    max_message_bytes: crate::storage::mailbox::parse_flow_control_limit(
                        "max_message_bytes",
                        args.get("max_message_bytes"),
                        defaults.max_message_bytes,
                    )?,
                    max_tenant_backlog_bytes: crate::storage::mailbox::parse_flow_control_limit(
                        "max_tenant_backlog_bytes",
                        args.get("max_tenant_backlog_bytes"),
                        defaults.max_tenant_backlog_bytes,
                    )?,
                };
                let policy = match args
                    .get("overflow_policy")
                    .and_then(Value::as_str)
                    .unwrap_or("DropOldest")
                {
                    "DropNewest" => EventOverflowPolicy::DropNewest,
                    "Reject" => EventOverflowPolicy::Reject,
                    "Block" => EventOverflowPolicy::Block,
                    _ => EventOverflowPolicy::DropOldest,
                };
                let id = next_handle("mailbox");
                let mailbox = match args.get("tenant_id").and_then(Value::as_str) {
                    Some(tenant_id) => BoundedMailbox::new_for_tenant(quota, policy, tenant_id),
                    None => BoundedMailbox::new(quota, policy),
                };
                reg.mailboxes.insert(id.clone(), mailbox);
                Ok(json!({"handle": id}))
            }
            "events.mailbox.send" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg.mailboxes.get(handle).ok_or("Invalid mailbox handle")?;
                let class = match args
                    .get("message_class")
                    .and_then(Value::as_str)
                    .unwrap_or("BestEffortTelemetry")
                {
                    "OrdinaryNotifications" => MessageClass::OrdinaryNotifications,
                    "WorkflowStateTransitions" => MessageClass::WorkflowStateTransitions,
                    "DurableMailboxMessages" => MessageClass::DurableMailboxMessages,
                    _ => MessageClass::BestEffortTelemetry,
                };
                let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
                let payload = args.get("payload").cloned().unwrap_or(Value::Null);
                let payload = encode_mailbox_payload(&payload);
                let sequence = mailbox
                    .send(class, topic, &payload)
                    .map_err(|e| e.to_string())?;
                Ok(json!({"sequence": sequence}))
            }
            "events.mailbox.pop" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg.mailboxes.get(handle).ok_or("Invalid mailbox handle")?;
                Ok(json!({"message": mailbox.pop()}))
            }
            "events.mailbox.stats" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg.mailboxes.get(handle).ok_or("Invalid mailbox handle")?;
                Ok(json!({"len": mailbox.len(), "current_bytes": mailbox.current_bytes()}))
            }
            "events.mailbox.delivery_gaps" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg.mailboxes.get(handle).ok_or("Invalid mailbox handle")?;
                Ok(json!({"delivery_gaps": mailbox.drain_delivery_gaps()}))
            }
            "events.mailbox.telemetry_tags" => {
                let class = match args
                    .get("message_class")
                    .and_then(Value::as_str)
                    .unwrap_or("BestEffortTelemetry")
                {
                    "OrdinaryNotifications" => MessageClass::OrdinaryNotifications,
                    "WorkflowStateTransitions" => MessageClass::WorkflowStateTransitions,
                    "DurableMailboxMessages" => MessageClass::DurableMailboxMessages,
                    _ => MessageClass::BestEffortTelemetry,
                };
                let status = match args
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                {
                    "success" => "success",
                    "error" => "error",
                    "gap" => "gap",
                    _ => "unknown",
                };
                let tags = BoundedMailbox::static_telemetry_tags(class, status);
                Ok(json!({"tags": {"event_class": tags[0].1, "status": tags[1].1}}))
            }
            "events.durable_mailbox.open" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|path| !path.trim().is_empty())
                    .ok_or("path must be a non-empty string")?;
                let defaults = FlowControlQuota::default();
                let read_limit = |name: &str, default: usize| -> Result<usize, String> {
                    match args.get(name) {
                        None => Ok(default),
                        Some(value) => value
                            .as_u64()
                            .and_then(|number| usize::try_from(number).ok())
                            .ok_or_else(|| {
                                format!("{name} must be a non-negative integer in range")
                            }),
                    }
                };
                let quota = FlowControlQuota {
                    max_queue_messages: read_limit(
                        "max_queue_messages",
                        defaults.max_queue_messages,
                    )?,
                    max_queue_bytes: read_limit("max_queue_bytes", defaults.max_queue_bytes)?,
                    max_message_bytes: read_limit("max_message_bytes", defaults.max_message_bytes)?,
                    max_tenant_backlog_bytes: read_limit(
                        "max_tenant_backlog_bytes",
                        defaults.max_tenant_backlog_bytes,
                    )?,
                };
                let mailbox = match args.get("tenant_id").and_then(Value::as_str) {
                    Some(tenant_id) => SqliteMailbox::open_for_tenant(path, quota, tenant_id),
                    None => SqliteMailbox::open(path, quota),
                }
                .map_err(|e| e.to_string())?;
                let handle = next_handle("durable_mailbox");
                reg.durable_mailboxes.insert(handle.clone(), mailbox);
                Ok(json!({"handle": handle}))
            }
            "events.durable_mailbox.send" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg
                    .durable_mailboxes
                    .get(handle)
                    .ok_or("Invalid durable mailbox handle")?;
                let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
                let payload = args.get("payload").cloned().unwrap_or(Value::Null);
                let payload = encode_mailbox_payload(&payload);
                let sequence = mailbox.send(topic, &payload).map_err(|e| e.to_string())?;
                Ok(json!({"sequence": sequence}))
            }
            "events.durable_mailbox.pop" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg
                    .durable_mailboxes
                    .get(handle)
                    .ok_or("Invalid durable mailbox handle")?;
                let message = mailbox.pop().map_err(|e| e.to_string())?;
                Ok(json!({"message": message}))
            }
            "events.durable_mailbox.claim" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg
                    .durable_mailboxes
                    .get(handle)
                    .ok_or("Invalid durable mailbox handle")?;
                let lease_seconds = match args.get("lease_seconds") {
                    None => ish_data_plane::DEFAULT_LEASE_SECONDS,
                    Some(value) => value
                        .as_f64()
                        .ok_or("lease_seconds must be a JSON number")?,
                };
                let claim = mailbox.claim(lease_seconds)?;
                Ok(json!({"claim": claim}))
            }
            "events.durable_mailbox.ack" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg
                    .durable_mailboxes
                    .get(handle)
                    .ok_or("Invalid durable mailbox handle")?;
                let seq = args
                    .get("seq")
                    .and_then(Value::as_u64)
                    .ok_or("seq must be a non-negative integer")?;
                let lease_token = args
                    .get("lease_token")
                    .and_then(Value::as_str)
                    .ok_or("lease_token must be a string")?;
                Ok(
                    json!({"acknowledged": mailbox.ack(seq, lease_token).map_err(|e| e.to_string())?}),
                )
            }
            "events.durable_mailbox.stats" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = reg
                    .durable_mailboxes
                    .get(handle)
                    .ok_or("Invalid durable mailbox handle")?;
                Ok(json!({
                    "len": mailbox.len().map_err(|e| e.to_string())?,
                    "current_bytes": mailbox.current_bytes().map_err(|e| e.to_string())?
                }))
            }
            "events.durable_mailbox.close" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let closed = reg.durable_mailboxes.remove(handle).is_some();
                Ok(json!({"closed": closed}))
            }
            // 2. Permissions & Security
            "bm25.create" => {
                let k1 = args.get("k1").and_then(|v| v.as_f64()).unwrap_or(1.5);
                let b = args.get("b").and_then(|v| v.as_f64()).unwrap_or(0.75);
                let id = next_handle("bm25");
                reg.bm25.insert(id.clone(), Bm25Index::new(k1, b));
                Ok(json!({"handle": id}))
            }
            "bm25.tokenize" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"tokens": Bm25Index::tokenize(text)}))
            }
            "bm25.add" => {
                let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let idx = reg.bm25.get(h).ok_or("Invalid bm25 handle")?;
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let metadata = args.get("metadata").cloned().unwrap_or(Value::Null);
                Ok(json!({"doc_id": idx.add_document_with_metadata(text, metadata)}))
            }
            "bm25.search" => {
                let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let idx = reg.bm25.get(h).ok_or("Invalid bm25 handle")?;
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let top_k = args.get("top_k").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
                let hits: Vec<Value> = idx
                    .search_with_metadata(q, top_k)
                    .into_iter()
                    .map(|(id, score, metadata)| json!({"doc_id": id, "score": score, "metadata": metadata}))
                    .collect();
                Ok(json!({"results": hits}))
            }
            "bm25.num_docs" => {
                let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let idx = reg.bm25.get(h).ok_or("Invalid bm25 handle")?;
                Ok(json!({"num_docs": idx.num_docs()}))
            }
            "plan.create" => {
                let id = next_handle("plan");
                reg.plans.insert(id.clone(), PlanState::new());
                Ok(json!({"handle": id}))
            }
            "plan.update" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let plan = reg.plans.get(handle).ok_or("Invalid plan handle")?;
                let raw = args
                    .get("steps")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                plan.update_steps_from_values(&raw);
                Ok(json!({"markdown": plan.to_markdown()}))
            }
            "plan.steps" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let plan = reg.plans.get(handle).ok_or("Invalid plan handle")?;
                let steps: Vec<Value> = plan
                    .steps()
                    .into_iter()
                    .map(|step| {
                        json!({
                            "id": step.id,
                            "title": step.description,
                            "status": step.status,
                            "notes": step.note,
                        })
                    })
                    .collect();
                Ok(json!({"steps": steps}))
            }
            "plan.markdown" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let plan = reg.plans.get(handle).ok_or("Invalid plan handle")?;
                Ok(json!({
                    "markdown": plan.to_markdown(),
                    "tools": [crate::update_plan_tool_descriptor(handle)]
                }))
            }
            "cycle_detector.create" => {
                let max = args
                    .get("max_repeated_calls")
                    .and_then(Value::as_u64)
                    .unwrap_or(3) as usize;
                let window = args
                    .get("window_size")
                    .and_then(Value::as_u64)
                    .unwrap_or(10) as usize;
                let id = next_handle("cycle");
                reg.cycle_detectors
                    .insert(id.clone(), CycleDetector::new(max, window));
                Ok(json!({"handle": id}))
            }
            "cycle_detector.record" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or("Invalid cycle detector handle")?;
                let name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let payload_hash = args
                    .get("payload_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let (cycle, repeated_calls) = detector.record_and_check(name, payload_hash);
                Ok(json!({"cycle": cycle, "repeated_calls": repeated_calls}))
            }
            "cycle_detector.record_event" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or("Invalid cycle detector handle")?;
                let name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let payload_json = args
                    .get("payload_json")
                    .and_then(Value::as_str)
                    .unwrap_or("null");
                let (cycle, repeated_calls, record) =
                    detector.record_and_check_payload(name, payload_json);
                Ok(json!({"cycle": cycle, "repeated_calls": repeated_calls, "record": record}))
            }
            "cycle_detector.before_tool" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or("Invalid cycle detector handle")?;
                let name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let payload = args
                    .get("payload")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string();
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("raise");
                let (cycle, repeated_calls, record) =
                    detector.record_and_check_payload(name, &payload);
                let message = if action == "warn" {
                    format!("Warning: Tool '{name}' invoked {repeated_calls} times identically.")
                } else {
                    format!("Infinite cycle detected: Tool '{name}' invoked {repeated_calls} times with identical arguments.")
                };
                Ok(
                    json!({"cycle":cycle,"repeated_calls":repeated_calls,"record":record,"message":message}),
                )
            }
            "cycle_detector.history" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or("Invalid cycle detector handle")?;
                Ok(json!({"cycles": detector.detected_cycles()}))
            }
            "metrics.create" => {
                let id = next_handle("metrics");
                reg.metrics
                    .insert(id.clone(), MetricsAccumulator::default());
                Ok(json!({"handle": id}))
            }
            "metrics.record_call" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg.metrics.get(handle).ok_or("Invalid metrics handle")?;
                let entity_type = args
                    .get("entity_type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let duration_ms = args.get("duration_ms").and_then(Value::as_f64);
                metrics.record_call(entity_type, duration_ms);
                Ok(json!({"recorded": true}))
            }
            "metrics.record_error" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg.metrics.get(handle).ok_or("Invalid metrics handle")?;
                metrics.record_error();
                Ok(json!({"recorded": true}))
            }
            "metrics.on_lifecycle" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg.metrics.get(handle).ok_or("Invalid metrics handle")?;
                let request = args
                    .get("request")
                    .ok_or("metrics.on_lifecycle requires request")?;
                metrics.on_lifecycle(request);
                Ok(json!({"recorded": true}))
            }
            "metrics.snapshot" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg.metrics.get(handle).ok_or("Invalid metrics handle")?;
                serde_json::to_value(metrics.snapshot()).map_err(|error| error.to_string())
            }
            "guardrail.create" => {
                let strings = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                };
                let checker =
                    GuardrailChecker::new(strings("denied_commands"), strings("blocked_keywords"));
                let id = next_handle("guardrail");
                reg.guardrails.insert(id.clone(), checker);
                Ok(json!({"handle": id}))
            }
            "guardrail.check" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let checker = reg
                    .guardrails
                    .get(handle)
                    .ok_or("Invalid guardrail handle")?;
                let payload = args.get("payload").and_then(Value::as_str).unwrap_or("");
                Ok(
                    json!({"violation": checker.check(payload).map(|(kind, message)| json!({"type": kind, "message": message}))}),
                )
            }
            "sandbox.assess" => {
                let profile: crate::sandbox::SandboxProfile = serde_json::from_value(
                    args.get("profile")
                        .cloned()
                        .ok_or("sandbox.assess requires profile")?,
                )
                .map_err(|error| format!("Invalid sandbox profile: {error}"))?;
                let capabilities: crate::sandbox::SandboxCapabilities = serde_json::from_value(
                    args.get("capabilities")
                        .cloned()
                        .ok_or("sandbox.assess requires capabilities")?,
                )
                .map_err(|error| format!("Invalid sandbox capabilities: {error}"))?;
                serde_json::to_value(crate::sandbox::assess_sandbox_profile(
                    profile,
                    &capabilities,
                )?)
                .map_err(|error| error.to_string())
            }
            "sandbox.wasm.execute" => {
                #[cfg(feature = "wasm")]
                {
                    let request: crate::sandbox_wasm::WasmExecutionAbiRequest =
                        serde_json::from_value(args.clone())
                            .map_err(|error| format!("Invalid WASI sandbox request: {error}"))?;
                    let result =
                        crate::sandbox_wasm::execute_wasm(request.into_execution_request()?)?;
                    use base64::Engine as _;
                    Ok(json!({
                        "exit_code": result.exit_code,
                        "timed_out": result.timed_out,
                        "output_truncated": result.output_truncated,
                        "stdout_b64": base64::engine::general_purpose::STANDARD.encode(result.stdout),
                        "stderr_b64": base64::engine::general_purpose::STANDARD.encode(result.stderr),
                    }))
                }
                #[cfg(not(feature = "wasm"))]
                {
                    Err("WASM sandbox support is disabled; enable the `wasm` feature to use sandbox.wasm.execute".to_string())
                }
            }
            "a2a.create" => {
                let read_limit = |name: &str, default: usize| -> Result<usize, String> {
                    match args.get(name) {
                        None | Some(Value::Null) => Ok(default),
                        Some(value) => value
                            .as_u64()
                            .and_then(|number| usize::try_from(number).ok())
                            .ok_or_else(|| {
                                format!("{name} must be a non-negative integer in range")
                            }),
                    }
                };
                let max_messages = read_limit(
                    "max_messages",
                    crate::protocols::DEFAULT_A2A_MESSAGE_LOG_CAPACITY,
                )?;
                let max_bytes = read_limit(
                    "max_bytes",
                    crate::protocols::DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES,
                )?;
                let id = next_handle("a2a");
                reg.a2a_logs.insert(
                    id.clone(),
                    A2AMessageLog::with_limits(max_messages, max_bytes),
                );
                Ok(json!({"handle": id}))
            }
            "a2a.message.create" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                let message = log.create_message(
                    args.get("sender").and_then(Value::as_str).unwrap_or(""),
                    args.get("recipient").and_then(Value::as_str).unwrap_or(""),
                    args.get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("query"),
                    args.get("payload").cloned().unwrap_or(Value::Null),
                    args.get("correlation_id").and_then(Value::as_str),
                );
                Ok(json!({"message": message}))
            }
            "a2a.endpoint.register" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                log.register_endpoint(name)?;
                Ok(json!({"registered": true}))
            }
            "a2a.endpoint.unregister" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                Ok(json!({"removed": log.unregister_endpoint(name)}))
            }
            "a2a.message.route" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                Ok(log.prepare_route(args.get("message").cloned().unwrap_or(Value::Null)))
            }
            "a2a.message.append" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                let appended = log.try_append(args.get("message").cloned().unwrap_or(Value::Null));
                Ok(json!({"appended": appended}))
            }
            "a2a.history" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                let correlation_id = args.get("correlation_id").and_then(Value::as_str);
                let messages = match args.get("limit") {
                    None | Some(Value::Null) => log.history(correlation_id),
                    Some(value) => {
                        let limit = value
                            .as_u64()
                            .and_then(|number| usize::try_from(number).ok())
                            .ok_or("limit must be a non-negative integer in range")?;
                        log.history_limited(correlation_id, limit)
                    }
                };
                Ok(json!({"messages": messages}))
            }
            "a2a.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg.a2a_logs.get(handle).ok_or("Invalid A2A log handle")?;
                log.clear();
                Ok(json!({"cleared": true}))
            }
            "acp.create" => {
                let id = next_handle("acp");
                reg.acp_managers
                    .insert(id.clone(), AcpSessionManager::new());
                Ok(json!({"handle": id}))
            }
            "acp.handle_rpc" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let manager = reg.acp_managers.get(handle).ok_or("Invalid ACP handle")?;
                let request = args.get("request").and_then(Value::as_str).unwrap_or("");
                let (needs_agent_prompt, response, session_id, prompt) =
                    manager.handle_rpc(request);
                let response =
                    serde_json::from_str::<Value>(&response).unwrap_or(Value::String(response));
                let id = if needs_agent_prompt {
                    response.clone()
                } else {
                    Value::Null
                };
                Ok(
                    json!({"needs_agent_prompt": needs_agent_prompt, "response": response, "id": id, "session_id": session_id, "prompt": prompt}),
                )
            }
            "acp.session_status" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let manager = reg.acp_managers.get(handle).ok_or("Invalid ACP handle")?;
                let session_id = args.get("session_id").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"status": manager.get_session_status(session_id)}))
            }
            "acp.complete_turn" => {
                let id = if let Some(raw) = args.get("id_json").and_then(Value::as_str) {
                    serde_json::from_str::<Value>(raw)
                        .map_err(|error| format!("Invalid serialized ACP id: {error}"))?
                } else if let Some(request) = args.get("request").and_then(Value::as_str) {
                    serde_json::from_str::<Value>(request)
                        .map_err(|error| format!("Invalid ACP request: {error}"))?
                        .get("id")
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    args.get("id").cloned().unwrap_or(Value::Null)
                };
                let response = args.get("response").cloned().unwrap_or(Value::Null);
                let session_id = args.get("session_id").cloned().unwrap_or(Value::Null);
                Ok(
                    json!({"jsonrpc":"2.0","id":id,"result":{"response":response,"sessionId":session_id}}),
                )
            }
            // 4. Plan, Skills, OTel, ACP, Eval
            "env.fingerprint" => {
                let requested_dir = args
                    .get("base_dir")
                    .filter(|value| !value.is_null())
                    .map(|value| value.as_str().ok_or("base_dir must be a string"))
                    .transpose()?;
                let dir = requested_dir.unwrap_or(".");
                let max_f = match args.get("max_files") {
                    None | Some(Value::Null) => {
                        if requested_dir.is_some() {
                            5000usize
                        } else {
                            100usize
                        }
                    }
                    Some(value) => {
                        let count = value
                            .as_u64()
                            .ok_or("max_files must be a non-negative integer")?;
                        if count > 9_007_199_254_740_991 {
                            return Err("max_files exceeds the cross-SDK safe integer range".into());
                        }
                        usize::try_from(count)
                            .map_err(|_| "max_files exceeds this platform's range")?
                    }
                };
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or_default();
                Ok(json!({
                    "file_hashes": capture_environment_fingerprint(dir, max_f),
                    "timestamp": timestamp,
                }))
            }
            "context.format_host_entries" => {
                let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
                let entries = args
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or("context.format_host_entries requires entries array")?;
                let mut lines = Vec::with_capacity(entries.len());
                let mut formatted_entries = Vec::with_capacity(entries.len());
                for entry in entries {
                    let key = entry
                        .get("key")
                        .and_then(Value::as_str)
                        .ok_or("context.format_host_entries entries require string key")?;
                    let text = entry
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or("context.format_host_entries entries require string text")?;
                    let preview = text.chars().take(120).collect::<String>();
                    let preview = if text.chars().count() > 120 {
                        format!("{preview}...")
                    } else {
                        preview
                    };
                    lines.push(format!("- `{key}`: {preview}"));
                    formatted_entries.push(json!({"key": key, "preview": preview}));
                }
                let output = if lines.is_empty() {
                    prompt.to_string()
                } else {
                    let block = format!(
                        "[Host Context Active ({} items)]:\n{}",
                        lines.len(),
                        lines.join("\n")
                    );
                    if prompt.is_empty() {
                        block
                    } else {
                        format!("{prompt}\n\n{block}")
                    }
                };
                Ok(json!({"prompt": output, "entries": formatted_entries}))
            }
            "skills.attach_prompt" => {
                let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
                let block = args
                    .get("catalog_prompt")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let output = if block.is_empty()
                    || prompt.contains("### Available Skills (Progressive Disclosure)")
                {
                    prompt.to_string()
                } else if prompt.trim().is_empty() {
                    block.to_string()
                } else {
                    format!("{prompt}\n\n{block}").trim().to_string()
                };
                Ok(json!({"prompt": output}))
            }
            "model.cascade.normalize" => {
                let providers = args
                    .get("providers")
                    .and_then(Value::as_array)
                    .ok_or("model.cascade.normalize requires providers array")?;
                if providers.is_empty() {
                    return Err("ModelCascade requires at least one provider".into());
                }
                let mut normalized = Vec::with_capacity(providers.len());
                for provider in providers {
                    let mut item = provider
                        .as_object()
                        .cloned()
                        .ok_or("Model cascade providers must be objects")?;
                    if item.contains_key("providers") {
                        return Err("Model cascade providers cannot themselves be cascades".into());
                    }
                    let model = item
                        .remove("name")
                        .or_else(|| item.get("model").cloned())
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .filter(|value| !value.trim().is_empty())
                        .ok_or("Model cascade providers require a model name")?;
                    item.insert("model".into(), Value::String(model));
                    normalized.push(Value::Object(item));
                }
                Ok(json!({"providers": normalized}))
            }
            "model.provider.normalize" => {
                let provider = args
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("openai_chat");
                let env_value = |names: &[&str]| {
                    names
                        .iter()
                        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
                };
                let supplied = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                let (default_model, default_url, env_model, env_url, env_key): (
                    &str,
                    &str,
                    &[&str],
                    &[&str],
                    &[&str],
                ) = match provider {
                    "openai_chat" | "openai_responses" => (
                        "gpt-4o-mini",
                        "https://api.openai.com/v1",
                        &["OPENAI_MODEL", "AZURE_AI_MODEL"],
                        &["OPENAI_BASE_URL", "AZURE_AI_ENDPOINT"],
                        &["OPENAI_API_KEY", "AZURE_AI_KEY"],
                    ),
                    "anthropic" => (
                        "claude-3-5-sonnet",
                        "https://api.anthropic.com/v1",
                        &["ANTHROPIC_MODEL"],
                        &["ANTHROPIC_BASE_URL"],
                        &["ANTHROPIC_API_KEY"],
                    ),
                    "gemini" => (
                        "gemini-2.5-flash",
                        "https://generativelanguage.googleapis.com/v1beta",
                        &["GEMINI_MODEL"],
                        &["GEMINI_BASE_URL"],
                        &["GEMINI_API_KEY"],
                    ),
                    _ => return Err(format!("Unsupported model provider '{provider}'")),
                };
                let mut result = args.as_object().cloned().unwrap_or_default();
                let current_tokens = result
                    .get("max_output_tokens")
                    .filter(|value| !value.is_null())
                    .cloned();
                let legacy_tokens = result
                    .get("max_tokens")
                    .filter(|value| !value.is_null())
                    .cloned();
                if current_tokens.is_some() && legacy_tokens.is_some() {
                    return Err(
                        "TypeError: Specify only one of max_output_tokens or max_tokens".into(),
                    );
                }
                if current_tokens.is_none() {
                    if let Some(value) = legacy_tokens {
                        result.insert("max_output_tokens".into(), value);
                    }
                }
                result.remove("max_tokens");
                let defer_runtime_validation = args
                    .get("defer_runtime_validation")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let model = supplied("model")
                    .or_else(|| env_value(env_model))
                    .unwrap_or_else(|| default_model.to_owned());
                let base_url = supplied("base_url")
                    .or_else(|| env_value(env_url))
                    .unwrap_or_else(|| default_url.to_owned());
                result.insert("model".into(), Value::String(model));
                result.insert(
                    "base_url".into(),
                    Value::String(base_url.trim_end_matches('/').to_owned()),
                );
                result.insert(
                    "api_key".into(),
                    Value::String(
                        supplied("api_key")
                            .or_else(|| env_value(env_key))
                            .unwrap_or_default(),
                    ),
                );
                if let Some(value) = result.get("max_output_tokens").filter(|v| !v.is_null()) {
                    if value.as_i64().is_none() && value.as_u64().is_none() {
                        return Err("ModelConfigurationError: max_output_tokens must be a positive 32-bit integer".into());
                    }
                    if !defer_runtime_validation
                        && !value
                            .as_u64()
                            .is_some_and(|number| number > 0 && number <= u32::MAX as u64)
                    {
                        return Err("ModelConfigurationError: max_output_tokens must be a positive 32-bit integer".into());
                    }
                }
                if let Some(value) = result.get("retry_attempts").filter(|v| !v.is_null()) {
                    if value.as_i64().is_none() && value.as_u64().is_none() {
                        return Err(
                            "ModelConfigurationError: retry_attempts must be an integer".into()
                        );
                    }
                }
                let fields: &[&str] = if defer_runtime_validation {
                    &[
                        "prompt_cost_per_million_tokens",
                        "completion_cost_per_million_tokens",
                    ]
                } else {
                    &[
                        "prompt_cost_per_million_tokens",
                        "completion_cost_per_million_tokens",
                        "cached_prompt_cost_per_million_tokens",
                        "cache_write_cost_per_million_tokens",
                    ]
                };
                for field in fields {
                    if let Some(value) = result.get(*field).filter(|v| !v.is_null()) {
                        let Some(rate) = value.as_f64() else {
                            return Err(format!("{field} must be a finite number"));
                        };
                        if !rate.is_finite() || rate < 0.0 {
                            return Err(format!("{field} must be non-negative"));
                        }
                    }
                }
                Ok(Value::Object(result))
            }
            "sqlite.dsn.parse" => {
                let dsn = args
                    .get("dsn")
                    .and_then(Value::as_str)
                    .ok_or("dsn must be a string")?;
                let (scheme, path) = crate::persistence::parse_sqlite_dsn(dsn)?;
                Ok(json!({"scheme": scheme, "path": path}))
            }
            "statistics.percentiles" => {
                let mut values = args
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or("values must be an array")?
                    .iter()
                    .map(|v| {
                        v.as_f64()
                            .filter(|x| x.is_finite())
                            .ok_or("values must contain finite numbers")
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                values.sort_by(f64::total_cmp);
                let n = values.len();
                let percentile = |p: usize| {
                    if n == 0 {
                        0.0
                    } else {
                        values[((n - 1) * p / 100).min(n - 1)]
                    }
                };
                Ok(
                    json!({"count": n, "p50": percentile(50), "p95": percentile(95), "p99": percentile(99)}),
                )
            }
            "env.verify" => {
                let dir = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
                let mut expected = HashMap::new();
                if let Some(obj) = args.get("file_hashes").and_then(|v| v.as_object()) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            expected.insert(k.clone(), s.to_string());
                        }
                    }
                }
                Ok(json!({"drift": verify_environment_integrity(&expected, dir)}))
            }
            "otel.resolve_exporter" => {
                let preset = args.get("preset").and_then(Value::as_str).unwrap_or("");
                let mut endpoint = args
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut headers = args
                    .get("headers")
                    .and_then(Value::as_object)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|(key, value)| {
                                value
                                    .as_str()
                                    .map(|value| (key.clone(), Value::String(value.to_owned())))
                            })
                            .collect::<serde_json::Map<String, Value>>()
                    })
                    .unwrap_or_default();
                let endpoint_was_supplied = endpoint.is_some();
                match preset {
                    "langfuse" => {
                        if !endpoint_was_supplied {
                            let host = args
                                .get("langfuse_host")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .or_else(|| std::env::var("LANGFUSE_HOST").ok())
                                .unwrap_or_else(|| "http://localhost:3000".to_owned());
                            endpoint = Some(format!(
                                "{}/api/public/otel/v1/traces",
                                host.trim_end_matches('/')
                            ));
                        }
                        let public_key = args
                            .get("api_key")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var("LANGFUSE_PUBLIC_KEY").ok());
                        let secret_key = args
                            .get("secret_key")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var("LANGFUSE_SECRET_KEY").ok());
                        if let (Some(public_key), Some(secret_key)) = (public_key, secret_key) {
                            if !public_key.is_empty() && !secret_key.is_empty() {
                                use base64::Engine;
                                let encoded = base64::engine::general_purpose::STANDARD
                                    .encode(format!("{public_key}:{secret_key}"));
                                headers.insert(
                                    "Authorization".to_owned(),
                                    Value::String(format!("Basic {encoded}")),
                                );
                            }
                        }
                    }
                    "langtrace" => {
                        if !endpoint_was_supplied {
                            endpoint = Some("https://api.langtrace.ai/api/trace".to_owned());
                        }
                        let api_key = args
                            .get("api_key")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var("LANGTRACE_API_KEY").ok());
                        if let Some(api_key) = api_key.filter(|value| !value.is_empty()) {
                            headers.insert("x-api-key".to_owned(), Value::String(api_key));
                        }
                    }
                    "phoenix" if !endpoint_was_supplied => {
                        endpoint = Some("http://localhost:6006/v1/traces".to_owned());
                    }
                    _ => {}
                }
                Ok(json!({
                    "endpoint": endpoint.unwrap_or_else(|| "http://localhost:4318/v1/traces".to_owned()),
                    "headers": headers,
                }))
            }
            "otel.exporter.create" => {
                let resolution = args.clone();
                let resolved_text =
                    ish_invoke_json("otel.resolve_exporter", &resolution.to_string());
                let resolved: Value =
                    serde_json::from_str(&resolved_text).map_err(|error| error.to_string())?;
                let resolved = resolved
                    .get("data")
                    .ok_or("OTel exporter resolution failed")?;
                let headers = resolved
                    .get("headers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut header_map = reqwest::header::HeaderMap::new();
                for (name, value) in &headers {
                    if let Some(value) = value.as_str() {
                        if let (Ok(name), Ok(value)) = (
                            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                            reqwest::header::HeaderValue::from_str(value),
                        ) {
                            header_map.insert(name, value);
                        }
                    }
                }
                let timeout_ms = args
                    .get("export_timeout")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(5.0)
                    .min(300.0);
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs_f64(timeout_ms))
                    .default_headers(header_map)
                    .build()
                    .map_err(|error| error.to_string())?;
                let handle = next_handle("otel_exporter");
                reg.otel_exporters.insert(
                    handle.clone(),
                    Arc::new(ParkingMutex::new(handles::OTelExporter {
                        endpoint: resolved
                            .get("endpoint")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        headers: headers.clone(),
                        service_name: args
                            .get("service_name")
                            .and_then(Value::as_str)
                            .unwrap_or("ish-agent")
                            .to_owned(),
                        mode: args
                            .get("trace_export_data")
                            .and_then(Value::as_str)
                            .unwrap_or("digest")
                            .to_lowercase(),
                        export_to_memory: args
                            .get("export_to_memory")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        disabled: args
                            .get("disabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        genai: args.get("genai").and_then(Value::as_bool).unwrap_or(false),
                        client,
                        spans: Vec::new(),
                        in_flight: Arc::new(tokio::sync::Semaphore::new(
                            handles::MAX_OTEL_EXPORTS_IN_FLIGHT,
                        )),
                        cancellation: CancellationToken::new(),
                    })),
                );
                Ok(
                    json!({"handle": handle, "endpoint": resolved.get("endpoint"), "headers": headers}),
                )
            }
            "otel.exporter.on_lifecycle" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let exporter = reg
                    .otel_exporters
                    .get(handle)
                    .ok_or("Invalid OTel exporter handle")?
                    .clone();
                let request = args
                    .get("request")
                    .ok_or("otel.exporter.on_lifecycle requires request")?;
                let event = request.get("event").and_then(Value::as_str).unwrap_or("");
                if !matches!(
                    event,
                    "after_model" | "after_tool" | "model_error" | "tool_error"
                ) {
                    return Ok(json!({"recorded": false}));
                }
                let mut cfg = exporter.lock();
                if cfg.disabled {
                    return Ok(json!({"recorded": false}));
                }
                let context = request.get("context").cloned().unwrap_or(Value::Null);
                let span_request = json!({"context": context, "service_name": cfg.service_name,
                    "mode": cfg.mode, "genai": cfg.genai, "now_ns": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos().min(u64::MAX as u128) as u64).unwrap_or(0)});
                let span_text = ish_invoke_json("otel.lifecycle_span", &span_request.to_string());
                let span_envelope: Value = serde_json::from_str(&span_text).unwrap_or(Value::Null);
                let Some(span) = span_envelope
                    .get("data")
                    .filter(|_| span_envelope.get("ok").and_then(Value::as_bool) == Some(true))
                    .cloned()
                else {
                    return Ok(json!({"recorded": false}));
                };
                if cfg.export_to_memory {
                    cfg.spans.push(span);
                    return Ok(json!({"recorded": true}));
                }
                let endpoint = cfg.endpoint.clone();
                let client = cfg.client.clone();
                let service_name = cfg.service_name.clone();
                let cancellation = cfg.cancellation.clone();
                let permit = match cfg.in_flight.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => return Ok(json!({"recorded": false, "dropped": true})),
                };
                drop(cfg);
                let payload_text = ish_invoke_json(
                    "otel.export_payload",
                    &json!({"service_name": service_name, "spans": [span]}).to_string(),
                );
                let envelope: Value = serde_json::from_str(&payload_text).unwrap_or(Value::Null);
                let Some(payload) = envelope
                    .get("data")
                    .filter(|_| envelope.get("ok").and_then(Value::as_bool) == Some(true))
                    .cloned()
                else {
                    return Ok(json!({"recorded": false}));
                };
                if let Ok(body) = serde_json::to_vec(&payload) {
                    shared_ffi_runtime().spawn(async move {
                        let _permit = permit;
                        tokio::select! {
                            _ = cancellation.cancelled() => {},
                            _ = client
                                .post(endpoint)
                                .header(reqwest::header::CONTENT_TYPE, "application/json")
                                .body(body)
                                .send() => {},
                        }
                    });
                }
                Ok(json!({"recorded": true}))
            }
            "otel.exporter.spans" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let exporter = reg
                    .otel_exporters
                    .get(handle)
                    .ok_or("Invalid OTel exporter handle")?;
                Ok(json!({"spans": exporter.lock().spans.clone()}))
            }
            "otel.project" => {
                let val = args.get("value").cloned().unwrap_or(Value::Null);
                let mode = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("digest");
                Ok(json!({"projected": project_otel_value(&val, mode)}))
            }
            "otel.build_span" => {
                let svc = args
                    .get("service_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ish-agent");
                let mode = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("digest");
                let tid = args
                    .get("trace_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tr_0");
                let sid = args
                    .get("span_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("sp_0");
                let pid = args.get("parent_span_id").and_then(|v| v.as_str());
                let et = args
                    .get("entity_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                let en = args
                    .get("entity_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("op");
                let dur = args.get("duration_ms").and_then(|v| v.as_f64());
                let err = args.get("error").and_then(|v| v.as_str());
                let now_ns = args
                    .get("now_ns")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1_700_000_000_000_000_000);
                let mut attrs = HashMap::new();
                if let Some(obj) = args.get("attributes").and_then(|v| v.as_object()) {
                    for (k, v) in obj {
                        attrs.insert(k.clone(), v.clone());
                    }
                }
                Ok(build_otlp_span_json(
                    svc, mode, tid, sid, pid, et, en, dur, err, attrs, now_ns,
                ))
            }
            "otel.lifecycle_span" => {
                let context = args
                    .get("context")
                    .and_then(Value::as_object)
                    .ok_or("otel.lifecycle_span requires a context object")?;
                let service_name = args
                    .get("service_name")
                    .and_then(Value::as_str)
                    .unwrap_or("ish-agent");
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("digest");
                let trace_id = context
                    .get("trace_id")
                    .and_then(Value::as_str)
                    .ok_or("otel.lifecycle_span context.trace_id is required")?;
                let span_id = context
                    .get("span_id")
                    .and_then(Value::as_str)
                    .ok_or("otel.lifecycle_span context.span_id is required")?;
                let parent_span_id = context.get("parent_span_id").and_then(Value::as_str);
                let entity_type = context
                    .get("entity_type")
                    .and_then(Value::as_str)
                    .ok_or("otel.lifecycle_span context.entity_type is required")?;
                let entity_name = context
                    .get("entity_name")
                    .and_then(Value::as_str)
                    .ok_or("otel.lifecycle_span context.entity_name is required")?;
                let duration_ms = context.get("duration_ms").and_then(Value::as_f64);
                let error = context.get("error").and_then(Value::as_str);
                let mut attributes = HashMap::new();
                attributes.insert("service.name".to_string(), json!(service_name));
                attributes.insert("entity.name".to_string(), json!(entity_name));
                attributes.insert("entity.type".to_string(), json!(entity_type));
                if let Some(input) = context
                    .get("input_payload")
                    .filter(|value| !value.is_null())
                {
                    attributes.insert("input.payload".to_string(), input.clone());
                    // Standard OpenTelemetry GenAI / OpenLLMetry / Langfuse attributes
                    let val_str = if input.is_string() {
                        input.as_str().unwrap().to_string()
                    } else {
                        serde_json::to_string(input).unwrap_or_default()
                    };
                    attributes.insert("input.value".to_string(), json!(val_str));
                    attributes.insert("langfuse.observation.input".to_string(), json!(val_str));
                }
                if let Some(output) = context
                    .get("output_payload")
                    .filter(|value| !value.is_null())
                {
                    attributes.insert("output.payload".to_string(), output.clone());
                    // Standard OpenTelemetry GenAI / OpenLLMetry / Langfuse attributes
                    let val_str = if output.is_string() {
                        output.as_str().unwrap().to_string()
                    } else {
                        serde_json::to_string(output).unwrap_or_default()
                    };
                    attributes.insert("output.value".to_string(), json!(val_str));
                    attributes.insert("langfuse.observation.output".to_string(), json!(val_str));
                }
                if let Some(error) = error {
                    attributes.insert("error".to_string(), json!(true));
                    attributes.insert("error.message".to_string(), json!(error));
                }
                if args.get("genai").and_then(Value::as_bool).unwrap_or(false) {
                    attributes.insert("gen_ai.system".to_string(), json!("ish"));
                    attributes.insert(
                        "traceloop.span.kind".to_string(),
                        json!(if entity_type == "model" {
                            "agent"
                        } else {
                            "tool"
                        }),
                    );
                    attributes.insert("traceloop.entity.name".to_string(), json!(entity_name));
                    if entity_type == "model" {
                        attributes.insert("gen_ai.request.model".to_string(), json!(entity_name));
                        if let Some(Value::Array(messages)) = context
                            .get("input_payload")
                            .filter(|value| !value.is_null())
                        {
                            let projected = project_otel_value(&json!(messages), mode);
                            attributes.insert(
                                "gen_ai.prompt".to_string(),
                                json!(serde_json::to_string(&projected).unwrap_or_default()),
                            );
                        }
                        if let Some(output) = context
                            .get("output_payload")
                            .filter(|value| !value.is_null())
                        {
                            let projected = project_otel_value(output, mode);
                            attributes.insert(
                                "gen_ai.completion".to_string(),
                                json!(serde_json::to_string(&projected).unwrap_or_default()),
                            );
                        }
                        if let Some(metadata) = context.get("metadata").and_then(Value::as_object) {
                            for name in ["prompt_tokens", "completion_tokens"] {
                                if let Some(value) =
                                    metadata.get(name).filter(|value| value.is_number())
                                {
                                    let key = if name == "prompt_tokens" {
                                        "gen_ai.usage.prompt_tokens"
                                    } else {
                                        "gen_ai.usage.completion_tokens"
                                    };
                                    attributes.insert(key.to_string(), value.clone());
                                }
                            }
                        }
                    }
                }
                if let Some(extra) = args.get("attributes").and_then(Value::as_object) {
                    for (key, value) in extra {
                        attributes.insert(key.clone(), value.clone());
                    }
                }
                let now_ns = args
                    .get("now_ns")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64)
                            .unwrap_or(0)
                    });
                Ok(build_otlp_span_json(
                    service_name,
                    mode,
                    trace_id,
                    span_id,
                    parent_span_id,
                    entity_type,
                    entity_name,
                    duration_ms,
                    error,
                    attributes,
                    now_ns,
                ))
            }
            "otel.export_payload" => {
                let service_name = args
                    .get("service_name")
                    .and_then(Value::as_str)
                    .unwrap_or("ish-agent");
                let spans = args
                    .get("spans")
                    .and_then(Value::as_array)
                    .ok_or("otel.export_payload requires a spans array")?;
                Ok(json!({
                    "resourceSpans": [{
                        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": service_name}}]},
                        "scopeSpans": [{"scope": {"name": "ish-agent-harness", "version": "1.0.0"}, "spans": spans}]
                    }]
                }))
            }
            "trace.context.parse" => {
                let traceparent = args
                    .get("traceparent")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "traceparent is required and must be a string".to_string())?;
                let tracestate = args.get("tracestate").and_then(Value::as_str);
                let context = crate::interceptors::TraceContext::parse(traceparent, tracestate)
                    .map_err(str::to_string)?;
                serde_json::to_value(context).map_err(|error| error.to_string())
            }
            "trace.context.format" => {
                let trace_id = args
                    .get("trace_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "trace_id is required and must be a string".to_string())?;
                let parent_id = args
                    .get("parent_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "parent_id is required and must be a string".to_string())?;
                let flags = args
                    .get("trace_flags")
                    .and_then(Value::as_str)
                    .unwrap_or("01");
                Ok(
                    json!({"traceparent": crate::interceptors::TraceParent::format(trace_id, parent_id, flags).map_err(str::to_string)?}),
                )
            }
            "trace.context.child" => {
                let traceparent = args
                    .get("traceparent")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "traceparent is required and must be a string".to_string())?;
                let child_span_id = args
                    .get("child_span_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "child_span_id is required and must be a string".to_string())?;
                let tracestate = args.get("tracestate").and_then(Value::as_str);
                let context = crate::interceptors::TraceContext::parse(traceparent, tracestate)
                    .and_then(|context| context.child(child_span_id))
                    .map_err(str::to_string)?;
                serde_json::to_value(context).map_err(|error| error.to_string())
            }
            "prompt.assemble" => {
                let base = args
                    .get("base_instructions")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let parse_pairs = |field: &str, key: &str, value: &str| {
                    args.get(field)
                        .map(|entries| {
                            entries
                                .as_array()
                                .ok_or_else(|| format!("{field} must be an array"))?
                                .iter()
                                .map(|entry| {
                                    let entry = entry.as_object().ok_or_else(|| {
                                        format!("{field} entries must be objects")
                                    })?;
                                    let key_value =
                                        entry.get(key).and_then(Value::as_str).ok_or_else(
                                            || format!("{field} entries require string {key}"),
                                        )?;
                                    let content_value =
                                        entry.get(value).and_then(Value::as_str).ok_or_else(
                                            || format!("{field} entries require string {value}"),
                                        )?;
                                    Ok((key_value.to_string(), content_value.to_string()))
                                })
                                .collect::<Result<Vec<_>, String>>()
                        })
                        .unwrap_or_else(|| Ok(Vec::new()))
                };
                let subagents = parse_pairs("subagents", "name", "description")?;
                let context_projections = parse_pairs("context_projections", "key", "value")?;
                let context_block = match args.get("context_block") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(value)) => Some(value.as_str()),
                    _ => return Err("context_block must be a string or null".into()),
                };
                Ok(json!({"prompt": assemble_system_prompt(
                    base,
                    &subagents,
                    &context_projections,
                    context_block,
                )}))
            }
            "subagent.task.schema" => {
                let host_descriptors = args
                    .get("host_subagents")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| {
                                let name = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .filter(|name| !name.trim().is_empty())
                                    .ok_or_else(|| {
                                        "host subagent descriptors require a non-empty name"
                                            .to_string()
                                    })?;
                                let description = item
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                Ok((
                                    name.to_string(),
                                    description.to_string(),
                                    item.get("return_direct").and_then(Value::as_bool)
                                        == Some(true),
                                    item.get("requires_approval").and_then(Value::as_bool)
                                        == Some(true),
                                ))
                            })
                            .collect::<Result<Vec<_>, String>>()
                    })
                    .transpose()?;
                if args.get("standalone").and_then(Value::as_bool) == Some(true) {
                    let Some([(name, description, return_direct, requires_approval)]) =
                        host_descriptors.as_deref()
                    else {
                        return Err(
                            "A standalone host subagent tool requires one descriptor".into()
                        );
                    };
                    let parameters = json!({
                        "type": "object",
                        "properties": {
                            "task": {"type": "string", "description": "Task for the child agent."},
                            "context": {"type": "string", "description": "Optional context for the task."}
                        },
                        "required": ["task"]
                    });
                    return Ok(json!({
                        "parameters": parameters,
                        "tool": {
                            "name": name,
                            "description": description,
                            "parameters": parameters,
                            "return_direct": return_direct,
                            "requires_approval": requires_approval
                        }
                    }));
                }
                let (agents, host_metadata) = if let Some(descriptors) = host_descriptors {
                    let mut names = HashSet::new();
                    for (name, _, _, _) in &descriptors {
                        if !names.insert(name.as_str()) {
                            return Err(format!(
                                "host subagent names must be unique: duplicate '{name}'"
                            ));
                        }
                    }
                    (
                        descriptors
                            .iter()
                            .map(|(name, description, _, _)| (name.clone(), description.clone()))
                            .collect::<Vec<_>>(),
                        Some(descriptors),
                    )
                } else {
                    let agents: std::collections::BTreeMap<String, String> =
                        serde_json::from_value(
                            args.get("subagents").cloned().unwrap_or_else(|| json!({})),
                        )
                        .map_err(|error| format!("Invalid subagent descriptors: {error}"))?;
                    (agents.into_iter().collect::<Vec<_>>(), None)
                };
                let names = agents
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>();
                let quoted = names
                    .iter()
                    .map(|name| format!("'{name}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let description = format!(
                    "Delegate a task to a specialized autonomous subagent ({quoted}). Provide subagent_name and prompt."
                );
                let mut result = json!({
                    "parameters": crate::subagents::task_tool_parameters_schema(&agents),
                });
                if args.get("include_description").and_then(Value::as_bool) == Some(true) {
                    result["description"] = json!(description);
                }
                if let Some(name) = args.get("unknown_name").and_then(Value::as_str) {
                    result["unknown_message"] = json!(format!(
                        "Error: Unknown subagent '{name}'. Available: {}",
                        names.join(", ")
                    ));
                }
                if let Some(descriptors) = host_metadata {
                    let return_direct = descriptors.len() == 1 && descriptors[0].2;
                    let requires_approval = descriptors.iter().any(|descriptor| descriptor.3);
                    result["tool"] = json!({
                        "name": "task",
                        "description": description,
                        "parameters": result["parameters"],
                        "return_direct": return_direct,
                        "requires_approval": requires_approval
                    });
                }
                Ok(result)
            }
            "subagent.task.normalize" => {
                let arguments = args.get("arguments").unwrap_or(&Value::Null);
                if args.get("standalone").and_then(Value::as_bool) == Some(true) {
                    let arguments = arguments
                        .as_object()
                        .ok_or("Subagent arguments must be an object")?;
                    let prompt = arguments
                        .get("task")
                        .and_then(Value::as_str)
                        .ok_or("Subagent task must be a string")?;
                    return Ok(json!({
                        "subagent_name": "",
                        "prompt": prompt,
                        "context": arguments.get("context").and_then(Value::as_str)
                    }));
                }
                let normalized = crate::subagents::normalize_task_arguments(arguments)?;
                serde_json::to_value(normalized).map_err(|error| error.to_string())
            }
            "subagent.task.prepare" => {
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "subagent.task.prepare requires a string prompt".to_string())?;
                let source_data: Vec<(String, String)> = args
                    .get("source_data")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|item| {
                        let key = item.get("key").and_then(Value::as_str).ok_or_else(|| {
                            "source_data entries require a string key".to_string()
                        })?;
                        let value = item.get("value").and_then(Value::as_str).ok_or_else(|| {
                            "source_data entries require a string value".to_string()
                        })?;
                        Ok((key.to_string(), value.to_string()))
                    })
                    .collect::<Result<_, String>>()?;
                Ok(crate::subagents::prepare_task_prompt(
                    prompt,
                    &source_data,
                    args.get("pass_by_reference")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    args.get("subagent_instructions")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ))
            }
            "subagent.task.virtualized_reference" => {
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let handle = args
                    .get("handle")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace("$BLOB:", "$DATA:");
                let chars = args.get("chars").and_then(Value::as_u64).unwrap_or(0);
                Ok(
                    json!({"text": format!("[Source Data Reference — {key}]: Virtualized payload ({chars} chars) stored as handle `{handle}`. Pass `{handle}` to analytical tools to dereference in-memory.")}),
                )
            }
            "subagent.task.virtualization_plan" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let threshold =
                    args.get("threshold").and_then(Value::as_u64).unwrap_or(600) as usize;
                Ok(
                    json!({"virtualize":text.chars().count() > threshold,"chars":text.chars().count()}),
                )
            }
            "subagent.task.format_report" => {
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let agent = args.get("agent").and_then(Value::as_str).unwrap_or("");
                let report = args.get("report").and_then(Value::as_str).unwrap_or("");
                let preview = report
                    .chars()
                    .take(600)
                    .collect::<String>()
                    .trim()
                    .to_string();
                let truncated = report.chars().count() > 600;
                Ok(
                    json!({"text": format!("[Subagent Report stored by reference in Context: key='{key}' ({} chars)]\nSummary Preview:\n{}{}\nUse `read_context('{key}')` to inspect full details as needed.", report.chars().count(), preview, if truncated { "..." } else { "" }), "agent": agent}),
                )
            }
            "approval.snapshot.prepare" => {
                let snapshot_id = args
                    .get("snapshot_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let action = args.get("action").filter(|value| !value.is_null()).cloned();
                let mut history = args
                    .get("history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let pending_actions = action.as_ref().map(|value| vec![json!({
                    "name": value.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": value.get("arguments").cloned().unwrap_or_else(|| json!({})),
                    "id": value.get("id").cloned().unwrap_or(Value::Null)
                })]).unwrap_or_default();
                if let Some(action) = action {
                    let action_id = action.get("id").and_then(Value::as_str).unwrap_or("");
                    let exists = history.iter().any(|message| {
                        message.get("role").and_then(Value::as_str) == Some("assistant")
                            && message
                                .get("tool_calls")
                                .and_then(Value::as_array)
                                .is_some_and(|calls| {
                                    calls.iter().any(|call| {
                                        call.get("id").and_then(Value::as_str) == Some(action_id)
                                    })
                                })
                    });
                    if !exists {
                        history
                            .push(json!({"role":"assistant","content":"","tool_calls":[action]}));
                    }
                }
                Ok(json!({
                    "snapshot_data":{"snapshot_id":snapshot_id},
                    "status":"pending_approval",
                    "history":history,
                    "pending_actions":pending_actions
                }))
            }
            "subagent.guard.check" => {
                let target_agent = args
                    .get("target_agent")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "subagent.guard.check requires target_agent".to_string())?;
                let depth = args
                    .get("depth")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "subagent.guard.check requires integer depth".to_string())?;
                let max_depth = args
                    .get("max_depth")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "subagent.guard.check requires integer max_depth".to_string())?;
                let chain: Vec<String> =
                    serde_json::from_value(args.get("chain").cloned().unwrap_or_else(|| json!([])))
                        .map_err(|error| format!("Invalid delegation chain: {error}"))?;
                Ok(crate::subagents::check_recursion_guard(
                    target_agent,
                    depth,
                    &chain,
                    max_depth,
                ))
            }
            "server.validate_bind" => {
                let host = match args.get("host") {
                    None => "127.0.0.1",
                    Some(value) => value
                        .as_str()
                        .ok_or_else(|| "server.validate_bind host must be a string".to_string())?,
                };
                let has_auth_token = match args.get("has_auth_token") {
                    None => false,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        "server.validate_bind has_auth_token must be a boolean".to_string()
                    })?,
                };
                validate_http_server_bind(host, has_auth_token)?;
                let request_timeout_seconds = match args.get("request_timeout_seconds") {
                    None | Some(Value::Null) => 15.0,
                    Some(value) => value.as_f64().ok_or_else(|| {
                        "server.validate_bind request_timeout_seconds must be a finite number"
                            .to_string()
                    })?,
                };
                if !request_timeout_seconds.is_finite() {
                    return Err(
                        "server.validate_bind request_timeout_seconds must be a finite number"
                            .into(),
                    );
                }
                Ok(json!({
                    "allowed": true,
                    "request_timeout_seconds": request_timeout_seconds.max(0.1),
                    "max_body_bytes": DEFAULT_HTTP_MAX_BODY_BYTES
                }))
            }
            "server.validate_request" => {
                let token = match args.get("auth_token") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.validate_request auth_token must be a string or null".to_string()
                    })?),
                };
                let authorization = match args.get("authorization") {
                    None => "",
                    Some(value) => value.as_str().ok_or_else(|| {
                        "server.validate_request authorization must be a string".to_string()
                    })?,
                };
                let content_length = match args.get("content_length") {
                    None => 0,
                    Some(value) => value.as_i64().ok_or_else(|| {
                        "server.validate_request content_length must be an integer".to_string()
                    })?,
                };
                let transfer_encoding = match args.get("transfer_encoding") {
                    None | Some(Value::Null) => "",
                    Some(value) => value.as_str().ok_or_else(|| {
                        "server.validate_request transfer_encoding must be a string".to_string()
                    })?,
                };
                let has_content_length = match args.get("has_content_length") {
                    None => false,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        "server.validate_request has_content_length must be a boolean".to_string()
                    })?,
                };
                let max_body_bytes = match args.get("max_body_bytes") {
                    None => DEFAULT_HTTP_MAX_BODY_BYTES,
                    Some(value) => usize::try_from(value.as_u64().ok_or_else(|| {
                        "server.validate_request max_body_bytes must be a non-negative integer"
                            .to_string()
                    })?)
                    .map_err(|_| {
                        "server.validate_request max_body_bytes exceeds the platform limit"
                            .to_string()
                    })?,
                };
                let result =
                    validate_http_request(authorization, token, content_length, max_body_bytes)
                        .and_then(|()| {
                            validate_http_request_framing(transfer_encoding, has_content_length)
                        });
                match result {
                    Ok(()) => Ok(json!({"allowed": true, "status": 200})),
                    Err((status, error)) => {
                        Ok(json!({"allowed": false, "status": status, "error": error}))
                    }
                }
            }
            "server.route" => {
                let method = args
                    .get("method")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "server.route method must be a string".to_string())?;
                let target = args
                    .get("target")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "server.route target must be a string".to_string())?;
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let accept = args.get("accept").and_then(Value::as_str).unwrap_or("");
                plan_http_route(method, target, body.as_bytes(), accept)
            }
            "server.sse_frame" => {
                if let Some(comment) = args.get("comment") {
                    if args.get("event_type").is_some() || args.get("data").is_some() {
                        return Err(
                            "server.sse_frame comment cannot be combined with event_type or data"
                                .to_string(),
                        );
                    }
                    let comment = comment
                        .as_str()
                        .ok_or_else(|| "server.sse_frame comment must be a string".to_string())?;
                    return Ok(json!({"frame": crate::http_server::format_sse_comment(comment)}));
                }
                let event_type = match args.get("event_type") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.sse_frame event_type must be a string or null".to_string()
                    })?),
                };
                let data = args
                    .get("data")
                    .ok_or_else(|| "server.sse_frame requires data".to_string())?;
                let frame = crate::http_server::format_sse_frame(event_type, data)?;
                Ok(json!({"frame": frame}))
            }
            "server.json_body" => {
                let data = args
                    .get("data")
                    .ok_or_else(|| "server.json_body requires data".to_string())?;
                let body = crate::http_server::format_json_response_body(data)?;
                Ok(json!({"body": body, "content_type": "application/json; charset=utf-8"}))
            }
            "server.response_plan" => match (args.get("outcome"), args.get("status")) {
                (Some(outcome), None) => {
                    let outcome = outcome.as_str().ok_or_else(|| {
                        "server.response_plan outcome must be a string".to_string()
                    })?;
                    crate::http_server::response_plan(outcome, &args)
                }
                (None, Some(status)) => {
                    let status = status.as_i64().ok_or_else(|| {
                        "server.response_plan status must be an integer".to_string()
                    })?;
                    let data = args
                        .get("data")
                        .ok_or_else(|| "server.response_plan requires data".to_string())?;
                    crate::http_server::response_plan_for_status(status, data)
                }
                _ => Err(
                    "server.response_plan requires exactly one of outcome or status".to_string(),
                ),
            },
            "server.stream_plan" => {
                let format = args
                    .get("format")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "server.stream_plan format must be a string".to_string())?;
                crate::http_server::stream_plan(format)
            }
            "server.stream_record" => {
                let format = args
                    .get("format")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "server.stream_record format must be a string".to_string())?;
                let event_type = match args.get("event_type") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.stream_record event_type must be a string or null".to_string()
                    })?),
                };
                let comment = match args.get("comment") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.stream_record comment must be a string or null".to_string()
                    })?),
                };
                let event_source = match args.get("event_source") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.stream_record event_source must be a string or null".to_string()
                    })?),
                };
                let data = args
                    .get("data")
                    .ok_or_else(|| "server.stream_record requires data".to_string())?;
                let record = crate::http_server::format_stream_record(
                    format,
                    event_type,
                    event_source,
                    data,
                    comment,
                )?;
                Ok(json!({"record": record}))
            }
            "crypto.sha256" => {
                let data = args.get("text").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"sha256": crate::crypto::hash_sha256(data.as_bytes())}))
            }
            "crypto.info" => Ok(json!({
                "backend": crate::crypto::active_backend_name(),
                "cpu_features": crate::crypto::detect_cpu_features(),
            })),
            "model.decide" => {
                let provider = args
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("openai");
                let model = args
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("gpt-4o-mini");
                let base_url = args
                    .get("base_url")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let api_key = args
                    .get("api_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = args
                    .get("input")
                    .and_then(Value::as_str)
                    .ok_or("model.decide requires an 'input' string")?;
                let raw_questions = args
                    .get("questions")
                    .and_then(Value::as_array)
                    .ok_or("model.decide requires a 'questions' array")?;

                let questions: Vec<ish_models::DecisionQuestion> =
                    serde_json::from_value(Value::Array(raw_questions.clone()))
                        .map_err(|e| format!("Invalid decision questions schema: {e}"))?;

                #[cfg(test)]
                let mock_response = args.get("mock_response");
                #[cfg(test)]
                if let Some(mock_val) = mock_response {
                    let parsed = ish_models::DecisionsClient::parse_mock_response(
                        provider, model, &questions, mock_val,
                    )?;
                    return serde_json::to_value(parsed).map_err(|e| e.to_string());
                }

                let mut client = ish_models::DecisionsClient::new(
                    provider.to_string(),
                    model.to_string(),
                    base_url,
                    api_key,
                );
                if let Some(seconds) = args.get("timeout").and_then(Value::as_f64) {
                    let seconds = if seconds.is_finite() {
                        seconds.clamp(0.1, 86_400.0)
                    } else {
                        60.0
                    };
                    client.timeout = std::time::Duration::from_secs_f64(seconds);
                }
                client.retry_attempts = match args.get("retry_attempts") {
                    None | Some(Value::Null) => client.retry_attempts,
                    Some(serde_json::Value::Number(value)) if value.is_f64() => {
                        return Err(
                            "ModelConfigurationError: retry_attempts must be an integer".into()
                        );
                    }
                    Some(value) => value
                        .as_u64()
                        .unwrap_or(client.retry_attempts as u64)
                        .min(10) as u32,
                };
                match args.get("max_tokens") {
                    None | Some(Value::Null) => {}
                    Some(value) => {
                        let tokens = value
                            .as_u64()
                            .filter(|v| *v >= 1 && *v <= u32::MAX as u64)
                            .ok_or("ModelConfigurationError: max_tokens must be a positive 32-bit integer")?;
                        client.max_tokens = tokens as u32;
                    }
                }
                match args.get("temperature") {
                    None | Some(Value::Null) => {}
                    Some(value) => {
                        let temp = value
                            .as_f64()
                            .filter(|v| v.is_finite())
                            .ok_or("ModelConfigurationError: temperature must be finite")?;
                        client.temperature = temp;
                    }
                }
                match args.get("anthropic_version") {
                    None | Some(Value::Null) => {}
                    Some(value) => {
                        let version = value
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or(
                            "ModelConfigurationError: anthropic_version must be a non-empty string",
                        )?;
                        client.anthropic_version = version.to_string();
                    }
                }
                match args.get("extra_headers") {
                    None | Some(Value::Null) => {}
                    Some(Value::Object(entries)) => {
                        for (raw_name, raw_value) in entries {
                            let value_str = raw_value.as_str().ok_or_else(|| {
                                format!("ModelConfigurationError: extra_headers['{raw_name}'] must be a string")
                            })?;
                            let header_name =
                                reqwest::header::HeaderName::from_bytes(raw_name.as_bytes())
                                    .map_err(|e| {
                                        format!("ModelConfigurationError: invalid header name '{raw_name}': {e}")
                                    })?;
                            let header_value = reqwest::header::HeaderValue::from_str(value_str)
                                .map_err(|e| {
                                    format!("ModelConfigurationError: invalid header value for '{raw_name}': {e}")
                                })?;
                            client.extra_headers.insert(header_name, header_value);
                        }
                    }
                    Some(_) => {
                        return Err(
                            "ModelConfigurationError: extra_headers must be a JSON object".into(),
                        );
                    }
                }
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("Failed to create async runtime: {e}"))?;
                let resp = rt.block_on(client.decide(input, &questions))?;
                serde_json::to_value(resp).map_err(|e| e.to_string())
            }
            "handle.close" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let removed = close_registered_handle(reg, handle)?;
                Ok(json!({"closed": removed}))
            }
            _ => Err(format!("Unknown operation '{}'", op)),
        })(),
    };

    match res {
        Ok(val) => json!({"ok": true, "data": val}).to_string(),
        Err(err) => error_envelope(err).to_string(),
    }
}

pub mod c_api;
pub use c_api::*;

#[cfg(test)]
mod subagent_abi_tests {
    use serde_json::{json, Value};

    #[test]
    fn abi_operations_expose_the_shared_schema_and_argument_normalizer() {
        let schema_envelope = crate::ffi::ish_invoke_json(
            "subagent.task.schema",
            r#"{"subagents":{"shard_analyst":"Analyze telemetry"}}"#,
        );
        let schema_envelope: Value = serde_json::from_str(&schema_envelope).unwrap();
        assert_eq!(schema_envelope["ok"], true);
        assert_eq!(
            schema_envelope["data"]["parameters"]["required"],
            json!(["subagent_name", "prompt"])
        );

        let normalized_envelope = crate::ffi::ish_invoke_json(
            "subagent.task.normalize",
            r#"{"arguments":{"subagent_type":"shard_analyst","description":"Inspect the incident","extra":"ignored"}}"#,
        );
        let normalized_envelope: Value = serde_json::from_str(&normalized_envelope).unwrap();
        assert_eq!(normalized_envelope["ok"], true);
        assert_eq!(
            normalized_envelope["data"],
            json!({
                "subagent_name":"shard_analyst",
                "prompt":"Inspect the incident",
                "context":null
            })
        );

        let prepared_envelope = crate::ffi::ish_invoke_json(
            "subagent.task.prepare",
            r#"{"prompt":"Review invoice totals","source_data":[{"key":"invoice_data","value":"total = 12"},{"key":"private_notes","value":"secret"}]}"#,
        );
        let prepared_envelope: Value = serde_json::from_str(&prepared_envelope).unwrap();
        assert_eq!(prepared_envelope["ok"], true);
        assert_eq!(
            prepared_envelope["data"]["source_data"]["invoice_data"],
            "total = 12"
        );
        assert!(prepared_envelope["data"]["source_data"]
            .get("private_notes")
            .is_none());

        let abi_envelope = crate::ffi::ish_invoke_json(
            "abi.validate",
            r#"{"operation":"subagent.task.prepare","payload":{"prompt":"Analyze","source_data":[]}}"#,
        );
        let abi_envelope: Value = serde_json::from_str(&abi_envelope).unwrap();
        assert_eq!(abi_envelope["ok"], true);
        assert_eq!(abi_envelope["data"]["valid"], true);

        let guard_envelope = crate::ffi::ish_invoke_json(
            "subagent.guard.check",
            r#"{"target_agent":"parent","depth":1,"chain":["parent"],"max_depth":4}"#,
        );
        let guard_envelope: Value = serde_json::from_str(&guard_envelope).unwrap();
        assert_eq!(guard_envelope["ok"], true);
        assert_eq!(guard_envelope["data"]["allowed"], false);
        assert_eq!(guard_envelope["data"]["reason"], "cycle");
    }
}

#[cfg(test)]
mod prompt_abi_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    #[test]
    fn prompt_assembly_shares_subagents_and_context_projections() {
        let response = ish_invoke_json(
            "prompt.assemble",
            r#"{"base_instructions":"Base rules","subagents":[{"name":"researcher","description":"Find sources"}],"context_projections":[{"key":"ticket","value":"T-42"}],"context_block":"Context tools available"}"#,
        );
        let envelope: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["data"]["prompt"], "Base rules\n\n### Available Subagents\nDelegate to subagents using the `task` tool:\n- `researcher`: Find sources\n\n### Shared Context: `ticket`\nT-42\n\nContext tools available");

        let invalid = ish_invoke_json(
            "prompt.assemble",
            r#"{"subagents":[{"name":"missing-description"}]}"#,
        );
        let envelope: Value = serde_json::from_str(&invalid).unwrap();
        assert_eq!(envelope["ok"], false);
    }
}

#[cfg(test)]
mod agui_abi_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    #[test]
    fn agui_validation_and_sse_formatting_are_shared() {
        let response = ish_invoke_json(
            "agui.event.sse",
            r#"{"event_type":"thought","data":"Analyzing query requirements...","timestamp":1.25}"#,
        );
        let envelope: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["data"]["sse"], "event: thought\ndata: {\"event_type\": \"thought\", \"data\": \"Analyzing query requirements...\", \"timestamp\": 1.25}\n\n");

        let defaulted = ish_invoke_json(
            "agui.event.validate",
            r#"{"event_type":"token","data":"hello"}"#,
        );
        let envelope: Value = serde_json::from_str(&defaulted).unwrap();
        assert_eq!(envelope["ok"], true);
        let timestamp = envelope["data"]["timestamp"].as_f64().unwrap();
        assert!(timestamp.is_finite() && timestamp > 0.0);

        let explicit = ish_invoke_json(
            "agui.event.validate",
            r#"{"event_type":"token","data":"hello","timestamp":0.0}"#,
        );
        let envelope: Value = serde_json::from_str(&explicit).unwrap();
        assert_eq!(envelope["data"]["timestamp"], 0.0);

        let invalid = ish_invoke_json(
            "agui.event.validate",
            r#"{"event_type":"unknown","data":null,"timestamp":1.0}"#,
        );
        let envelope: Value = serde_json::from_str(&invalid).unwrap();
        assert_eq!(envelope["ok"], false);
        assert!(envelope["error"]
            .as_str()
            .unwrap()
            .contains("Unsupported AG-UI event type"));
    }
}

#[cfg(test)]
mod a2a_limit_validation_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    fn invoke(op: &str, args: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &args.to_string()))
            .expect("FFI returns a JSON envelope")
    }

    #[test]
    fn a2a_create_rejects_invalid_limits_and_preserves_defaults_and_zero() {
        for (field, value) in [
            ("max_messages", serde_json::json!(-1)),
            ("max_messages", serde_json::json!("bad")),
            ("max_bytes", serde_json::json!(-1)),
            ("max_bytes", serde_json::json!("bad")),
        ] {
            let response = invoke("a2a.create", serde_json::json!({field: value}));
            assert_eq!(response["ok"], false);
            assert_eq!(
                response["error"],
                format!("{field} must be a non-negative integer in range")
            );
        }

        let omitted = invoke("a2a.create", serde_json::json!({}));
        assert_eq!(omitted["ok"], true);
        let handle = omitted["data"]["handle"].as_str().unwrap();
        let history = invoke("a2a.history", serde_json::json!({"handle": handle}));
        assert_eq!(history["ok"], true);
        assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 0);
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));

        let zero = invoke(
            "a2a.create",
            serde_json::json!({"max_messages": 0, "max_bytes": 0}),
        );
        assert_eq!(zero["ok"], true);
        let handle = zero["data"]["handle"].as_str().unwrap();
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));
    }

    #[test]
    fn a2a_history_rejects_invalid_limit_and_preserves_zero() {
        let created = invoke("a2a.create", serde_json::json!({}));
        let handle = created["data"]["handle"].as_str().unwrap();
        for value in [serde_json::json!(-1), serde_json::json!("bad")] {
            let response = invoke(
                "a2a.history",
                serde_json::json!({"handle": handle, "limit": value}),
            );
            assert_eq!(response["ok"], false);
            assert_eq!(
                response["error"],
                "limit must be a non-negative integer in range"
            );
        }

        let zero = invoke(
            "a2a.history",
            serde_json::json!({"handle": handle, "limit": 0}),
        );
        assert_eq!(zero["ok"], true);
        assert_eq!(zero["data"]["messages"].as_array().unwrap().len(), 0);
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));
    }

    #[test]
    fn a2a_route_operations_own_endpoint_lookup_and_history_decision() {
        let created = invoke("a2a.create", serde_json::json!({}));
        let handle = created["data"]["handle"].as_str().unwrap();

        let invalid = invoke(
            "a2a.endpoint.register",
            serde_json::json!({"handle": handle, "name": "  "}),
        );
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["error"], "A2A endpoint name must not be blank");

        let registered = invoke(
            "a2a.endpoint.register",
            serde_json::json!({"handle": handle, "name": "worker"}),
        );
        assert_eq!(registered["data"]["registered"], true);
        let unknown = invoke(
            "a2a.message.route",
            serde_json::json!({"handle": handle, "message": {"recipient":"other"}}),
        );
        assert_eq!(unknown["data"]["status"], "unknown_recipient");
        let routed = invoke(
            "a2a.message.route",
            serde_json::json!({"handle": handle, "message": {"recipient":"worker"}}),
        );
        assert_eq!(routed["data"]["status"], "dispatched");
        let history = invoke("a2a.history", serde_json::json!({"handle": handle}));
        assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 1);

        let removed = invoke(
            "a2a.endpoint.unregister",
            serde_json::json!({"handle": handle, "name": "worker"}),
        );
        assert_eq!(removed["data"]["removed"], true);
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));
    }
}

#[cfg(test)]
mod bounded_mailbox_limit_validation_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    fn invoke(args: Value) -> Value {
        serde_json::from_str(&ish_invoke_json("events.mailbox.create", &args.to_string()))
            .expect("FFI returns a JSON envelope")
    }

    #[test]
    fn bounded_mailbox_rejects_invalid_limits_and_preserves_defaults_and_zero() {
        for field in [
            "max_queue_messages",
            "max_queue_bytes",
            "max_message_bytes",
            "max_tenant_backlog_bytes",
        ] {
            for value in [json!(-1), json!("bad"), json!(1.5)] {
                let response = invoke(json!({field: value}));
                assert_eq!(response["ok"], false, "{field} accepted {value}");
                assert_eq!(
                    response["error"],
                    format!("{field} must be a non-negative integer in range")
                );
            }

            let zero = invoke(json!({field: 0}));
            assert_eq!(zero["ok"], true, "{field} rejected zero");
            let handle = zero["data"]["handle"].as_str().unwrap();
            let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
        }

        let omitted = invoke(json!({}));
        assert_eq!(omitted["ok"], true);
        let handle = omitted["data"]["handle"].as_str().unwrap();
        let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
    }
}

#[cfg(test)]
mod otel_exporter_lifecycle_tests {
    use super::{global_registry, ish_invoke_json};
    use serde_json::{json, Value};

    #[test]
    fn exporter_bounds_in_flight_work_and_close_cancels_handle() {
        let created: Value = serde_json::from_str(&ish_invoke_json(
            "otel.exporter.create",
            r#"{"endpoint":"http://127.0.0.1:1/v1/traces"}"#,
        ))
        .expect("create returns an envelope");
        assert_eq!(created["ok"], true);
        let handle = created["data"]["handle"].as_str().unwrap();
        let exporter = global_registry()
            .otel_exporters
            .get(handle)
            .unwrap()
            .clone();
        let (semaphore, cancellation) = {
            let exporter = exporter.lock();
            (exporter.in_flight.clone(), exporter.cancellation.clone())
        };

        let permits = (0..super::handles::MAX_OTEL_EXPORTS_IN_FLIGHT)
            .map(|_| semaphore.clone().try_acquire_owned().unwrap())
            .collect::<Vec<_>>();
        assert!(semaphore.clone().try_acquire_owned().is_err());
        let saturated: Value = serde_json::from_str(&ish_invoke_json(
            "otel.exporter.on_lifecycle",
            &json!({
                "handle": handle,
                "request": {
                    "event": "after_model",
                    "context": {
                        "trace_id": "trace-test", "span_id": "span-test",
                        "entity_type": "model", "entity_name": "fixture-model",
                        "duration_ms": 1.0, "input_payload": "request", "output_payload": "response"
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(saturated["ok"], true);
        assert_eq!(saturated["data"]["recorded"], false);

        let closed: Value = serde_json::from_str(&ish_invoke_json(
            "handle.close",
            &json!({"handle": handle}).to_string(),
        ))
        .unwrap();
        assert_eq!(closed["data"]["closed"], true);
        assert!(cancellation.is_cancelled());
        assert!(!global_registry().otel_exporters.contains_key(handle));
        drop(permits);
    }
}

#[cfg(test)]
mod subagent_task_schema_format_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    #[test]
    fn host_task_prompt_and_unknown_error_are_rust_owned() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "subagent.task.schema",
            &json!({"subagents":{"reviewer":"Reviews code","explorer":"Finds files"},
                "include_description":true,"unknown_name":"missing"})
            .to_string(),
        ))
        .expect("valid response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["description"],
            "Delegate a task to a specialized autonomous subagent ('explorer', 'reviewer'). Provide subagent_name and prompt.");
        assert_eq!(
            response["data"]["unknown_message"],
            "Error: Unknown subagent 'missing'. Available: explorer, reviewer"
        );
    }

    #[test]
    fn host_task_descriptor_flags_and_duplicate_validation_are_rust_owned() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "subagent.task.schema",
            &json!({
                "host_subagents": [
                    {"name":"reviewer", "description":"Reviews code", "return_direct":true},
                    {"name":"explorer", "description":"Finds files", "requires_approval":true}
                ],
                "include_description":true
            })
            .to_string(),
        ))
        .expect("valid response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["tool"]["name"], "task");
        assert_eq!(response["data"]["tool"]["return_direct"], false);
        assert_eq!(response["data"]["tool"]["requires_approval"], true);

        let duplicate: Value = serde_json::from_str(&ish_invoke_json(
            "subagent.task.schema",
            r#"{"host_subagents":[{"name":"reviewer"},{"name":"reviewer"}]}"#,
        ))
        .expect("valid error envelope");
        assert_eq!(duplicate["ok"], false);
        assert!(duplicate["error"]
            .as_str()
            .unwrap()
            .contains("host subagent names must be unique"));

        let blank = ish_invoke_json(
            "subagent.task.schema",
            r#"{"host_subagents":[{"name":"   "}]}"#,
        );
        let blank: Value = serde_json::from_str(&blank).expect("valid error envelope");
        assert_eq!(blank["ok"], false);
        assert!(blank["error"].as_str().unwrap().contains("non-empty name"));
    }
}

#[cfg(test)]
mod webhook_url_validation_tests {
    use super::{ish_invoke_json, normalize_webhook_timeout_seconds};
    use serde_json::{json, Value};

    #[test]
    fn webhook_rejects_invalid_or_non_http_urls_before_acceptance() {
        for url in [
            "not a url",
            "file:///tmp/webhook.json",
            "ftp://example.test/hook",
        ] {
            let result: Value = serde_json::from_str(&ish_invoke_json(
                "server.notify_webhook",
                &json!({"url": url}).to_string(),
            ))
            .expect("operation returns an envelope");
            assert_eq!(result["ok"], false, "URL unexpectedly accepted: {url}");
            assert!(result["error"].as_str().is_some());
        }
    }

    #[test]
    fn webhook_rejects_private_and_mapped_targets_before_acceptance() {
        for url in [
            "http://127.0.0.1:8080/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]:8080/hook",
        ] {
            let request = json!({
                "url": url,
                "snapshot_id": "snapshot-test",
                "reason": "needs approval",
                "action": {"tool":"write_file"}
            });
            let result: Value = serde_json::from_str(&ish_invoke_json(
                "server.notify_webhook",
                &request.to_string(),
            ))
            .expect("operation returns an envelope");
            assert_eq!(result["ok"], false, "private URL accepted: {url}");
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("non-public address"),
                "{url}: {result}"
            );
        }
    }

    #[test]
    fn webhook_private_host_override_is_internal_and_explicit() {
        let request = json!({
            "url": "http://127.0.0.1:1/hook",
            "allow_private_hosts": true,
            "snapshot_id": "snapshot-test",
            "reason": "needs approval",
            "action": {"tool":"write_file"}
        });
        let result: Value = serde_json::from_str(&ish_invoke_json(
            "server.notify_webhook",
            &request.to_string(),
        ))
        .expect("operation returns an envelope");
        assert_eq!(result["ok"], true, "{}", result);
        assert_eq!(result["data"]["accepted"], true);
    }

    #[test]
    fn webhook_redirect_validator_rejects_private_302_location() {
        let source = reqwest::Url::parse("https://example.com/hook").unwrap();
        let result = super::ssrf::validate_redirect(
            &source,
            reqwest::StatusCode::FOUND,
            "http://127.0.0.1:8080/internal",
            false,
        );
        assert!(result.unwrap_err().contains("non-public address"));
    }

    #[test]
    fn webhook_timeout_default_and_bounds_are_rust_owned() {
        assert_eq!(normalize_webhook_timeout_seconds(None).unwrap(), 5.0);
        assert_eq!(normalize_webhook_timeout_seconds(Some(-1.0)).unwrap(), 0.1);
        assert_eq!(normalize_webhook_timeout_seconds(Some(0.05)).unwrap(), 0.1);
        assert_eq!(normalize_webhook_timeout_seconds(Some(30.0)).unwrap(), 30.0);
        assert_eq!(normalize_webhook_timeout_seconds(Some(35.0)).unwrap(), 30.0);
        assert!(normalize_webhook_timeout_seconds(Some(f64::NAN)).is_err());
    }
}

#[cfg(test)]
mod server_timeout_normalization_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    fn normalized(payload: &str) -> Value {
        let envelope: Value =
            serde_json::from_str(&ish_invoke_json("server.validate_bind", payload))
                .expect("valid JSON envelope");
        assert_eq!(envelope["ok"], true, "{envelope}");
        envelope["data"]["request_timeout_seconds"].clone()
    }

    #[test]
    fn request_timeout_default_and_lower_bound_are_rust_owned() {
        assert_eq!(normalized(r#"{}"#), 15.0);
        assert_eq!(normalized(r#"{"request_timeout_seconds":-5.0}"#), 0.1);
        assert_eq!(normalized(r#"{"request_timeout_seconds":0.05}"#), 0.1);
        assert_eq!(normalized(r#"{"request_timeout_seconds":1.25}"#), 1.25);
    }

    #[test]
    fn request_timeout_rejects_non_finite_values() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "server.validate_bind",
            r#"{"request_timeout_seconds":"NaN"}"#,
        ))
        .expect("valid JSON envelope");
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("finite number"));
    }
}

#[cfg(test)]
mod model_provider_alias_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    #[test]
    fn legacy_max_tokens_alias_is_normalized_by_rust() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "model.provider.normalize",
            r#"{"provider":"openai_chat","model":"gpt-test","max_tokens":123}"#,
        ))
        .unwrap();
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["data"]["max_output_tokens"], 123);
        assert!(response["data"].get("max_tokens").is_none());
    }

    #[test]
    fn conflicting_token_limit_aliases_are_rejected_by_rust() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "model.provider.normalize",
            r#"{"provider":"openai_chat","max_tokens":100,"max_output_tokens":200}"#,
        ))
        .unwrap();
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .starts_with("TypeError:"));
    }
}

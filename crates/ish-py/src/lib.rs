#![allow(clippy::useless_conversion)]
#![allow(clippy::too_many_arguments)]

use async_trait::async_trait;
use context_bindings::*;
use data_plane_bindings::*;
use interceptor_bindings::*;
use mcp_bindings::*;
use memory_bindings::*;
use otel_bindings::*;
use sandbox_bindings::*;
use search_bindings::*;
use skill_bindings::*;
use transcript_bindings::*;
use workflow_bindings::*;
mod context_bindings;
mod data_plane_bindings;
mod eval_bindings;
mod interceptor_bindings;
mod mcp_bindings;
mod memory_bindings;
mod model_bindings;
mod otel_bindings;
mod permission_bindings;
mod persistence_bindings;
mod runner_bindings;
mod sandbox_bindings;
mod schema_bindings;
mod search_bindings;
mod skill_bindings;
mod tool_adapter_bindings;
mod transcript_bindings;
mod workflow_bindings;
pub use context_bindings::*;
pub use data_plane_bindings::*;
pub use eval_bindings::*;
pub use interceptor_bindings::*;
pub use memory_bindings::*;
use model_bindings::PyModelObserver;
pub use model_bindings::{PyModelAdapter, PyProviderModel};
pub use otel_bindings::*;
pub use permission_bindings::*;
pub use persistence_bindings::{
    workflow_graph_run_py, workflow_sequence_run_py, PySqliteWalLogger,
};
use pyo3::prelude::*;
use pyo3::types::{
    PyAny, PyByteArray, PyBytes, PyCFunction, PyDict, PyFloat, PyList, PyModule, PyTuple,
};
use pythonize::{depythonize, pythonize};
pub(crate) use runner_bindings::PyNativeRegisterScopes;
use runner_bindings::{extract_structured_json_py, prepare_runner_trace_context_py};
pub use runner_bindings::{PyCancellationToken, PyNativeRunner};
pub use sandbox_bindings::*;
pub use search_bindings::*;
pub use skill_bindings::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use tokio_util::sync::CancellationToken;
pub(crate) use tool_adapter_bindings::{
    capture_running_python_loop, copy_python_callback_context, PyToolAdapter,
};
pub use transcript_bindings::*;

use ish_core::barrier::ArtifactBarrierConfig;
use ish_core::events::encode_mailbox_payload;
use ish_core::events::EventBus as CoreEventBus;
use ish_core::interceptors::TraceContext;
use ish_core::models::ProviderModel as CoreProviderModel;
use ish_core::protocols::{
    context_check_storage_path_optional, context_create_storage_dir, context_read_file,
    context_write_file, offload_large_output, validate_http_request, validate_http_server_bind,
    A2AMessageLog as CoreA2AMessageLog, AcpSessionManager as CoreAcpSessionManager,
    AsyncJobStore as CoreAsyncJobStore,
};
use ish_core::runner::{
    assemble_system_prompt, CoreRunner, ModelBackend, PlanState as CorePlanState,
    RunnerCheckpointOptions as CoreRunnerCheckpointOptions, RunnerConfig, ToolBackend,
    ToolCallError, ToolHandleResolutionMode,
};
use ish_core::types::{
    ChatMessage as CoreChatMessage, CostRateProvenance, ModelResponse, ToolCall as CoreToolCall,
};

static WORKFLOW_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
static ACTIVE_RUN_CANCELLATIONS: OnceLock<Mutex<HashMap<ThreadId, CancellationToken>>> =
    OnceLock::new();

pub(crate) fn register_active_run_cancellation(token: CancellationToken) {
    if let Ok(mut active) = ACTIVE_RUN_CANCELLATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        active.insert(std::thread::current().id(), token);
    }
}

pub(crate) fn unregister_active_run_cancellation() {
    if let Ok(mut active) = ACTIVE_RUN_CANCELLATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        active.remove(&std::thread::current().id());
    }
}

pub(crate) fn active_run_cancelled_on_current_thread() -> bool {
    ACTIVE_RUN_CANCELLATIONS
        .get()
        .and_then(|active| active.lock().ok())
        .and_then(|active| active.get(&std::thread::current().id()).cloned())
        .is_some_and(|token| token.is_cancelled())
}

fn workflow_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    match WORKFLOW_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
    }) {
        Ok(runtime) => Ok(runtime),
        Err(error) => Err(error.clone()),
    }
}

fn ensure_not_running_asyncio_loop(py: Python<'_>, api: &str) -> PyResult<()> {
    let asyncio = py.import("asyncio")?;
    if let Ok(event_loop) = asyncio.call_method0("get_running_loop") {
        if event_loop
            .call_method0("is_running")
            .and_then(|value| value.extract::<bool>())
            .unwrap_or(false)
        {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "{api} is synchronous and cannot be called on a running asyncio event-loop thread; use `await asyncio.to_thread({api}, ...)` or the async Agent API"
            )));
        }
    }
    Ok(())
}

#[pyfunction]
fn model_supports_temperature_py(model: &str) -> bool {
    ish_core::models::model_supports_temperature(model)
}

#[pyfunction(signature = (model, base_url=None, provider=None))]
fn resolve_model_provider_py(
    model: &str,
    base_url: Option<&str>,
    provider: Option<&str>,
) -> PyResult<String> {
    let configured_base_url = base_url.map(str::to_owned).or_else(|| {
        std::env::var("OPENAI_BASE_URL")
            .ok()
            .filter(|value| !value.is_empty())
    });
    ish_core::models::config::resolve_provider(provider, model, configured_base_url.as_deref())
        .map(str::to_owned)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
fn approved_action_index_py(
    tool_name: &str,
    arguments_json: &str,
    approved_actions_json: &str,
) -> PyResult<Option<usize>> {
    let arguments: serde_json::Value = serde_json::from_str(arguments_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let actions: Vec<serde_json::Value> = serde_json::from_str(approved_actions_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    Ok(ish_core::approvals::approved_action_index(
        &actions, tool_name, &arguments,
    ))
}

#[pyfunction]
fn validate_approved_actions_py(approved_actions_json: &str) -> PyResult<()> {
    let actions: Vec<serde_json::Value> = serde_json::from_str(approved_actions_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    ish_data_plane::approvals::validate_approved_actions(&actions)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
fn validate_tool_names_py(names_json: &str) -> PyResult<()> {
    let names: Vec<String> = serde_json::from_str(names_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let tools = names
        .into_iter()
        .map(|name| serde_json::json!({"name": name}))
        .collect::<Vec<_>>();
    ish_core::ffi::validate_unique_tool_names(&tools)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
fn normalize_tool_execution_metadata_py(metadata_json: &str) -> PyResult<String> {
    let descriptor: serde_json::Value = serde_json::from_str(metadata_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let normalized = ish_data_plane::tool_backend::normalize_tool_execution_metadata(&descriptor)
        .map_err(pyo3::exceptions::PyTypeError::new_err)?;
    serde_json::to_string(&serde_json::json!({
        "read_only": normalized.read_only,
        "mutates": normalized.mutates,
        "parallel_safe": normalized.parallel_safe,
    }))
    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (checkpoint_run_id=None, resume_checkpoint=false, execution_fingerprint=None))]
fn validate_runner_checkpoint_controls_py(
    checkpoint_run_id: Option<&str>,
    resume_checkpoint: bool,
    execution_fingerprint: Option<&str>,
) -> PyResult<()> {
    ish_core::ffi::validate_runner_checkpoint_controls(
        checkpoint_run_id,
        resume_checkpoint,
        execution_fingerprint,
    )
    .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
fn validate_runner_execution_options_py(
    worker_id: &Bound<'_, PyAny>,
    timeout_seconds: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let worker_id = depythonize::<serde_json::Value>(worker_id).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err("worker_id must be an integer or None")
    })?;
    let timeout_seconds = if timeout_seconds.is_none() {
        None
    } else if timeout_seconds.is_instance_of::<pyo3::types::PyBool>() {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "timeout must be a positive finite number",
        ));
    } else {
        Some(timeout_seconds.extract::<f64>().map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("timeout must be a positive finite number")
        })?)
    };
    ish_core::ffi::validate_runner_execution_options(&worker_id, timeout_seconds)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
fn runner_worker_id_py(worker_id: &Bound<'_, PyAny>) -> PyResult<Option<i64>> {
    let worker_id = depythonize::<serde_json::Value>(worker_id).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err("worker_id must be an integer or None")
    })?;
    ish_core::ffi::validate_runner_execution_options(&worker_id, None)
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    Ok(worker_id.as_i64())
}

#[pyfunction]
pub fn accepts_secret_path_py(paths_json: &str, schema_json: &str, path: &str) -> PyResult<bool> {
    let paths: Vec<String> = serde_json::from_str(paths_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let schema: serde_json::Value = serde_json::from_str(schema_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    Ok(ish_core::runner::accepts_secret_at_path(
        &paths,
        Some(&schema),
        path,
    ))
}

// 1. NativeEventBus
type EventReceiver = Arc<Mutex<tokio::sync::broadcast::Receiver<String>>>;
type EventSubscription = (u64, EventReceiver);
type EventSubscriptions = Arc<Mutex<HashMap<String, EventSubscription>>>;

#[pyclass(name = "NativeEventBus")]
#[derive(Clone)]
pub struct PyEventBus {
    inner: Arc<CoreEventBus>,
    subscriptions: EventSubscriptions,
}

#[pymethods]
impl PyEventBus {
    #[new]
    #[pyo3(signature = (topic_grammar=None))]
    pub fn new(topic_grammar: Option<&str>) -> Self {
        let grammar = match topic_grammar.map(str::to_ascii_lowercase).as_deref() {
            Some("mqtt") => ish_core::events::TopicGrammar::Mqtt,
            Some(_) => ish_core::events::TopicGrammar::Fnmatch,
            None => ish_core::events::TopicGrammar::default(),
        };
        Self {
            inner: Arc::new(CoreEventBus::with_grammar(grammar)),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[pyo3(signature = (pattern=None))]
    pub fn subscribe(&self, pattern: Option<&str>) -> PyResult<String> {
        let (receiver, id) = self.inner.subscribe_with_id(
            pattern.unwrap_or(ish_core::events::DEFAULT_EVENT_SUBSCRIPTION_PATTERN),
        );
        let subscription = id.to_string();
        self.subscriptions
            .lock()
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?
            .insert(subscription.clone(), (id, Arc::new(Mutex::new(receiver))));
        Ok(subscription)
    }

    #[pyo3(signature = (subscription, limit=None))]
    pub fn poll(&self, subscription: &str, limit: Option<usize>) -> PyResult<String> {
        let receiver = self
            .subscriptions
            .lock()
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?
            .get(subscription)
            .map(|(_, receiver)| Arc::clone(receiver))
            .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("Invalid event subscription"))?;
        let mut receiver = receiver
            .lock()
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
        let mut messages = Vec::new();
        let mut lagged = 0_u64;
        for _ in 0..limit
            .unwrap_or(ish_core::events::DEFAULT_EVENT_POLL_LIMIT)
            .clamp(1, 1000)
        {
            match receiver.try_recv() {
                Ok(payload) => messages.push(payload),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(count)) => {
                    lagged = lagged.saturating_add(count);
                }
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            }
        }
        serde_json::to_string(&serde_json::json!({"messages": messages, "lagged": lagged}))
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn unsubscribe(&self, subscription: &str) -> PyResult<bool> {
        let removed = self
            .subscriptions
            .lock()
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?
            .remove(subscription);
        Ok(removed.is_some_and(|(id, _)| self.inner.unsubscribe(id)))
    }

    pub fn publish(&self, topic: &str, payload: &str) -> usize {
        self.inner.publish(topic, payload)
    }

    #[pyo3(signature = (topic, source, payload))]
    pub fn publish_event(
        &self,
        topic: &str,
        source: Option<&str>,
        payload: &str,
    ) -> PyResult<String> {
        let (event, _) = self.inner.publish_event(
            topic,
            source.unwrap_or(ish_core::events::DEFAULT_EVENT_SOURCE),
            payload,
        );
        serde_json::to_string(&event)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn history_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.history())
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (agent, since_timestamp=None, unread_only=None))]
    pub fn inbox_json(
        &self,
        agent: &str,
        since_timestamp: Option<f64>,
        unread_only: Option<bool>,
    ) -> PyResult<String> {
        let events = if let Some(timestamp) = since_timestamp {
            self.inner.inbox_since(agent, timestamp)
        } else {
            self.inner.poll_inbox(
                agent,
                unread_only.unwrap_or(ish_core::events::DEFAULT_INBOX_UNREAD_ONLY),
            )
        };
        serde_json::to_string(&events)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn clear_history(&self) {
        self.inner.clear_history();
    }

    pub fn publish_batch(&self, events: Vec<(String, String)>) -> usize {
        let refs: Vec<(&str, &str)> = events
            .iter()
            .map(|(t, p)| (t.as_str(), p.as_str()))
            .collect();
        self.inner.publish_batch(&refs)
    }

    #[pyo3(signature = (events, source))]
    pub fn publish_batch_events(
        &self,
        events: Vec<(String, String)>,
        source: Option<&str>,
    ) -> PyResult<String> {
        let refs: Vec<(&str, &str)> = events
            .iter()
            .map(|(topic, payload)| (topic.as_str(), payload.as_str()))
            .collect();
        let (published, delivered) = self.inner.publish_batch_with_source(
            &refs,
            source.unwrap_or(ish_core::events::DEFAULT_EVENT_SOURCE),
        );
        serde_json::to_string(&serde_json::json!({"events": published, "delivered": delivered}))
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn grammar(&self) -> String {
        match self.inner.grammar() {
            ish_core::events::TopicGrammar::Fnmatch => "fnmatch".to_string(),
            ish_core::events::TopicGrammar::Mqtt => "mqtt".to_string(),
        }
    }

    #[pyo3(signature = (topic, pattern=None))]
    pub fn matches_topic(&self, topic: &str, pattern: Option<&str>) -> bool {
        ish_core::events::topic_matches(
            topic,
            pattern.unwrap_or(ish_core::events::DEFAULT_EVENT_SUBSCRIPTION_PATTERN),
            self.inner.grammar(),
        )
    }
}

// 9. NativeRunner
fn block_on_sync<F: std::future::Future>(fut: F) -> Result<F::Output, String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return match handle.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => {
                Ok(tokio::task::block_in_place(|| handle.block_on(fut)))
            }
            tokio::runtime::RuntimeFlavor::CurrentThread => {
                Err("synchronous Python APIs cannot block a current-thread Tokio runtime; use the async API".to_string())
            }
            _ => Err("unsupported Tokio runtime flavor for synchronous Python API".to_string()),
        };
    }
    Ok(workflow_runtime()?.block_on(fut))
}

#[cfg(test)]
mod runtime_bridge_tests {
    use super::{block_on_sync, workflow_runtime};

    #[test]
    fn synchronous_calls_reuse_the_shared_runtime() {
        let first = workflow_runtime().expect("runtime initializes") as *const _;
        let second = workflow_runtime().expect("runtime remains available") as *const _;
        assert_eq!(first, second);
        assert_eq!(block_on_sync(async { 17 }).unwrap(), 17);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_bridge_handles_a_multi_thread_runtime_context() {
        assert_eq!(block_on_sync(async { 29 }).unwrap(), 29);
    }

    #[tokio::test]
    async fn synchronous_bridge_rejects_current_thread_runtime_context() {
        let error = block_on_sync(async { 31 }).expect_err("blocking current-thread runtime");
        assert!(error.contains("use the async API"));
    }
}

#[cfg(test)]
mod python_tool_dispatch_tests {
    use super::tool_adapter_bindings::invoke_python_tool_blocking;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_python_callback_does_not_stall_tokio_executor() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let callback_done = Arc::new(AtomicBool::new(false));
        let callback_done_in_worker = Arc::clone(&callback_done);
        let invocation = invoke_python_tool_blocking(move || {
            started_tx
                .send(())
                .map_err(|_| "could not notify test".to_string())?;
            std::thread::sleep(Duration::from_millis(80));
            callback_done_in_worker.store(true, Ordering::Release);
            Ok("complete".to_string())
        });

        let callback_done_in_observer = Arc::clone(&callback_done);
        let observer = async move {
            started_rx.await.expect("callback should signal start");
            tokio::time::sleep(Duration::from_millis(5)).await;
            !callback_done_in_observer.load(Ordering::Acquire)
        };

        let (result, responsive) = tokio::join!(invocation, observer);
        assert_eq!(result.unwrap(), "complete");
        assert!(
            responsive,
            "Tokio timer should run before callback completion"
        );
    }
}

// 15. NativePlan & Prompt Assembly
#[pyclass(name = "NativePlan")]
#[derive(Clone)]
pub struct PyPlan {
    inner: CorePlanState,
}

#[pymethods]
impl PyPlan {
    #[new]
    pub fn new() -> Self {
        Self {
            inner: CorePlanState::new(),
        }
    }

    pub fn update_steps(&self, steps: Vec<(String, String, String, Option<String>)>) {
        self.inner.update_steps(steps);
    }

    pub fn update_steps_json(&self, steps_json: &str) -> PyResult<()> {
        let steps: Vec<serde_json::Value> = serde_json::from_str(steps_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.inner.update_steps_from_values(&steps);
        Ok(())
    }

    pub fn steps_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.steps())
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn to_markdown(&self) -> String {
        self.inner.to_markdown()
    }

    pub fn update_tool_parameters_schema_json(&self) -> String {
        ish_core::update_plan_tool_parameters_schema().to_string()
    }
}

impl Default for PyPlan {
    fn default() -> Self {
        Self::new()
    }
}

#[pyfunction]
#[pyo3(signature = (base_instructions, subagents, context_projections, context_block=None))]
pub fn assemble_system_prompt_py(
    base_instructions: &str,
    subagents: Vec<(String, String)>,
    context_projections: Vec<(String, String)>,
    context_block: Option<&str>,
) -> String {
    assemble_system_prompt(
        base_instructions,
        &subagents,
        &context_projections,
        context_block,
    )
}

#[pyfunction]
pub fn subagent_task_tool_schema_py(subagents_json: &str) -> PyResult<String> {
    let subagents: Vec<(String, String)> = serde_json::from_str(subagents_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    Ok(ish_core::subagents::task_tool_parameters_schema(&subagents).to_string())
}

#[pyfunction]
pub fn normalize_subagent_task_arguments_py(arguments_json: &str) -> PyResult<String> {
    let arguments: serde_json::Value = serde_json::from_str(arguments_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let normalized = ish_core::subagents::normalize_task_arguments(&arguments)
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    serde_json::to_string(&normalized)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyclass(name = "NativeAcpSessionManager")]
#[derive(Clone)]
pub struct PyAcpSessionManager {
    inner: CoreAcpSessionManager,
}

#[pyclass(name = "NativeA2AMessageLog")]
#[derive(Clone)]
pub struct PyA2AMessageLog {
    inner: CoreA2AMessageLog,
}

#[pyclass(name = "NativeAsyncJobStore")]
#[derive(Clone)]
pub struct PyAsyncJobStore {
    inner: CoreAsyncJobStore,
}

#[pymethods]
impl PyAsyncJobStore {
    #[new]
    #[pyo3(signature = (db_path=None))]
    pub fn new(db_path: Option<String>) -> PyResult<Self> {
        let inner = match db_path {
            Some(path) => CoreAsyncJobStore::open_sqlite(path)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
            None => CoreAsyncJobStore::new(),
        };
        Ok(Self { inner })
    }
    pub fn create_json(&self, subagent_name: &str, prompt: &str) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .create(subagent_name, prompt)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn get_json(&self, job_id: &str) -> PyResult<Option<String>> {
        self.inner
            .get(job_id)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?
            .map(|job| {
                serde_json::to_string(&job)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
            .transpose()
    }
    pub fn list_json(&self) -> PyResult<String> {
        serde_json::to_string(
            &self
                .inner
                .list()
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }
    pub fn update_prompt_json(&self, job_id: &str, message: &str) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .update_prompt(job_id, message)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn complete_json(&self, job_id: &str, result: &str) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .complete(job_id, result)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn fail_json(&self, job_id: &str, error: &str) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .fail(job_id, error)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn cancel_json(&self, job_id: &str) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .cancel(job_id)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn _record_callback_result_json(
        &self,
        job_id: &str,
        result: &str,
        error: Option<String>,
        cancelled: bool,
    ) -> PyResult<String> {
        let (updated, job) = self
            .inner
            .record_callback_result(job_id, result, error.as_deref(), cancelled)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let status = job
            .as_ref()
            .and_then(|value| value.get("status"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("not_found");
        serde_json::to_string(&serde_json::json!({"updated":updated,"status":status,"job":job}))
            .map_err(|value| pyo3::exceptions::PyValueError::new_err(value.to_string()))
    }
    pub fn reconcile_json(&self, job_id: &str, outcome: &str, detail: &str) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .reconcile(job_id, outcome, detail)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    #[pyo3(signature = (worker_id, lease_seconds=None))]
    pub fn claim_next_json(
        &self,
        worker_id: &str,
        lease_seconds: Option<f64>,
    ) -> PyResult<Option<String>> {
        self.inner
            .claim_next(
                worker_id,
                lease_seconds.unwrap_or(ish_data_plane::DEFAULT_LEASE_SECONDS),
            )
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?
            .map(serialize_async_job)
            .transpose()
    }
    pub fn renew_claim_json(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        lease_seconds: Option<f64>,
    ) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .renew_claim(
                    job_id,
                    worker_id,
                    claim_token,
                    lease_seconds.unwrap_or(ish_data_plane::DEFAULT_LEASE_SECONDS),
                )
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn release_claim(&self, job_id: &str, worker_id: &str, claim_token: &str) -> PyResult<()> {
        self.inner
            .release_claim(job_id, worker_id, claim_token)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }
    pub fn complete_claimed_json(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        result: &str,
    ) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .complete_claimed(job_id, worker_id, claim_token, result)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn fail_claimed_json(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        error: &str,
    ) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .fail_claimed(job_id, worker_id, claim_token, error)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn cancel_claimed_json(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
    ) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .cancel_claimed(job_id, worker_id, claim_token)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
    pub fn update_prompt_claimed_json(
        &self,
        job_id: &str,
        worker_id: &str,
        claim_token: &str,
        message: &str,
    ) -> PyResult<String> {
        serialize_async_job(
            self.inner
                .update_prompt_claimed(job_id, worker_id, claim_token, message)
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?,
        )
    }
}

fn serialize_async_job(job: serde_json::Value) -> PyResult<String> {
    serde_json::to_string(&job)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pymethods]
impl PyA2AMessageLog {
    #[new]
    #[pyo3(signature = (max_messages=None, max_bytes=None))]
    pub fn new(max_messages: Option<usize>, max_bytes: Option<usize>) -> Self {
        let inner = match (max_messages, max_bytes) {
            (None, None) => CoreA2AMessageLog::new(),
            (max_messages, max_bytes) => CoreA2AMessageLog::with_limits(
                max_messages.unwrap_or(ish_core::protocols::DEFAULT_A2A_MESSAGE_LOG_CAPACITY),
                max_bytes.unwrap_or(ish_core::protocols::DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES),
            ),
        };
        Self { inner }
    }

    #[pyo3(signature = (sender, recipient, action, payload_json, correlation_id=None))]
    pub fn create_message_json(
        &self,
        sender: &str,
        recipient: &str,
        action: &str,
        payload_json: &str,
        correlation_id: Option<&str>,
    ) -> PyResult<String> {
        let payload = serde_json::from_str(payload_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        serde_json::to_string(&self.inner.create_message(
            sender,
            recipient,
            action,
            payload,
            correlation_id,
        ))
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn append_json(&self, message_json: &str) -> PyResult<()> {
        let message = serde_json::from_str(message_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.inner.append(message);
        Ok(())
    }

    pub fn try_append_json(&self, message_json: &str) -> PyResult<bool> {
        let message = serde_json::from_str(message_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        Ok(self.inner.try_append(message))
    }

    #[pyo3(signature = (correlation_id=None, limit=None))]
    pub fn history_json(
        &self,
        correlation_id: Option<&str>,
        limit: Option<usize>,
    ) -> PyResult<String> {
        let history = match limit {
            Some(limit) => self.inner.history_limited(correlation_id, limit),
            None => self.inner.history(correlation_id),
        };
        serde_json::to_string(&history)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn retained_bytes(&self) -> usize {
        self.inner.retained_bytes()
    }

    pub fn max_messages(&self) -> usize {
        self.inner.max_messages()
    }

    pub fn max_bytes(&self) -> usize {
        self.inner.max_bytes()
    }

    pub fn clear(&self) {
        self.inner.clear();
    }
}

impl Default for PyA2AMessageLog {
    fn default() -> Self {
        Self::new(None, None)
    }
}

#[pymethods]
impl PyAcpSessionManager {
    #[new]
    pub fn new() -> Self {
        Self {
            inner: CoreAcpSessionManager::new(),
        }
    }

    pub fn handle_rpc(&self, line: &str) -> (bool, String, Option<String>, String) {
        self.inner.handle_rpc(line)
    }

    pub fn get_session_status(&self, sid: &str) -> Option<String> {
        self.inner.get_session_status(sid)
    }
}

impl Default for PyAcpSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[pyfunction]
pub fn generate_id_py(prefix: &str, hex_chars: usize) -> String {
    ish_core::protocols::new_id(prefix, hex_chars)
}

#[pyfunction]
pub fn offload_large_output_py(
    output: &str,
    max_bytes: usize,
    offload_dir: &str,
    entity_name: &str,
    span_id: &str,
    preview_chars: usize,
) -> Option<String> {
    offload_large_output(
        output,
        max_bytes,
        offload_dir,
        entity_name,
        span_id,
        preview_chars,
    )
}

#[pyfunction]
pub fn context_check_storage_path_py(
    storage_dir: Option<&str>,
    filename: &str,
) -> PyResult<String> {
    context_check_storage_path_optional(storage_dir, filename)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(pyo3::exceptions::PyPermissionError::new_err)
}

#[pyfunction]
pub fn context_create_storage_dir_py(storage_dir: &str) -> PyResult<String> {
    context_create_storage_dir(storage_dir)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(pyo3::exceptions::PyIOError::new_err)
}

#[pyfunction]
pub fn context_write_file_py(storage_dir: &str, filename: &str, content: &str) -> PyResult<String> {
    context_write_file(storage_dir, filename, content)
        .map_err(pyo3::exceptions::PyPermissionError::new_err)
}

#[pyfunction]
pub fn context_read_file_py(storage_dir: &str, filename: &str) -> PyResult<String> {
    context_read_file(storage_dir, filename).map_err(|error| {
        if error.contains("not found") {
            pyo3::exceptions::PyFileNotFoundError::new_err(error)
        } else {
            pyo3::exceptions::PyIOError::new_err(error)
        }
    })
}

#[pyfunction]
pub fn validate_http_server_bind_py(host: &str, has_auth_token: bool) -> PyResult<()> {
    validate_http_server_bind(host, has_auth_token)
        .map_err(pyo3::exceptions::PyPermissionError::new_err)
}

#[pyfunction]
#[pyo3(signature = (authorization, content_length, max_body_bytes, auth_token=None))]
pub fn validate_http_request_py(
    authorization: &str,
    content_length: i64,
    max_body_bytes: usize,
    auth_token: Option<&str>,
) -> (bool, u16, String) {
    match validate_http_request(authorization, auth_token, content_length, max_body_bytes) {
        Ok(()) => (true, 200, String::new()),
        Err((status, error)) => (false, status, error),
    }
}

#[pyfunction]
pub fn ish_invoke_json_py(op: &str, payload_json: &str) -> String {
    ish_core::ffi::ish_invoke_json(op, payload_json)
}

#[pyfunction]
pub fn validate_agent_config_options_py(options_json: &str) -> PyResult<()> {
    let options: serde_json::Value = serde_json::from_str(options_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    ish_core::ffi::validate_shared_agent_options(&options)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
#[pyo3(signature = (payload_bytes=0))]
pub fn get_crypto_backend_info_py<'py>(
    py: Python<'py>,
    payload_bytes: usize,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("hash_algorithm", "SHA-256")?;
    dict.set_item("backend", ish_core::crypto::active_backend_name())?;
    let features = PyList::new(py, ish_core::crypto::detect_cpu_features())?;
    dict.set_item("cpu_features", features)?;
    dict.set_item("payload_bytes", payload_bytes)?;
    Ok(dict)
}

#[pyfunction]
#[pyo3(signature = (data, forced_backend=None))]
pub fn hash_sha256_py<'py>(
    py: Python<'py>,
    data: &[u8],
    forced_backend: Option<&str>,
) -> PyResult<(String, Bound<'py, PyDict>)> {
    let (digest, info) = ish_core::crypto::hash_sha256_with_backend(data, forced_backend);
    let dict = PyDict::new(py);
    dict.set_item("hash_algorithm", info.hash_algorithm)?;
    dict.set_item("backend", info.backend)?;
    let features = PyList::new(py, &info.cpu_features)?;
    dict.set_item("cpu_features", features)?;
    dict.set_item("payload_bytes", info.payload_bytes)?;
    Ok((digest, dict))
}

#[pyclass(name = "NativeBoundedMailbox")]
pub struct PyBoundedMailbox {
    inner: ish_core::BoundedMailbox,
}

#[pyclass(name = "NativeDurableMailbox")]
pub struct PyDurableMailbox {
    inner: ish_core::SqliteMailbox,
    max_tenant_backlog_bytes: usize,
}

fn encode_python_mailbox_payload(payload: &Bound<'_, PyAny>, label: &str) -> PyResult<String> {
    fn validate(value: &Bound<'_, PyAny>, label: &str) -> PyResult<()> {
        let invalid = || {
            pyo3::exceptions::PyValueError::new_err(format!(
                "{label} payloads must be strings or finite JSON values"
            ))
        };
        if value.is_instance_of::<PyBytes>() || value.is_instance_of::<PyByteArray>() {
            return Err(invalid());
        }
        if value.is_instance_of::<PyFloat>() {
            let number = value.extract::<f64>()?;
            if !number.is_finite() {
                return Err(invalid());
            }
        }
        if let Ok(items) = value.cast::<PyDict>() {
            for (_, child) in items.iter() {
                validate(&child, label)?;
            }
        } else if let Ok(items) = value.cast::<PyList>() {
            for child in items.iter() {
                validate(&child, label)?;
            }
        } else if let Ok(items) = value.cast::<PyTuple>() {
            for child in items.iter() {
                validate(&child, label)?;
            }
        }
        Ok(())
    }
    validate(payload, label)?;
    let value = depythonize::<serde_json::Value>(payload).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "{label} payloads must be strings or finite JSON values: {error}"
        ))
    })?;
    Ok(encode_mailbox_payload(&value))
}

fn parse_python_mailbox_limit(
    value: Option<&Bound<'_, PyAny>>,
    field: &str,
    default: usize,
) -> PyResult<usize> {
    let parsed = value
        .map(|value| depythonize::<serde_json::Value>(value))
        .transpose()
        .map_err(|_| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "{field} must be a non-negative integer in range"
            ))
        })?;
    ish_core::storage::mailbox::parse_flow_control_limit(field, parsed.as_ref(), default)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pymethods]
impl PyDurableMailbox {
    #[new]
    #[pyo3(signature = (path, max_messages=None, max_bytes=None, max_msg_bytes=None, max_tenant_backlog_bytes=None, tenant_id=None))]
    pub fn new(
        py: Python<'_>,
        path: &str,
        max_messages: Option<&Bound<'_, PyAny>>,
        max_bytes: Option<&Bound<'_, PyAny>>,
        max_msg_bytes: Option<&Bound<'_, PyAny>>,
        max_tenant_backlog_bytes: Option<&Bound<'_, PyAny>>,
        tenant_id: Option<&str>,
    ) -> PyResult<Self> {
        let defaults = ish_core::FlowControlQuota::default();
        let quota = ish_core::FlowControlQuota {
            max_queue_messages: parse_python_mailbox_limit(
                max_messages,
                "max_queue_messages",
                defaults.max_queue_messages,
            )?,
            max_queue_bytes: parse_python_mailbox_limit(
                max_bytes,
                "max_queue_bytes",
                defaults.max_queue_bytes,
            )?,
            max_message_bytes: parse_python_mailbox_limit(
                max_msg_bytes,
                "max_message_bytes",
                defaults.max_message_bytes,
            )?,
            max_tenant_backlog_bytes: parse_python_mailbox_limit(
                max_tenant_backlog_bytes,
                "max_tenant_backlog_bytes",
                defaults.max_tenant_backlog_bytes,
            )?,
        };
        let max_tenant_backlog_bytes = quota.max_tenant_backlog_bytes;
        let path = path.to_owned();
        let tenant_id = tenant_id.map(str::to_owned);
        let inner = py
            .detach(move || match tenant_id {
                Some(tenant_id) => ish_core::SqliteMailbox::open_for_tenant(path, quota, tenant_id),
                None => ish_core::SqliteMailbox::open(path, quota),
            })
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        Ok(Self {
            inner,
            max_tenant_backlog_bytes,
        })
    }

    #[getter]
    pub fn max_tenant_backlog_bytes(&self) -> usize {
        self.max_tenant_backlog_bytes
    }

    pub fn send(&self, py: Python<'_>, topic: &str, payload: &Bound<'_, PyAny>) -> PyResult<u64> {
        let topic = topic.to_owned();
        let payload = encode_python_mailbox_payload(payload, "Durable mailbox")?;
        py.detach(|| self.inner.send(&topic, &payload))
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn pop<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        let msg = py
            .detach(|| self.inner.pop())
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        if let Some(msg) = msg {
            let dict = PyDict::new(py);
            dict.set_item("seq", msg.seq)?;
            dict.set_item("class", "DurableMailboxMessages")?;
            dict.set_item("topic", msg.topic)?;
            dict.set_item("payload", msg.payload)?;
            dict.set_item("size_bytes", msg.size_bytes)?;
            dict.set_item("timestamp", msg.timestamp)?;
            Ok(Some(dict))
        } else {
            Ok(None)
        }
    }

    #[pyo3(signature = (lease_seconds=None))]
    pub fn claim<'py>(
        &self,
        py: Python<'py>,
        lease_seconds: Option<f64>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let claim = py
            .detach(|| {
                self.inner
                    .claim(lease_seconds.unwrap_or(ish_data_plane::DEFAULT_LEASE_SECONDS))
            })
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let Some(claim) = claim else {
            return Ok(None);
        };
        let dict = PyDict::new(py);
        let message = PyDict::new(py);
        message.set_item("seq", claim.message.seq)?;
        message.set_item("class", "DurableMailboxMessages")?;
        message.set_item("topic", claim.message.topic)?;
        message.set_item("payload", claim.message.payload)?;
        message.set_item("size_bytes", claim.message.size_bytes)?;
        message.set_item("timestamp", claim.message.timestamp)?;
        dict.set_item("message", message)?;
        dict.set_item("lease_token", claim.lease_token)?;
        dict.set_item("lease_until", claim.lease_until)?;
        Ok(Some(dict))
    }

    pub fn ack(&self, py: Python<'_>, seq: u64, lease_token: &str) -> PyResult<bool> {
        let lease_token = lease_token.to_owned();
        py.detach(|| self.inner.ack(seq, &lease_token))
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn len(&self, py: Python<'_>) -> PyResult<usize> {
        py.detach(|| self.inner.len())
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn is_empty(&self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.inner.is_empty())
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn current_bytes(&self, py: Python<'_>) -> PyResult<usize> {
        py.detach(|| self.inner.current_bytes())
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn stats(&self, py: Python<'_>) -> PyResult<(usize, usize)> {
        py.detach(|| self.inner.stats())
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }
}

#[pymethods]
impl PyBoundedMailbox {
    #[new]
    #[pyo3(signature = (max_messages=None, max_bytes=None, max_msg_bytes=None, policy=None, max_tenant_backlog_bytes=None, tenant_id=None))]
    pub fn new(
        max_messages: Option<&Bound<'_, PyAny>>,
        max_bytes: Option<&Bound<'_, PyAny>>,
        max_msg_bytes: Option<&Bound<'_, PyAny>>,
        policy: Option<&str>,
        max_tenant_backlog_bytes: Option<&Bound<'_, PyAny>>,
        tenant_id: Option<&str>,
    ) -> PyResult<Self> {
        let defaults = ish_core::FlowControlQuota::default();
        let quota = ish_core::FlowControlQuota {
            max_queue_messages: parse_python_mailbox_limit(
                max_messages,
                "max_queue_messages",
                defaults.max_queue_messages,
            )?,
            max_queue_bytes: parse_python_mailbox_limit(
                max_bytes,
                "max_queue_bytes",
                defaults.max_queue_bytes,
            )?,
            max_message_bytes: parse_python_mailbox_limit(
                max_msg_bytes,
                "max_message_bytes",
                defaults.max_message_bytes,
            )?,
            max_tenant_backlog_bytes: parse_python_mailbox_limit(
                max_tenant_backlog_bytes,
                "max_tenant_backlog_bytes",
                defaults.max_tenant_backlog_bytes,
            )?,
        };
        let overflow = match policy.unwrap_or("DropOldest") {
            "DropNewest" => ish_core::EventOverflowPolicy::DropNewest,
            "Reject" => ish_core::EventOverflowPolicy::Reject,
            "Block" => ish_core::EventOverflowPolicy::Block,
            _ => ish_core::EventOverflowPolicy::DropOldest,
        };
        Ok(Self {
            inner: match tenant_id {
                Some(tenant_id) => {
                    ish_core::BoundedMailbox::new_for_tenant(quota, overflow, tenant_id)
                }
                None => ish_core::BoundedMailbox::new(quota, overflow),
            },
        })
    }

    #[pyo3(signature = (topic, payload, message_class="BestEffortTelemetry"))]
    pub fn send(
        &self,
        topic: &str,
        payload: &Bound<'_, PyAny>,
        message_class: &str,
    ) -> PyResult<u64> {
        let payload = encode_python_mailbox_payload(payload, "Mailbox")?;
        let class = match message_class {
            "OrdinaryNotifications" => ish_core::MessageClass::OrdinaryNotifications,
            "WorkflowStateTransitions" => ish_core::MessageClass::WorkflowStateTransitions,
            "DurableMailboxMessages" => ish_core::MessageClass::DurableMailboxMessages,
            _ => ish_core::MessageClass::BestEffortTelemetry,
        };
        self.inner
            .send(class, topic, &payload)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn pop<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(msg) = self.inner.pop() {
            let dict = PyDict::new(py);
            dict.set_item("seq", msg.seq)?;
            dict.set_item("class", format!("{:?}", msg.class))?;
            dict.set_item("topic", msg.topic)?;
            dict.set_item("payload", msg.payload)?;
            dict.set_item("size_bytes", msg.size_bytes)?;
            dict.set_item("timestamp", msg.timestamp)?;
            Ok(Some(dict))
        } else {
            Ok(None)
        }
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn current_bytes(&self) -> usize {
        self.inner.current_bytes()
    }

    pub fn stats(&self) -> (usize, usize) {
        self.inner.stats()
    }

    #[getter]
    pub fn max_tenant_backlog_bytes(&self) -> usize {
        self.inner.quota.max_tenant_backlog_bytes
    }

    pub fn drain_delivery_gaps<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let gaps = self.inner.drain_delivery_gaps();
        let mut list = Vec::with_capacity(gaps.len());
        for g in gaps {
            let dict = PyDict::new(py);
            dict.set_item("topic", g.topic)?;
            dict.set_item("first_missing_sequence", g.first_missing_sequence)?;
            dict.set_item("last_missing_sequence", g.last_missing_sequence)?;
            dict.set_item("gap_count", g.gap_count)?;
            dict.set_item("timestamp", g.timestamp)?;
            list.push(dict);
        }
        Ok(list)
    }

    pub fn static_telemetry_tags(
        &self,
        message_class: &str,
        status: &str,
    ) -> Vec<(String, String)> {
        let class = match message_class {
            "OrdinaryNotifications" => ish_core::MessageClass::OrdinaryNotifications,
            "WorkflowStateTransitions" => ish_core::MessageClass::WorkflowStateTransitions,
            "DurableMailboxMessages" => ish_core::MessageClass::DurableMailboxMessages,
            _ => ish_core::MessageClass::BestEffortTelemetry,
        };
        let status_static = match status {
            "success" => "success",
            "error" => "error",
            "gap" => "gap",
            _ => "unknown",
        };
        let tags = ish_core::BoundedMailbox::static_telemetry_tags(class, status_static);
        vec![
            (tags[0].0.to_string(), tags[0].1.to_string()),
            (tags[1].0.to_string(), tags[1].1.to_string()),
        ]
    }
}

#[pymodule]
fn _ish_core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add(
        "A2A_MESSAGE_LOG_DEFAULT_CAPACITY",
        ish_core::protocols::DEFAULT_A2A_MESSAGE_LOG_CAPACITY,
    )?;
    m.add(
        "A2A_MESSAGE_LOG_DEFAULT_MAX_BYTES",
        ish_core::protocols::DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES,
    )?;
    m.add_class::<PyContextStore>()?;
    m.add_function(wrap_pyfunction!(compact_context_messages_py, m)?)?;
    m.add_function(wrap_pyfunction!(context_write_file_py, m)?)?;
    m.add_function(wrap_pyfunction!(context_read_file_py, m)?)?;
    m.add_function(wrap_pyfunction!(context_create_storage_dir_py, m)?)?;
    m.add_function(wrap_pyfunction!(validate_http_server_bind_py, m)?)?;
    m.add_function(wrap_pyfunction!(validate_http_request_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_server_dispatch_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_server_complete_result_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_server_complete_tool_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_request_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_notification_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_result_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_route_response_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_tools_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_catalog_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_catalog_page_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_catalog_continue_py, m)?)?;
    m.add_function(wrap_pyfunction!(mcp_client_tool_text_py, m)?)?;
    m.add_class::<PyNativeMcpClient>()?;
    m.add_class::<PyBoundedMailbox>()?;
    m.add_class::<PyDurableMailbox>()?;
    m.add_class::<PyEventBus>()?;
    m.add_class::<PyObjectTable>()?;
    m.add_class::<PyBlobTable>()?;
    m.add_class::<PyMemoryStore>()?;
    m.add_class::<PyAgentsMdMemory>()?;
    m.add_class::<PySkillCatalog>()?;
    m.add_class::<PySqliteWalLogger>()?;
    m.add_class::<workflow_bindings::PyWorkflowPersistenceAdapter>()?;
    m.add_class::<PyWorkflowStepPositions>()?;
    m.add_function(wrap_pyfunction!(workflow_graph_run_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_sequence_run_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_callback_step_run_py, m)?)?;
    m.add_class::<PyNativeRunner>()?;
    m.add_class::<PyNativeRegisterScopes>()?;
    m.add_class::<PyCancellationToken>()?;
    m.add_class::<PyProviderModel>()?;
    m.add_class::<PyWorkflow>()?;
    m.add_class::<PyPermissionsManager>()?;
    m.add_class::<PyNativeDataPlanePolicy>()?;
    m.add_class::<PySecretMasker>()?;
    m.add_class::<PySandbox>()?;
    m.add_function(wrap_pyfunction!(run_wasi_module_py, m)?)?;
    m.add_class::<PyBm25Index>()?;
    m.add_class::<PyLwwScratchpad>()?;
    m.add_class::<PyCycleDetector>()?;
    m.add_class::<PyMetrics>()?;
    m.add_class::<PyGuardrailChecker>()?;
    m.add_function(wrap_pyfunction!(check_guardrails_py, m)?)?;
    m.add_class::<PyPlan>()?;
    m.add_class::<PyAcpSessionManager>()?;
    m.add_class::<PyA2AMessageLog>()?;
    m.add_class::<PyAsyncJobStore>()?;
    m.add_function(wrap_pyfunction!(sanitize_data_plane_py, m)?)?;
    m.add_function(wrap_pyfunction!(sanitize_nested_data_plane_py, m)?)?;
    m.add_function(wrap_pyfunction!(find_forged_secret_path_py, m)?)?;
    m.add_function(wrap_pyfunction!(check_network_domain_py, m)?)?;
    m.add_function(wrap_pyfunction!(capture_env_fingerprint_py, m)?)?;
    m.add_function(wrap_pyfunction!(verify_env_integrity_py, m)?)?;
    m.add_function(wrap_pyfunction!(assemble_system_prompt_py, m)?)?;
    m.add_function(wrap_pyfunction!(subagent_task_tool_schema_py, m)?)?;
    m.add_function(wrap_pyfunction!(normalize_subagent_task_arguments_py, m)?)?;
    m.add_function(wrap_pyfunction!(list_skill_subdir_files_py, m)?)?;
    m.add_function(wrap_pyfunction!(read_skill_reference_py, m)?)?;
    m.add_function(wrap_pyfunction!(to_otel_hex_py, m)?)?;
    m.add_function(wrap_pyfunction!(parse_traceparent_py, m)?)?;
    m.add_function(wrap_pyfunction!(format_traceparent_py, m)?)?;
    m.add_function(wrap_pyfunction!(prepare_runner_trace_context_py, m)?)?;
    m.add_function(wrap_pyfunction!(extract_structured_json_py, m)?)?;
    m.add_function(wrap_pyfunction!(parse_trace_context_py, m)?)?;
    m.add_function(wrap_pyfunction!(derive_child_trace_context_py, m)?)?;
    m.add_function(wrap_pyfunction!(project_otel_value_py, m)?)?;
    m.add_function(wrap_pyfunction!(build_otlp_span_py, m)?)?;
    m.add_function(wrap_pyfunction!(generate_id_py, m)?)?;
    m.add_function(wrap_pyfunction!(evaluation_case_id_py, m)?)?;
    m.add_function(wrap_pyfunction!(plan_agent_resume_py, m)?)?;
    m.add_function(wrap_pyfunction!(accepts_secret_path_py, m)?)?;
    m.add_function(wrap_pyfunction!(model_supports_temperature_py, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_model_provider_py, m)?)?;
    m.add_function(wrap_pyfunction!(approved_action_index_py, m)?)?;
    m.add_function(wrap_pyfunction!(validate_approved_actions_py, m)?)?;
    m.add_function(wrap_pyfunction!(validate_tool_names_py, m)?)?;
    m.add_function(wrap_pyfunction!(normalize_tool_execution_metadata_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        runner_bindings::runner_checkpoint_execution_fingerprint_py,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        runner_bindings::runner_cache_identity_py,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(validate_runner_checkpoint_controls_py, m)?)?;
    m.add_function(wrap_pyfunction!(validate_runner_execution_options_py, m)?)?;
    m.add_function(wrap_pyfunction!(runner_worker_id_py, m)?)?;
    m.add_function(wrap_pyfunction!(schema_bindings::minify_json_schema_py, m)?)?;
    m.add_function(wrap_pyfunction!(evaluate_case_assertions_py, m)?)?;
    m.add_function(wrap_pyfunction!(evaluate_case_result_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        eval_bindings::evaluate_case_result_direct,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(aggregate_eval_results_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        eval_bindings::aggregate_eval_results_direct,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        eval_bindings::aggregate_eval_artifact_by_tag_direct,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(evaluate_case_suite_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        eval_bindings::evaluate_case_suite_direct,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(diff_eval_artifacts_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        eval_bindings::diff_eval_artifacts_direct,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(evaluate_eval_quality_gate_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        eval_bindings::evaluate_eval_quality_gate_direct,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(offload_large_output_py, m)?)?;
    m.add_function(wrap_pyfunction!(context_check_storage_path_py, m)?)?;
    m.add_function(wrap_pyfunction!(ish_invoke_json_py, m)?)?;
    m.add_function(wrap_pyfunction!(validate_agent_config_options_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_step_replay_key_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_step_cache_key_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_step_input_matches_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_step_decision_py, m)?)?;
    m.add_function(wrap_pyfunction!(workflow_retry_policy_py, m)?)?;
    m.add_function(wrap_pyfunction!(get_crypto_backend_info_py, m)?)?;
    m.add_function(wrap_pyfunction!(new_run_history_messages_py, m)?)?;
    m.add_function(wrap_pyfunction!(
        messages_after_persisted_session_prefix_py,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(hash_sha256_py, m)?)?;
    Ok(())
}

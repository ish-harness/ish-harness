use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

type NativeRunnerCacheEntry = (String, Py<PyNativeRunner>, Vec<Py<PyAny>>);

static NATIVE_RUNNER_CACHE: OnceLock<Mutex<VecDeque<NativeRunnerCacheEntry>>> = OnceLock::new();
const NATIVE_RUNNER_CACHE_LIMIT: usize = 4;

fn apply_model_timeout_override(config: &mut serde_json::Value, timeout: Option<f64>) {
    let Some(timeout) = timeout else { return };
    let Some(object) = config.as_object_mut() else {
        return;
    };
    if !object.contains_key("providers")
        && (object.is_empty() || object.contains_key("provider") || object.contains_key("model"))
    {
        object.insert("timeout".into(), serde_json::json!(timeout));
    }
}

type RegisterValue = Py<PyDict>;

#[derive(Default)]
struct RegisterScopes {
    source: HashMap<Option<i64>, RegisterValue>,
    inherited: HashMap<Option<i64>, RegisterValue>,
}

/// Rust-owned, worker-scoped host register snapshots used by Python callback
/// adapters. Python ContextVars carry this handle across async callback tasks;
/// the register contents and worker fallback rules stay here.
#[pyclass(name = "NativeRegisterScopes")]
pub(crate) struct PyNativeRegisterScopes {
    scopes: Mutex<RegisterScopes>,
}

#[pymethods]
impl PyNativeRegisterScopes {
    #[new]
    #[pyo3(signature = (source=None, inherited=None))]
    fn new(
        py: Python<'_>,
        source: Option<&Bound<'_, PyDict>>,
        inherited: Option<&Bound<'_, PyDict>>,
    ) -> Self {
        let mut scopes = RegisterScopes::default();
        scopes.source.insert(
            None,
            source
                .map(|value| value.clone().unbind())
                .unwrap_or_else(|| PyDict::new(py).unbind()),
        );
        scopes.inherited.insert(
            None,
            inherited
                .map(|value| value.clone().unbind())
                .unwrap_or_else(|| PyDict::new(py).unbind()),
        );
        Self {
            scopes: Mutex::new(scopes),
        }
    }

    fn source(&self, py: Python<'_>, worker_id: Option<i64>) -> Py<PyDict> {
        let scopes = self.scopes.lock().unwrap();
        scopes
            .source
            .get(&worker_id)
            .or_else(|| scopes.source.get(&None))
            .map(|value| value.clone_ref(py))
            .unwrap_or_else(|| PyDict::new(py).unbind())
    }

    fn inherited(&self, py: Python<'_>, worker_id: Option<i64>) -> Py<PyDict> {
        let scopes = self.scopes.lock().unwrap();
        scopes
            .inherited
            .get(&worker_id)
            .or_else(|| scopes.inherited.get(&None))
            .map(|value| value.clone_ref(py))
            .unwrap_or_else(|| PyDict::new(py).unbind())
    }

    fn set_source(&self, worker_id: Option<i64>, value: &Bound<'_, PyDict>) {
        let replacement = value.clone().unbind();
        let previous = self
            .scopes
            .lock()
            .unwrap()
            .source
            .insert(worker_id, replacement);
        drop(previous);
    }

    fn set_inherited(&self, worker_id: Option<i64>, value: &Bound<'_, PyDict>) {
        let replacement = value.clone().unbind();
        let previous = self
            .scopes
            .lock()
            .unwrap()
            .inherited
            .insert(worker_id, replacement);
        drop(previous);
    }

    fn clone_scopes(&self, py: Python<'_>) -> Self {
        let scopes = self.scopes.lock().unwrap();
        let clone_map = |values: &HashMap<Option<i64>, RegisterValue>| {
            values
                .iter()
                .map(|(worker, value)| (*worker, value.clone_ref(py)))
                .collect()
        };
        Self {
            scopes: Mutex::new(RegisterScopes {
                source: clone_map(&scopes.source),
                inherited: clone_map(&scopes.inherited),
            }),
        }
    }
}

fn runner_error_to_pyerr_typed(py: Python<'_>, error: ish_core::runner::CoreRunnerError) -> PyErr {
    let legacy_message = error.to_string();
    match error {
        ish_core::runner::CoreRunnerError::ApprovalRequired(details) => {
            if let Ok(types) = py.import("ish.primitives.types") {
                if let (Ok(action_cls), Ok(approval_cls)) =
                    (types.getattr("ToolCall"), types.getattr("ApprovalRequired"))
                {
                    if let Ok(action) = pythonize(py, &details.action) {
                        if let Ok(action) = action_cls.call((), action.cast::<PyDict>().ok()) {
                            if let Ok(exception) = approval_cls.call1((
                                details.reason.as_str(),
                                details.snapshot_id.as_str(),
                                action,
                            )) {
                                return PyErr::from_value(exception);
                            }
                        }
                    }
                }
            }
            pyo3::exceptions::PyRuntimeError::new_err(legacy_message)
        }
        ish_core::runner::CoreRunnerError::BudgetExceeded(details) => {
            if let Ok(types) = py.import("ish.primitives.types") {
                if let Ok(class) = types.getattr("BudgetExceededError") {
                    if let Ok(exception) = class.call1((
                        details.reason.as_str(),
                        details.total_tokens,
                        details.total_cost_usd,
                    )) {
                        return PyErr::from_value(exception);
                    }
                }
            }
            pyo3::exceptions::PyRuntimeError::new_err(legacy_message)
        }
        ish_core::runner::CoreRunnerError::ModelUsage(error) => {
            pyo3::exceptions::PyRuntimeError::new_err(error.to_string())
        }
        ish_core::runner::CoreRunnerError::ModelFailure(error) => {
            pyo3::exceptions::PyRuntimeError::new_err(error.to_string())
        }
        ish_core::runner::CoreRunnerError::HostHandleAccess(error) => {
            let ish_core::runner::HostHandleAccessError::Denied {
                calling_agent,
                handle,
                ..
            } = &error
            else {
                return pyo3::exceptions::PyRuntimeError::new_err(error.to_string());
            };
            let message = error
                .to_string()
                .strip_prefix("DataPlanePolicyViolationError: ")
                .unwrap_or("DataPlanePolicyViolationError")
                .to_owned();
            if let Ok(permissions) = py.import("ish.primitives.permissions") {
                if let Ok(class) = permissions.getattr("DataPlanePolicyViolationError") {
                    if let Ok(exception) =
                        class.call1((message.as_str(), calling_agent.as_str(), handle.as_str()))
                    {
                        return PyErr::from_value(exception);
                    }
                }
            }
            pyo3::exceptions::PyRuntimeError::new_err(message)
        }
        ish_core::runner::CoreRunnerError::SourceRegisterResolution(error) => {
            if matches!(
                &error,
                ish_core::runner::SourceRegisterResolutionError::PolicyError { .. }
            ) {
                if let Ok(permissions) = py.import("ish.primitives.permissions") {
                    if let Ok(class) = permissions.getattr("DataPlanePolicyError") {
                        if let Ok(exception) = class.call1((error.to_string(),)) {
                            return PyErr::from_value(exception);
                        }
                    }
                }
                return pyo3::exceptions::PyRuntimeError::new_err(error.to_string());
            }
            let reference = match &error {
                ish_core::runner::SourceRegisterResolutionError::Missing { reference, .. }
                | ish_core::runner::SourceRegisterResolutionError::AmbiguousLocal {
                    reference,
                    ..
                }
                | ish_core::runner::SourceRegisterResolutionError::AmbiguousInherited {
                    reference,
                    ..
                } => reference,
                ish_core::runner::SourceRegisterResolutionError::PolicyError { .. } => {
                    unreachable!()
                }
            };
            let class_name = match &error {
                ish_core::runner::SourceRegisterResolutionError::Missing { .. } => {
                    "MissingHandleError"
                }
                ish_core::runner::SourceRegisterResolutionError::AmbiguousLocal { .. }
                | ish_core::runner::SourceRegisterResolutionError::AmbiguousInherited { .. } => {
                    "AmbiguityError"
                }
                ish_core::runner::SourceRegisterResolutionError::PolicyError { .. } => {
                    unreachable!()
                }
            };
            if let Ok(permissions) = py.import("ish.primitives.permissions") {
                if let Ok(class) = permissions.getattr(class_name) {
                    if let Ok(exception) = class.call1((error.to_string(), reference.as_str())) {
                        return PyErr::from_value(exception);
                    }
                }
            }
            pyo3::exceptions::PyRuntimeError::new_err(legacy_message)
        }
        ish_core::runner::CoreRunnerError::ToolDispatch(error) => {
            pyo3::exceptions::PyRuntimeError::new_err(error.to_string())
        }
        ish_core::runner::CoreRunnerError::SecurityPolicyViolation(details) => {
            let message = legacy_message
                .strip_prefix("SecurityPolicyError: ")
                .unwrap_or(&legacy_message);
            if let Ok(permissions) = py.import("ish.primitives.permissions") {
                if let Ok(class) = permissions.getattr("SecurityPolicyError") {
                    if let Ok(exception) = class.call1((message,)) {
                        let _ = exception.setattr("target_tool", details.target_tool);
                        let _ = exception.setattr("argument_path", details.argument_path);
                        let _ = exception.setattr("marker", details.marker);
                        return PyErr::from_value(exception);
                    }
                }
            }
            pyo3::exceptions::PyPermissionError::new_err(message.to_string())
        }
        ish_core::runner::CoreRunnerError::GuardrailConfiguration(message) => {
            pyo3::exceptions::PyValueError::new_err(format!(
                "Invalid Rust guardrail configuration: {message}"
            ))
        }
        ish_core::runner::CoreRunnerError::CostConfiguration(message) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!("CostConfigurationError: {message}"))
        }
        ish_core::runner::CoreRunnerError::StructuredOutputConfiguration(message) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!(
                "StructuredOutputConfigurationError: {message}"
            ))
        }
        ish_core::runner::CoreRunnerError::GuardrailViolation(details) => {
            if let Ok(types) = py.import("ish.primitives.types") {
                if let Ok(class) = types.getattr("GuardrailViolationError") {
                    if let Ok(exception) = class.call1((
                        details.stage.as_str(),
                        details.violation_type.as_str(),
                        details.message.as_str(),
                    )) {
                        return PyErr::from_value(exception);
                    }
                }
            }
            pyo3::exceptions::PyPermissionError::new_err(details.message)
        }
        ish_core::runner::CoreRunnerError::Checkpoint(error) => {
            pyo3::exceptions::PyRuntimeError::new_err(error.to_string())
        }
        ish_core::runner::CoreRunnerError::SessionHistory(message) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!("SessionPersistenceError: {message}"))
        }
        ish_core::runner::CoreRunnerError::Trace(message) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!("TraceError: {message}"))
        }
        ish_core::runner::CoreRunnerError::ToolExecution(message) => {
            pyo3::exceptions::PyRuntimeError::new_err(format!("ToolExecutionError: {message}"))
        }
        ish_core::runner::CoreRunnerError::Other(message) => {
            if let Ok(permissions) = py.import("ish.primitives.permissions") {
                if let Some(msg) = message.strip_prefix("DataPlanePolicyViolationError: ") {
                    if let Ok(class) = permissions.getattr("DataPlanePolicyViolationError") {
                        if let Ok(exception) = class.call1((msg,)) {
                            return PyErr::from_value(exception);
                        }
                    }
                }
                if let Some(msg) = message.strip_prefix("MissingHandleError: ") {
                    if let Ok(class) = permissions.getattr("MissingHandleError") {
                        if let Ok(exception) = class.call1((msg,)) {
                            return PyErr::from_value(exception);
                        }
                    }
                }
                if let Some(msg) = message.strip_prefix("AmbiguityError: ") {
                    if let Ok(class) = permissions.getattr("AmbiguityError") {
                        if let Ok(exception) = class.call1((msg,)) {
                            return PyErr::from_value(exception);
                        }
                    }
                }
            }
            pyo3::exceptions::PyRuntimeError::new_err(message)
        }
    }
}

#[pyclass(name = "NativeRunner")]
pub struct PyNativeRunner {
    runner: Arc<CoreRunner>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
    allow_event_loop_sync: bool,
}

fn parse_native_trace_context(raw: Option<&str>) -> PyResult<Option<TraceContext>> {
    let Some(raw) = raw else { return Ok(None) };
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid trace_context JSON: {error}"))
    })?;
    TraceContext::parse_headers(&value)
        .map(Some)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
pub fn prepare_runner_trace_context_py(raw: &Bound<'_, PyAny>) -> PyResult<(String, String)> {
    if !raw.is_instance_of::<PyDict>() {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "trace_context must be a dict with traceparent and optional tracestate",
        ));
    }
    let value: serde_json::Value = depythonize(raw).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid trace_context: {error}"))
    })?;
    let context =
        TraceContext::parse_headers(&value).map_err(pyo3::exceptions::PyValueError::new_err)?;
    Ok((context.traceparent.trace_id, value.to_string()))
}

#[pyfunction]
#[pyo3(signature = (model, explicit=None))]
pub fn runner_checkpoint_execution_fingerprint_py(
    model: &Bound<'_, PyAny>,
    explicit: Option<&str>,
) -> PyResult<String> {
    if explicit.is_some() {
        return ish_core::fingerprint::checkpoint_execution_fingerprint(None, explicit)
            .map_err(pyo3::exceptions::PyValueError::new_err);
    }
    let config = match model.getattr("_ish_rust_model_config") {
        Ok(getter) if getter.is_callable() => Some(getter.call0().map_err(|error| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "Could not derive a checkpoint execution fingerprint from model config: {error}"
            ))
        })?),
        _ => None,
    };
    let model_config = config
        .as_ref()
        .filter(|value| value.is_instance_of::<PyDict>())
        .map(|value| {
            depythonize::<serde_json::Value>(value).map_err(|error| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "Checkpoint model config must be finite JSON: {error}"
                ))
            })
        })
        .transpose()?;
    ish_core::fingerprint::checkpoint_execution_fingerprint(model_config.as_ref(), None)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
pub fn runner_cache_identity_py(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let config = depythonize::<serde_json::Value>(value).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "Runner model configuration must be finite JSON: {error}"
        ))
    })?;
    serde_json::to_string(&config)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn extract_structured_json_py(content: &str) -> PyResult<&str> {
    ish_core::engine::extract_structured_json(content)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyclass(name = "NativeCancellationToken")]
pub struct PyCancellationToken {
    inner: CancellationToken,
}

impl PyCancellationToken {
    pub(crate) fn clone_inner(&self) -> CancellationToken {
        self.inner.clone()
    }
}

#[pymethods]
impl PyCancellationToken {
    #[new]
    pub fn new() -> Self {
        Self {
            inner: CancellationToken::new(),
        }
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

impl Default for PyCancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

#[pymethods]
impl PyNativeRunner {
    #[classmethod]
    fn _cache_size(_cls: &Bound<'_, pyo3::types::PyType>) -> usize {
        NATIVE_RUNNER_CACHE
            .get_or_init(|| Mutex::new(VecDeque::new()))
            .lock()
            .expect("native runner cache lock poisoned")
            .len()
    }

    #[classmethod]
    #[pyo3(signature = (cache_key, cache_refs, model, tools, max_turns=None, artifact_barrier=false, expected_artifacts=None, max_artifact_retries=2, config_json=None, secret_masker=None, policy=None, blob_table=None, object_table=None, policy_engine=None, persistence=None, speculative_draft_model=None, lifecycle_observer=None, context_store=None, model_timeout_override=None))]
    #[allow(clippy::too_many_arguments)]
    fn _cached(
        _cls: &Bound<'_, pyo3::types::PyType>,
        py: Python<'_>,
        cache_key: String,
        cache_refs: Vec<Py<PyAny>>,
        model: Py<PyAny>,
        tools: Vec<Py<PyAny>>,
        max_turns: Option<usize>,
        artifact_barrier: bool,
        expected_artifacts: Option<Vec<String>>,
        max_artifact_retries: usize,
        config_json: Option<String>,
        secret_masker: Option<&PySecretMasker>,
        policy: Option<&PyNativeDataPlanePolicy>,
        blob_table: Option<&PyBlobTable>,
        object_table: Option<&PyObjectTable>,
        policy_engine: Option<Py<PyAny>>,
        persistence: Option<&PySqliteWalLogger>,
        speculative_draft_model: Option<Py<PyAny>>,
        lifecycle_observer: Option<Py<PyAny>>,
        context_store: Option<&PyContextStore>,
        model_timeout_override: Option<f64>,
    ) -> PyResult<Py<Self>> {
        let cache = NATIVE_RUNNER_CACHE.get_or_init(|| Mutex::new(VecDeque::new()));
        {
            let mut cache = cache.lock().expect("native runner cache lock poisoned");
            if let Some(index) = cache.iter().position(|(key, _, _)| key == &cache_key) {
                let entry = cache.remove(index).expect("cache entry index exists");
                let runner = entry.1.clone_ref(py);
                cache.push_front(entry);
                return Ok(runner);
            }
        }

        let runner = Py::new(
            py,
            Self::new(
                model,
                tools,
                max_turns,
                artifact_barrier,
                expected_artifacts,
                max_artifact_retries,
                config_json,
                secret_masker,
                policy,
                blob_table,
                object_table,
                policy_engine,
                persistence,
                speculative_draft_model,
                lifecycle_observer,
                context_store,
                model_timeout_override,
            )?,
        )?;
        let mut cache = cache.lock().expect("native runner cache lock poisoned");
        // The GIL serializes calls to this factory. Keep the duplicate check as
        // a defensive guard for future callers that release it during setup.
        if let Some(index) = cache.iter().position(|(key, _, _)| key == &cache_key) {
            let entry = cache.remove(index).expect("cache entry index exists");
            let existing = entry.1.clone_ref(py);
            cache.push_front(entry);
            return Ok(existing);
        }
        cache.push_front((cache_key, runner.clone_ref(py), cache_refs));
        let mut evicted = Vec::new();
        while cache.len() > NATIVE_RUNNER_CACHE_LIMIT {
            if let Some(entry) = cache.pop_back() {
                evicted.push(entry);
            }
        }
        drop(cache);
        // Dropping cached Python references can run host finalizers. Do so
        // after releasing the cache mutex to avoid reentrant deadlocks.
        drop(evicted);
        Ok(runner)
    }

    #[new]
    #[pyo3(signature = (model, tools, max_turns=None, artifact_barrier=false, expected_artifacts=None, max_artifact_retries=2, config_json=None, secret_masker=None, policy=None, blob_table=None, object_table=None, policy_engine=None, persistence=None, speculative_draft_model=None, lifecycle_observer=None, context_store=None, model_timeout_override=None))]
    pub fn new(
        model: Py<PyAny>,
        tools: Vec<Py<PyAny>>,
        max_turns: Option<usize>,
        artifact_barrier: bool,
        expected_artifacts: Option<Vec<String>>,
        max_artifact_retries: usize,
        config_json: Option<String>,
        secret_masker: Option<&PySecretMasker>,
        policy: Option<&PyNativeDataPlanePolicy>,
        blob_table: Option<&PyBlobTable>,
        object_table: Option<&PyObjectTable>,
        policy_engine: Option<Py<PyAny>>,
        persistence: Option<&PySqliteWalLogger>,
        speculative_draft_model: Option<Py<PyAny>>,
        lifecycle_observer: Option<Py<PyAny>>,
        context_store: Option<&PyContextStore>,
        model_timeout_override: Option<f64>,
    ) -> PyResult<Self> {
        if let Some(timeout) = model_timeout_override {
            ish_core::ffi::validate_runner_execution_options(
                &serde_json::Value::Null,
                Some(timeout),
            )
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        }
        let shared_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
        let allow_event_loop_sync = Python::attach(|py| -> PyResult<bool> {
            let model_supports_sync = model.bind(py).hasattr("_generate_sync")?;
            let inspect = py.import("inspect")?;
            let mut has_read_only_tool = false;
            let mut has_async_tool = false;
            for tool in &tools {
                let bound = tool.bind(py);
                has_read_only_tool |= bound
                    .getattr("read_only")
                    .and_then(|value| value.extract::<bool>())
                    .unwrap_or(false);
                let function = bound
                    .getattr("func")
                    .unwrap_or_else(|_| bound.clone().into_any());
                let direct_async = inspect
                    .call_method1("iscoroutinefunction", (function,))?
                    .extract::<bool>()?;
                let callable_async = bound
                    .getattr("__call__")
                    .ok()
                    .and_then(|call| {
                        inspect
                            .call_method1("iscoroutinefunction", (call,))
                            .and_then(|value| value.extract::<bool>())
                            .ok()
                    })
                    .unwrap_or(false);
                has_async_tool |= direct_async || callable_async;
            }
            let in_tool_callback = py
                .import("ish.primitives.runner")?
                .getattr("_inside_native_tool_callback")?
                .call_method0("get")?
                .extract::<bool>()?;
            Ok(model_supports_sync
                && !has_read_only_tool
                && !has_async_tool
                && !in_tool_callback
                && policy_engine.is_none())
        })?;
        let model_backend: Arc<dyn ModelBackend> = Python::attach(|py| {
            let bound = model.bind(py);
            let mut native_config = bound
                .call_method0("_ish_rust_model_config")
                .ok()
                .filter(|value| !value.is_none())
                .and_then(|value| depythonize::<serde_json::Value>(&value).ok());
            if let Some(config) = native_config.as_mut() {
                apply_model_timeout_override(config, model_timeout_override);
            }
            if let Some(config) = native_config.filter(|value| {
                value
                    .get("providers")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|providers| !providers.is_empty())
                    || matches!(
                        value.get("provider").and_then(serde_json::Value::as_str),
                        Some("openai_chat" | "anthropic" | "gemini" | "openai_responses")
                    )
                    || value.as_object().is_some_and(|object| {
                        object.is_empty() || object.keys().all(|key| key == "timeout")
                    })
            }) {
                if let Some(configs) = config
                    .get("providers")
                    .and_then(serde_json::Value::as_array)
                {
                    let providers: Vec<Arc<dyn ModelBackend>> = configs
                        .iter()
                        .map(|item| {
                            let get_str = |key: &str, default: &str| {
                                item.get(key)
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or(default)
                                    .to_string()
                            };
                            let observer = Arc::new(PyModelObserver {
                                model: model.clone_ref(py),
                                shared_err: shared_err.clone(),
                            });
                            Arc::new(
                                ish_core::models::ProviderModel::new(
                                    item.get("provider")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| {
                                            ish_core::models::config::infer_provider(
                                                &get_str("model", "gpt-4o-mini"),
                                                item.get("base_url")
                                                    .and_then(serde_json::Value::as_str),
                                            )
                                            .to_string()
                                        }),
                                    get_str("model", "gpt-4o-mini"),
                                    get_str(
                                        "base_url",
                                        ish_core::models::config::default_base_url(
                                            item.get("provider")
                                                .and_then(serde_json::Value::as_str)
                                                .unwrap_or_else(|| {
                                                    ish_core::models::config::infer_provider(
                                                        &get_str("model", "gpt-4o-mini"),
                                                        item.get("base_url")
                                                            .and_then(serde_json::Value::as_str),
                                                    )
                                                }),
                                        ),
                                    ),
                                    get_str("api_key", ""),
                                    item.get("temperature")
                                        .and_then(serde_json::Value::as_f64)
                                        .unwrap_or(0.7),
                                )
                                .with_reasoning_effort(
                                    item.get("reasoning_effort")
                                        .and_then(serde_json::Value::as_str)
                                        .map(|s| s.to_string()),
                                )
                                .with_gateway_options(
                                    item.get("extra_headers").filter(|value| !value.is_null()),
                                    item.get("extra_body").filter(|value| !value.is_null()),
                                    item.get("stream_options_include_usage")
                                        .and_then(serde_json::Value::as_bool),
                                )
                                .with_store(
                                    item.get("store")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                )
                                .with_anthropic_prompt_caching(
                                    item.get("anthropic_prompt_caching")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(false),
                                )
                                .with_timeout_seconds(
                                    item.get("timeout")
                                        .and_then(serde_json::Value::as_f64)
                                        .unwrap_or(120.0),
                                )
                                .with_retry_attempts(
                                    item.get("retry_attempts")
                                        .and_then(serde_json::Value::as_u64)
                                        .unwrap_or(3)
                                        .min(10) as u32,
                                )
                                .with_max_output_tokens(
                                    item.get("max_output_tokens")
                                        .and_then(serde_json::Value::as_u64)
                                        .and_then(|value| u32::try_from(value).ok()),
                                )
                                .with_cost_rates(
                                    item.get("prompt_cost_per_million_tokens")
                                        .and_then(serde_json::Value::as_f64),
                                    item.get("completion_cost_per_million_tokens")
                                        .and_then(serde_json::Value::as_f64),
                                )
                                .with_cache_cost_rates(
                                    item.get("cached_prompt_cost_per_million_tokens")
                                        .and_then(serde_json::Value::as_f64),
                                    item.get("cache_write_cost_per_million_tokens")
                                        .and_then(serde_json::Value::as_f64),
                                )
                                .with_cost_rate_provenance(
                                    item.get("cost_rate_provenance").cloned().and_then(|value| {
                                        serde_json::from_value::<CostRateProvenance>(value).ok()
                                    }),
                                )
                                .with_observer(observer),
                            ) as Arc<dyn ModelBackend>
                        })
                        .collect();
                    Arc::new(ish_core::models::ModelCascade { providers }) as Arc<dyn ModelBackend>
                } else {
                    let observer = Arc::new(PyModelObserver {
                        model: model.clone_ref(py),
                        shared_err: shared_err.clone(),
                    });
                    let model_name = config
                        .get("model")
                        .or_else(|| config.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("gpt-4o-mini");
                    let provider = ish_core::models::config::resolve_provider(
                        config.get("provider").and_then(serde_json::Value::as_str),
                        model_name,
                        config.get("base_url").and_then(serde_json::Value::as_str),
                    )
                    .unwrap_or_else(|_| {
                        ish_core::models::config::infer_provider(
                            model_name,
                            config.get("base_url").and_then(serde_json::Value::as_str),
                        )
                    });
                    Arc::new(
                        ish_core::models::ProviderModel::new(
                            provider.to_string(),
                            model_name.to_string(),
                            config
                                .get("base_url")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    ish_core::models::config::default_base_url(
                                        config
                                            .get("provider")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or_else(|| {
                                                ish_core::models::config::infer_provider(
                                                    config
                                                        .get("model")
                                                        .or_else(|| config.get("name"))
                                                        .and_then(serde_json::Value::as_str)
                                                        .unwrap_or("gpt-4o-mini"),
                                                    config
                                                        .get("base_url")
                                                        .and_then(serde_json::Value::as_str),
                                                )
                                            }),
                                    )
                                    .to_string()
                                }),
                            config
                                .get("api_key")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    ish_core::models::config::default_api_key(provider)
                                }),
                            config
                                .get("temperature")
                                .and_then(serde_json::Value::as_f64)
                                .unwrap_or(0.7),
                        )
                        .with_reasoning_effort(
                            config
                                .get("reasoning_effort")
                                .and_then(serde_json::Value::as_str)
                                .map(|s| s.to_string()),
                        )
                        .with_gateway_options(
                            config.get("extra_headers").filter(|value| !value.is_null()),
                            config.get("extra_body").filter(|value| !value.is_null()),
                            config
                                .get("stream_options_include_usage")
                                .and_then(serde_json::Value::as_bool),
                        )
                        .with_store(
                            config
                                .get("store")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false),
                        )
                        .with_anthropic_prompt_caching(
                            config
                                .get("anthropic_prompt_caching")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false),
                        )
                        .with_timeout_seconds(
                            config
                                .get("timeout")
                                .and_then(serde_json::Value::as_f64)
                                .unwrap_or(120.0),
                        )
                        .with_retry_attempts(
                            config
                                .get("retry_attempts")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(3)
                                .min(10) as u32,
                        )
                        .with_max_output_tokens(
                            config
                                .get("max_output_tokens")
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|value| u32::try_from(value).ok()),
                        )
                        .with_cost_rates(
                            config
                                .get("prompt_cost_per_million_tokens")
                                .and_then(serde_json::Value::as_f64),
                            config
                                .get("completion_cost_per_million_tokens")
                                .and_then(serde_json::Value::as_f64),
                        )
                        .with_cache_cost_rates(
                            config
                                .get("cached_prompt_cost_per_million_tokens")
                                .and_then(serde_json::Value::as_f64),
                            config
                                .get("cache_write_cost_per_million_tokens")
                                .and_then(serde_json::Value::as_f64),
                        )
                        .with_cost_rate_provenance(
                            config
                                .get("cost_rate_provenance")
                                .cloned()
                                .and_then(|value| {
                                    serde_json::from_value::<CostRateProvenance>(value).ok()
                                }),
                        )
                        .with_observer(observer),
                    ) as Arc<dyn ModelBackend>
                }
            } else {
                Arc::new(PyModelAdapter::new(model.clone_ref(py), shared_err.clone()))
                    as Arc<dyn ModelBackend>
            }
        });
        let mut tool_backends: Vec<Arc<dyn ToolBackend>> = Vec::new();

        Python::attach(|py| {
            for t in tools {
                let bound = t.bind(py);
                let name: String = bound
                    .getattr("name")
                    .and_then(|v| v.extract())
                    .unwrap_or_else(|_| "unnamed_tool".to_string());
                let desc: String = bound
                    .getattr("description")
                    .and_then(|v| v.extract())
                    .unwrap_or_default();
                tool_backends.push(Arc::new(PyToolAdapter::new(
                    name,
                    desc,
                    t.clone_ref(py),
                    shared_err.clone(),
                    allow_event_loop_sync,
                )));
            }
        });

        let barrier_cfg = if artifact_barrier {
            ArtifactBarrierConfig::new(expected_artifacts.unwrap_or_default(), max_artifact_retries)
        } else {
            ArtifactBarrierConfig::default()
        };

        let mut runner_cfg = config_json
            .as_deref()
            .map(RunnerConfig::from_json)
            .unwrap_or_default();
        if let Some(draft_model) = speculative_draft_model {
            runner_cfg.speculative_draft_model = Some(Arc::new(PyModelAdapter::new(
                draft_model,
                shared_err.clone(),
            )));
        }
        // Honor the caller's RustRunnerConfig. Python can enable portable
        // source-register resolution while retaining host object and table
        // resolution in its adapter.
        if let Some(table) = blob_table {
            runner_cfg.blob_table = Some(table.inner.clone());
        }
        if let Some(table) = object_table {
            runner_cfg.object_table = Some(table.inner.clone());
        }
        if let Some(masker) = secret_masker {
            runner_cfg.secret_masker = Some(masker.inner.clone());
        }
        if let Some(pol) = policy {
            runner_cfg.data_plane_policy = Some(pol.inner.clone());
        }
        if let Some(engine) = policy_engine {
            runner_cfg.async_data_plane_access_control = Some(Arc::new(Python::attach(|py| {
                PyAsyncDataPlaneAccessControl::new(py, engine)
            })));
        }
        if let Some(callback) = lifecycle_observer {
            runner_cfg.lifecycle_observer = Some(Arc::new(Python::attach(|py| {
                PyAsyncLifecycleObserver::new(py, callback)
            })));
        }
        let runner_options = config_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .unwrap_or_default();
        ish_core::ffi::configure_agent_lifecycle_observers(
            &runner_options,
            ish_core::ffi::global_registry(),
            &mut runner_cfg,
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
        if let Some(logger) = persistence {
            runner_cfg.wal_logger = Some(logger.inner.clone());
        }
        if let Some(context) = context_store {
            runner_cfg.context_store = Some(context.inner.clone());
        }

        if let Some(max_turns) = max_turns {
            runner_cfg.max_turns = max_turns;
        }
        let configured_subagents = runner_options.get("subagents").filter(|definitions| {
            definitions
                .as_array()
                .is_some_and(|definitions| !definitions.is_empty())
        });
        if let Some(definitions) = configured_subagents {
            if !tool_backends.is_empty() && tool_backends.iter().any(|tool| tool.name() == "task") {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "Portable subagents reserve the model-facing tool name 'task'",
                ));
            }
            match ish_core::engine::subagents::build_dispatch_tool(
                definitions,
                &model_backend,
                &tool_backends,
                &runner_cfg,
                0,
                Vec::new(),
                runner_options
                    .get("max_depth")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(3),
                runner_options
                    .get("pass_by_reference")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                0,
            ) {
                Ok(Some(dispatch)) => tool_backends.push(dispatch),
                Ok(None) => {}
                Err(error) => return Err(pyo3::exceptions::PyValueError::new_err(error)),
            }
        }

        let core_runner = CoreRunner::with_config(
            model_backend,
            tool_backends,
            runner_cfg.max_turns,
            barrier_cfg,
            runner_cfg,
        );
        Ok(Self {
            runner: Arc::new(core_runner),
            shared_err,
            allow_event_loop_sync,
        })
    }

    #[pyo3(signature = (trace_id, system_prompt, user_prompt, existing_history=None, session_id=None, checkpoint_run_id=None, resume_checkpoint=false, execution_fingerprint=None, trace_context_json=None, cancellation_token=None))]
    pub fn run_sync<'py>(
        &self,
        py: Python<'py>,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<&Bound<'py, PyAny>>,
        session_id: Option<String>,
        checkpoint_run_id: Option<String>,
        resume_checkpoint: bool,
        execution_fingerprint: Option<String>,
        trace_context_json: Option<&str>,
        cancellation_token: Option<Py<PyCancellationToken>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        if !self.allow_event_loop_sync {
            ensure_not_running_asyncio_loop(py, "NativeRunner.run_sync")?;
        }
        let trace_context = parse_native_trace_context(trace_context_json)?;
        ish_core::ffi::validate_runner_checkpoint_controls(
            checkpoint_run_id.as_deref(),
            resume_checkpoint,
            execution_fingerprint.as_deref(),
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let checkpoint = match checkpoint_run_id {
            Some(run_id) => Some(CoreRunnerCheckpointOptions {
                run_id,
                resume: resume_checkpoint,
                execution_fingerprint: execution_fingerprint.ok_or_else(|| pyo3::exceptions::PyValueError::new_err("execution_fingerprint is required with checkpoint_run_id"))?,
            }),
            None if resume_checkpoint || execution_fingerprint.is_some() => return Err(pyo3::exceptions::PyValueError::new_err("checkpoint_run_id is required when resume_checkpoint or execution_fingerprint is set")),
            None => None,
        };
        if let Ok(mut lock) = self.shared_err.lock() {
            *lock = None;
        }

        let history_vec: Option<Vec<CoreChatMessage>> = if let Some(eh) = existing_history {
            if let Ok(py_list) = eh.cast::<PyList>() {
                let mut list = Vec::new();
                for item in py_list.iter() {
                    let role: String = item
                        .getattr("role")
                        .and_then(|r| r.extract())
                        .unwrap_or_else(|_| "user".to_string());
                    let content: Option<String> =
                        item.getattr("content").and_then(|c| c.extract()).ok();
                    let name: Option<String> = item.getattr("name").and_then(|n| n.extract()).ok();
                    let tool_call_id: Option<String> =
                        item.getattr("tool_call_id").and_then(|t| t.extract()).ok();
                    let mut calls: Option<Vec<CoreToolCall>> = None;
                    if let Ok(tc_attr) = item.getattr("tool_calls") {
                        if let Ok(tc_list) = tc_attr.cast::<PyList>() {
                            let mut c_vec = Vec::new();
                            for tc_item in tc_list.iter() {
                                let id: String = tc_item
                                    .getattr("id")
                                    .and_then(|v| v.extract())
                                    .or_else(|_| tc_item.get_item("id").and_then(|v| v.extract()))
                                    .unwrap_or_else(|_| "tc_0".to_string());
                                let tname: String = tc_item
                                    .getattr("name")
                                    .and_then(|v| v.extract())
                                    .or_else(|_| tc_item.get_item("name").and_then(|v| v.extract()))
                                    .unwrap_or_default();
                                let args_val: serde_json::Value = if let Ok(args) = tc_item
                                    .getattr("arguments")
                                    .or_else(|_| tc_item.get_item("arguments"))
                                {
                                    depythonize(&args).unwrap_or(serde_json::Value::Object(
                                        serde_json::Map::new(),
                                    ))
                                } else {
                                    serde_json::Value::Object(serde_json::Map::new())
                                };
                                c_vec.push(CoreToolCall {
                                    id,
                                    name: tname,
                                    arguments: args_val,
                                });
                            }
                            if !c_vec.is_empty() {
                                calls = Some(c_vec);
                            }
                        }
                    }
                    list.push(CoreChatMessage {
                        role,
                        content,
                        name,
                        tool_calls: calls,
                        tool_call_id,
                    });
                }
                Some(list)
            } else {
                None
            }
        } else {
            None
        };

        let runner = self.runner.clone();
        let cancellation = cancellation_token
            .map(|token| token.borrow(py).inner.clone())
            .unwrap_or_default();
        let registered_cancellation = cancellation.clone();
        let res = py.detach(move || {
            crate::register_active_run_cancellation(registered_cancellation);
            let result = block_on_sync(async move {
                runner
                    .run_with_history_events_typed(
                        trace_id,
                        system_prompt,
                        user_prompt,
                        history_vec,
                        session_id,
                        None,
                        Some(cancellation),
                        checkpoint,
                        trace_context,
                    )
                    .await
            })
            .map_err(ish_core::runner::CoreRunnerError::Other)
            .and_then(|result| result);
            crate::unregister_active_run_cancellation();
            result
        });

        if let Ok(mut lock) = self.shared_err.lock() {
            if let Some(err) = lock.take() {
                return Err(err);
            }
        }

        match res {
            Ok(agent_res) => {
                let usage_json = serde_json::to_value(&agent_res.model_usages)
                    .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
                let res_json = serde_json::to_value(&agent_res)
                    .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
                let py_res = pythonize(py, &res_json)?;
                let dict = py_res.cast::<PyDict>()?.clone();
                dict.set_item("_model_usages", pythonize(py, &usage_json)?)?;
                Ok(dict)
            }
            Err(err) => Err(runner_error_to_pyerr_typed(py, err)),
        }
    }

    #[pyo3(signature = (trace_id, system_prompt, user_prompt, on_event, existing_history_json=None, cancellation_token=None, session_id=None, checkpoint_run_id=None, resume_checkpoint=false, execution_fingerprint=None, trace_context_json=None))]
    pub fn stream_sync<'py>(
        &self,
        py: Python<'py>,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        on_event: Py<PyAny>,
        existing_history_json: Option<String>,
        cancellation_token: Option<Py<PyCancellationToken>>,
        session_id: Option<String>,
        checkpoint_run_id: Option<String>,
        resume_checkpoint: bool,
        execution_fingerprint: Option<String>,
        trace_context_json: Option<&str>,
    ) -> PyResult<Bound<'py, PyDict>> {
        if !self.allow_event_loop_sync {
            ensure_not_running_asyncio_loop(py, "NativeRunner.stream_sync")?;
        }
        let trace_context = parse_native_trace_context(trace_context_json)?;
        ish_core::ffi::validate_runner_checkpoint_controls(
            checkpoint_run_id.as_deref(),
            resume_checkpoint,
            execution_fingerprint.as_deref(),
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let checkpoint = match checkpoint_run_id {
            Some(run_id) => Some(CoreRunnerCheckpointOptions {
                run_id,
                resume: resume_checkpoint,
                execution_fingerprint: execution_fingerprint.ok_or_else(|| pyo3::exceptions::PyValueError::new_err("execution_fingerprint is required with checkpoint_run_id"))?,
            }),
            None if resume_checkpoint || execution_fingerprint.is_some() => return Err(pyo3::exceptions::PyValueError::new_err("checkpoint_run_id is required when resume_checkpoint or execution_fingerprint is set")),
            None => None,
        };
        if let Ok(mut lock) = self.shared_err.lock() {
            *lock = None;
        }
        let history: Option<Vec<CoreChatMessage>> = existing_history_json
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let runner = self.runner.clone();
        let shared_err = self.shared_err.clone();
        let cancellation = cancellation_token
            .map(|token| token.borrow(py).inner.clone())
            .unwrap_or_default();
        let callback_cancellation = cancellation.clone();
        let res = py.detach(move || {
            let mut emit = |event: ish_core::types::StreamEvent| {
                let event_json = serde_json::to_value(event).unwrap_or(serde_json::Value::Null);
                Python::attach(|py| {
                    if let Ok(arg) = pythonize(py, &event_json) {
                        if let Err(err) = on_event.call1(py, (arg,)) {
                            if let Ok(mut lock) = shared_err.lock() {
                                *lock = Some(err);
                            }
                            // Stop model/tool execution as soon as the host event
                            // consumer fails. The original Python exception is
                            // re-raised after the Rust future exits.
                            callback_cancellation.cancel();
                        }
                    }
                });
            };
            block_on_sync(async move {
                runner
                    .run_with_history_events_typed(
                        trace_id,
                        system_prompt,
                        user_prompt,
                        history,
                        session_id,
                        Some(&mut emit),
                        Some(cancellation),
                        checkpoint,
                        trace_context,
                    )
                    .await
            })
            .map_err(ish_core::runner::CoreRunnerError::Other)
            .and_then(|result| result)
        });

        if let Ok(mut lock) = self.shared_err.lock() {
            if let Some(err) = lock.take() {
                return Err(err);
            }
        }
        match res {
            Ok(agent_res) => {
                let usage_json = serde_json::to_value(&agent_res.model_usages)
                    .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
                let value = serde_json::to_value(&agent_res)
                    .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
                let py_value = pythonize(py, &value)?;
                let dict = py_value.cast::<PyDict>()?.clone();
                dict.set_item("_model_usages", pythonize(py, &usage_json)?)?;
                Ok(dict)
            }
            Err(err) => Err(runner_error_to_pyerr_typed(py, err)),
        }
    }
}

#[cfg(test)]
mod model_timeout_override_tests {
    use super::apply_model_timeout_override;
    use serde_json::json;

    #[test]
    fn timeout_override_only_changes_single_provider_configuration() {
        let mut single = json!({"provider": "openai_chat", "model": "gpt-4o-mini"});
        apply_model_timeout_override(&mut single, Some(7.5));
        assert_eq!(single["timeout"], 7.5);

        let mut default = json!({});
        apply_model_timeout_override(&mut default, Some(4.0));
        assert_eq!(default, json!({"timeout": 4.0}));

        let mut cascade = json!({"providers": [{"model": "a", "timeout": 120.0}]});
        let cascade_before = cascade.clone();
        apply_model_timeout_override(&mut cascade, Some(4.0));
        assert_eq!(cascade, cascade_before);

        let mut unrelated = json!({"provider_options": {"model": "a"}});
        let unrelated_before = unrelated.clone();
        apply_model_timeout_override(&mut unrelated, Some(4.0));
        assert_eq!(unrelated, unrelated_before);
    }

    #[test]
    fn absent_timeout_does_not_change_provider_configuration() {
        let mut config = json!({"provider": "openai_chat", "model": "gpt-4o-mini"});
        let before = config.clone();
        apply_model_timeout_override(&mut config, None);
        assert_eq!(config, before);
    }
}

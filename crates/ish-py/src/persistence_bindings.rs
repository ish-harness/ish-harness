use crate::{workflow_bindings::PyStepFn, workflow_runtime};
use async_trait::async_trait;
use ish_core::persistence::{
    parse_persistence_usize, parse_sqlite_dsn, sqlite_path_is_memory,
    SqliteWalLogger as CoreWalLogger, StorageConnector as CoreStorageConnector, MAX_LIST_LIMIT,
};
use ish_workflows::graph::{GraphStepHandler, WorkflowGraph};
use ish_workflows::{WorkflowSequenceHandler, WorkflowSequenceStep};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyInt, PyTuple};
use pythonize::pythonize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{SystemTime, UNIX_EPOCH};

fn persistence_usize(value: &Bound<'_, PyAny>, field: &str) -> PyResult<usize> {
    let value = value
        .cast::<PyInt>()
        .ok()
        .filter(|value| !value.is_instance_of::<PyBool>())
        .and_then(|value| value.extract::<u64>().ok());
    parse_persistence_usize(value, field).map_err(pyo3::exceptions::PyValueError::new_err)
}

fn unix_now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

type StepSnapshotTuple = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    f64,
);
type WorkflowStepClaimTuple = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    f64,
);
type SessionMessageTuple = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);
type TraceTuple = (
    String,
    String,
    String,
    Option<String>,
    Option<f64>,
    Option<f64>,
);
type SpanTuple = (String, String, Option<String>, String, Option<String>, f64);
type SpanWithParentTuple = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    f64,
);

// 6. NativeSqliteWalLogger
#[pyclass(name = "NativeSqliteWalLogger")]
pub struct PySqliteWalLogger {
    pub(super) inner: CoreWalLogger,
    db_path: Option<PathBuf>,
    connector: Option<Arc<PythonStorageConnector>>,
    registry_handle: String,
}

fn register_logger(logger: &CoreWalLogger) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_PYTHON_PERSISTENCE_HANDLE: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_PYTHON_PERSISTENCE_HANDLE.fetch_add(1, Ordering::Relaxed);
    let handle = format!("wal_py_{id}");
    ish_core::ffi::global_registry()
        .persistence
        .insert(handle.clone(), logger.clone());
    handle
}

struct PythonStorageConnector {
    object: Py<PyAny>,
    loop_state: AsyncLoopState,
}

type AsyncLoopState = Arc<Mutex<Option<(Py<PyAny>, ThreadId)>>>;

impl PythonStorageConnector {
    fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, String> {
        Python::attach(|py| {
            let args = args
                .iter()
                .map(|value| pythonize(py, value).map_err(|error| error.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let args = PyTuple::new(py, args).map_err(|error| error.to_string())?;
            let result = self
                .object
                .bind(py)
                .call_method1(method, args)
                .map_err(|error| error.to_string())?;
            if result.hasattr("__await__").unwrap_or(false) {
                let loop_state = self.loop_state.lock().unwrap();
                if let Some((event_loop, owner_thread)) = loop_state.as_ref() {
                    if *owner_thread == std::thread::current().id() {
                        let _ = result.call_method0("close");
                        return Err("async StorageConnector methods cannot be called synchronously on the running asyncio event-loop thread".into());
                    }
                    let asyncio = py.import("asyncio").map_err(|error| error.to_string())?;
                    let future = asyncio
                        .call_method1(
                            "run_coroutine_threadsafe",
                            (result, event_loop.clone_ref(py)),
                        )
                        .map_err(|error| error.to_string())?;
                    let result = future
                        .call_method0("result")
                        .map_err(|error| error.to_string())?;
                    return pythonize::depythonize(&result).map_err(|error| error.to_string());
                }
                let result = py
                    .import("asyncio")
                    .and_then(|asyncio| asyncio.call_method1("run", (result,)))
                    .map_err(|error| error.to_string())?;
                return pythonize::depythonize(&result).map_err(|error| error.to_string());
            }
            pythonize::depythonize(&result).map_err(|error| error.to_string())
        })
    }
}

impl PythonStorageConnector {
    fn bind_loop(&self, loop_object: Py<PyAny>) {
        *self.loop_state.lock().unwrap() = Some((loop_object, std::thread::current().id()));
    }
}

impl CoreStorageConnector for PythonStorageConnector {
    fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
        let value = self.call(
            "get",
            vec![Value::String(collection.into()), Value::String(key.into())],
        )?;
        if value.is_null() {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }
    fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
        self.call(
            "put",
            vec![
                Value::String(collection.into()),
                Value::String(key.into()),
                record,
            ],
        )
        .map(|_| ())
    }
    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        self.call(
            "put_if",
            vec![
                Value::String(collection.into()),
                Value::String(key.into()),
                record,
                serde_json::to_value(expected_revision).unwrap_or(Value::Null),
            ],
        )?
        .as_bool()
        .ok_or_else(|| "StorageConnector.put_if must return bool".into())
    }
    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, String> {
        self.call(
            "query",
            vec![
                Value::String(collection.into()),
                serde_json::to_value(filters).map_err(|error| error.to_string())?,
                serde_json::to_value(order_by).unwrap_or(Value::Null),
                Value::Bool(descending),
                serde_json::to_value(limit).unwrap_or(Value::Null),
            ],
        )?
        .as_array()
        .cloned()
        .ok_or_else(|| "StorageConnector.query must return a list".into())
    }
    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        self.call(
            "delete",
            vec![Value::String(collection.into()), Value::String(key.into())],
        )?
        .as_bool()
        .ok_or_else(|| "StorageConnector.delete must return bool".into())
    }
}

struct PythonGraphStepHandler {
    callback: Py<PyAny>,
}

#[async_trait]
impl GraphStepHandler for PythonGraphStepHandler {
    async fn execute(&self, handler: &str, state: Value) -> Result<Value, String> {
        let callback = Python::attach(|py| self.callback.clone_ref(py));
        let handler = handler.to_string();
        tokio::task::spawn_blocking(move || {
            Python::attach(|py| {
                let handler = pythonize(py, &handler).map_err(|error| error.to_string())?;
                let state = pythonize(py, &state).map_err(|error| error.to_string())?;
                let result = callback
                    .bind(py)
                    .call1((handler, state))
                    .map_err(|error| error.to_string())?;
                let result = if result.hasattr("__await__").unwrap_or(false) {
                    py.import("asyncio")
                        .and_then(|asyncio| asyncio.call_method1("run", (result,)))
                        .map_err(|error| error.to_string())?
                } else {
                    result
                };
                pythonize::depythonize(&result).map_err(|error| error.to_string())
            })
        })
        .await
        .map_err(|error| format!("workflow Python callback task failed: {error}"))?
    }
}

struct PythonWorkflowSequenceHandler {
    callback: Py<PyAny>,
}

#[async_trait]
impl WorkflowSequenceHandler for PythonWorkflowSequenceHandler {
    async fn execute(&self, handler_id: &str, state: Value) -> Result<Value, String> {
        let callback = Python::attach(|py| self.callback.clone_ref(py));
        let handler_id = handler_id.to_string();
        tokio::task::spawn_blocking(move || {
            Python::attach(|py| {
                let handler_id = pythonize(py, &handler_id).map_err(|error| error.to_string())?;
                let state = pythonize(py, &state).map_err(|error| error.to_string())?;
                let result = callback
                    .bind(py)
                    .call1((handler_id, state))
                    .map_err(|error| error.to_string())?;
                if result.hasattr("__await__").unwrap_or(false) {
                    return Err(
                        "workflow sequence callback bridge returned an unresolved awaitable".into(),
                    );
                }
                pythonize::depythonize(&result).map_err(|error| error.to_string())
            })
        })
        .await
        .map_err(|error| format!("workflow Python sequence callback task failed: {error}"))?
    }
}

#[pyfunction]
#[pyo3(signature = (workflow_id, initial_state_json, steps_json, persistence_handle, callback, cancellation_token=None))]
pub fn workflow_sequence_run_py(
    py: Python<'_>,
    workflow_id: &str,
    initial_state_json: &str,
    steps_json: &str,
    persistence_handle: &str,
    callback: Py<PyAny>,
    cancellation_token: Option<PyRef<'_, crate::PyCancellationToken>>,
) -> PyResult<String> {
    let steps: Vec<WorkflowSequenceStep> = serde_json::from_str(steps_json).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid workflow sequence: {error}"))
    })?;
    let state: Value = serde_json::from_str(initial_state_json).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid workflow sequence state: {error}"))
    })?;
    let registry = ish_core::ffi::global_registry();
    let store: Arc<dyn ish_workflows::DurableStepStore> = if let Some(store) =
        registry.workflow_stores.get(persistence_handle)
    {
        store.clone()
    } else {
        Arc::new(
            registry
                .persistence
                .get(persistence_handle)
                .ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err("Invalid workflow persistence handle")
                })?
                .clone(),
        )
    };
    let workflow_id = workflow_id.to_string();
    let handler = PythonWorkflowSequenceHandler { callback };
    let cancellation = cancellation_token.as_ref().map(|token| token.clone_inner());
    let outcome = py
        .detach(move || {
            workflow_runtime()?.block_on(ish_workflows::run_sequence_cancelable(
                store.as_ref(),
                &workflow_id,
                state,
                &steps,
                &handler,
                cancellation,
            ))
        })
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
    serde_json::to_string(&outcome)
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
}

#[pyfunction]
pub fn workflow_graph_run_py(
    py: Python<'_>,
    graph_json: &str,
    workflow_id: &str,
    initial_state_json: &str,
    persistence: PyRef<'_, PySqliteWalLogger>,
    callback: Py<PyAny>,
) -> PyResult<String> {
    let graph: WorkflowGraph = serde_json::from_str(graph_json).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid workflow graph: {error}"))
    })?;
    let state: Value = serde_json::from_str(initial_state_json).map_err(|error| {
        pyo3::exceptions::PyValueError::new_err(format!("Invalid initial state: {error}"))
    })?;
    let logger = persistence.inner.clone();
    let workflow_id = workflow_id.to_string();
    let handler = PythonGraphStepHandler { callback };
    let outcome = py
        .detach(move || {
            crate::workflow_runtime()?.block_on(graph.run(&logger, &workflow_id, state, &handler))
        })
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
    serde_json::to_string(&outcome)
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
}

#[pymethods]
impl PySqliteWalLogger {
    #[staticmethod]
    pub fn path_is_memory(path: Option<&str>) -> PyResult<bool> {
        sqlite_path_is_memory(path).map_err(pyo3::exceptions::PyNotImplementedError::new_err)
    }

    #[staticmethod]
    #[pyo3(signature = (connector, mode=None, capacity=None, policy=None))]
    pub fn from_connector(
        connector: Py<PyAny>,
        mode: Option<&str>,
        capacity: Option<&Bound<'_, PyAny>>,
        policy: Option<&str>,
    ) -> PyResult<Self> {
        let capacity = capacity
            .map(|value| persistence_usize(value, "capacity"))
            .transpose()?;
        let (wal_mode, capacity, overflow_policy) =
            CoreWalLogger::normalize_options(mode, capacity, policy)
                .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let loop_state = Arc::new(Mutex::new(None));
        let connector_impl = Arc::new(PythonStorageConnector {
            object: connector,
            loop_state,
        });
        let connector: ish_core::persistence::SharedStorageConnector = connector_impl.clone();
        let inner = CoreWalLogger::from_connector(connector, wal_mode, capacity, overflow_policy);
        let registry_handle = register_logger(&inner);
        Ok(Self {
            inner,
            db_path: None,
            connector: Some(connector_impl),
            registry_handle,
        })
    }

    #[new]
    #[pyo3(signature = (path=None, mode=None, capacity=None, policy=None))]
    pub fn new(
        path: Option<String>,
        mode: Option<&str>,
        capacity: Option<&Bound<'_, PyAny>>,
        policy: Option<&str>,
    ) -> PyResult<Self> {
        let capacity = capacity
            .map(|value| persistence_usize(value, "capacity"))
            .transpose()?;
        let path = path
            .as_deref()
            .map(parse_sqlite_dsn)
            .transpose()
            .map_err(pyo3::exceptions::PyNotImplementedError::new_err)?
            .and_then(|(_, path)| path);
        let (wal_mode, capacity, overflow_policy) =
            CoreWalLogger::normalize_options(mode, capacity, policy)
                .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let (logger, db_path) = CoreWalLogger::open_sqlite_path(
            path.as_deref(),
            mode.map(|_| wal_mode),
            capacity,
            overflow_policy,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let registry_handle = register_logger(&logger);
        Ok(Self {
            inner: logger,
            db_path,
            connector: None,
            registry_handle,
        })
    }

    #[getter]
    pub fn handle(&self) -> &str {
        &self.registry_handle
    }

    #[getter]
    pub fn db_path(&self) -> Option<&OsStr> {
        self.db_path.as_deref().map(Path::as_os_str)
    }

    pub fn set_diagnostic_capacity(&self, capacity: usize) -> PyResult<()> {
        self.inner
            .set_diagnostic_capacity(capacity)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn record_diagnostic(
        &self,
        operation: &str,
        error_type: &str,
        message: &str,
        timestamp: f64,
    ) {
        self.inner
            .record_diagnostic(operation, error_type, message, timestamp);
    }

    pub fn diagnostics_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.diagnostics())
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    pub fn clear_diagnostics(&self) {
        self.inner.clear_diagnostics();
    }

    pub fn record_commit_latency(&self, elapsed_ms: f64) -> PyResult<()> {
        self.inner
            .record_commit_latency(elapsed_ms)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn commit_latency_percentiles_json(&self) -> String {
        self.inner.commit_latency_percentiles().to_string()
    }

    pub fn commit_latency_samples_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.commit_latency_samples())
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    pub fn close(&self) -> PyResult<()> {
        let registry = ish_core::ffi::global_registry();
        if let Some(logger) = registry.persistence.get(&self.registry_handle) {
            logger
                .flush()
                .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
        }
        registry.persistence.remove(&self.registry_handle);
        Ok(())
    }

    pub fn _bind_asyncio_loop(&self, loop_object: Py<PyAny>) {
        if let Some(connector) = &self.connector {
            connector.bind_loop(loop_object);
        }
    }

    /// Read and verify the latest durable runner checkpoint for a run.
    pub fn get_runner_checkpoint_json(&self, run_id: &str) -> PyResult<Option<String>> {
        let checkpoint = self
            .inner
            .get_runner_checkpoint(run_id)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        checkpoint
            .map(|record| {
                serde_json::to_string(&record)
                    .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
            })
            .transpose()
    }

    /// Reconcile an uncertain checkpoint using Rust's revision/sequence checks.
    pub fn reconcile_runner_checkpoint_json(
        &self,
        run_id: &str,
        expected_revision: u64,
        sequence: u64,
        state_json: &str,
    ) -> PyResult<String> {
        let updated_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        let checkpoint = self
            .inner
            .reconcile_runner_checkpoint(
                run_id,
                expected_revision,
                sequence,
                state_json,
                updated_at,
            )
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        serde_json::to_string(&checkpoint)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    /// Plan and atomically claim an approval resume using the shared Rust coordinator.
    #[pyo3(signature = (snapshot_id, expected_revision=None, approved=true, feedback=None))]
    pub fn begin_approval_resume(
        &self,
        snapshot_id: &str,
        expected_revision: Option<i64>,
        approved: bool,
        feedback: Option<&str>,
    ) -> PyResult<String> {
        let session = ish_core::engine::approval_resume::ApprovalResumeSession::begin(
            self.inner.clone(),
            snapshot_id,
            expected_revision,
            approved,
            feedback,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        serde_json::to_string(&serde_json::json!({
            "snapshot": session.snapshot,
            "plan": session.plan,
            "revision": session.revision,
            "claim_token": session.claim_token,
        }))
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    /// Inspect snapshot revision and environment drift before a resume claim is made.
    #[pyo3(signature = (snapshot_id, verify_environment=true, on_drift="warn", base_dir="."))]
    pub fn inspect_approval_resume(
        &self,
        snapshot_id: &str,
        verify_environment: bool,
        on_drift: &str,
        base_dir: &str,
    ) -> PyResult<String> {
        let inspection = ish_core::engine::approval_resume::ApprovalResumeSession::inspect(
            &self.inner,
            snapshot_id,
            verify_environment,
            on_drift,
            base_dir,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        serde_json::to_string(&inspection)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    /// Save resumed history using Rust's validated plan fields and revision-bound claim.
    pub fn save_approval_resume_progress(
        &self,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
        approved: bool,
        history_json: &str,
    ) -> PyResult<Option<i64>> {
        let history = serde_json::from_str::<Vec<ish_core::types::ChatMessage>>(history_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        ish_core::engine::approval_resume::ApprovalResumeSession::save_claimed_progress(
            &self.inner,
            snapshot_id,
            expected_revision,
            claim_token,
            approved,
            &history,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// Persist a follow-on approval and complete its predecessor atomically in Rust.
    pub fn persist_approval_reapproval(
        &self,
        previous_snapshot_id: &str,
        claim_token: &str,
        snapshot_id: &str,
        trace_id: &str,
        history_json: &str,
        action_json: &str,
        source_data_json: &str,
        inherited_source_data_json: &str,
    ) -> PyResult<String> {
        let mut history =
            serde_json::from_str::<Vec<ish_core::types::ChatMessage>>(history_json)
                .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let action = serde_json::from_str::<ish_core::types::ToolCall>(action_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let source_data = serde_json::from_str(source_data_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let inherited_source_data = serde_json::from_str(inherited_source_data_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        ish_core::engine::approval_resume::persist_reapproval(
            &self.inner,
            previous_snapshot_id,
            claim_token,
            Some(snapshot_id),
            trace_id,
            &mut history,
            action,
            source_data,
            inherited_source_data,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    pub fn wal_mode(&self) -> String {
        format!("{:?}", self.inner.wal_mode())
    }

    pub fn flush(&self) -> PyResult<u64> {
        self.inner
            .flush()
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (seq, timeout_ms=None))]
    pub fn await_durable_ack(&self, seq: u64, timeout_ms: Option<f64>) -> PyResult<()> {
        let dur = timeout_ms.map(|ms| std::time::Duration::from_secs_f64(ms / 1000.0));
        self.inner
            .await_durable_ack(seq, dur)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn ring_buffer_stats(&self) -> (u64, u64, usize, usize) {
        self.inner.ring_buffer_stats()
    }

    #[pyo3(signature = (run_id, artifact_json, created_at=None))]
    pub fn save_eval_run(
        &self,
        run_id: &str,
        artifact_json: &str,
        created_at: Option<f64>,
    ) -> PyResult<()> {
        let created_at = created_at.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(0.0)
        });
        self.inner
            .save_eval_run(run_id, artifact_json, created_at)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn claim_eval_run(&self, run_id: &str) -> PyResult<()> {
        let claimed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        self.inner
            .claim_eval_run(run_id, claimed_at)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn release_eval_run_claim(&self, run_id: &str) -> PyResult<bool> {
        self.inner
            .release_eval_run_claim(run_id)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyo3(signature = (run_id, artifact_json, created_at=None))]
    pub fn save_claimed_eval_run(
        &self,
        run_id: &str,
        artifact_json: &str,
        created_at: Option<f64>,
    ) -> PyResult<String> {
        let created_at = created_at.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(0.0)
        });
        self.inner
            .save_claimed_eval_run(run_id, artifact_json, created_at)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn get_eval_run(&self, run_id: &str) -> PyResult<Option<String>> {
        self.inner
            .get_eval_run(run_id)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    #[pyo3(signature = (limit=100))]
    pub fn list_eval_runs(&self, limit: usize) -> PyResult<String> {
        let runs = self
            .inner
            .list_eval_runs(limit)
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        serde_json::to_string(&runs)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    #[pyo3(signature = (intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier="StableIdempotency"))]
    pub fn persist_intent(
        &self,
        intent_id: &str,
        step_id: &str,
        idempotency_key: &str,
        tool_name: &str,
        arguments_json: &str,
        capability_tier: &str,
    ) -> PyResult<u64> {
        let cap = match capability_tier {
            "StableIdempotency" => ish_core::CapabilityTier::StableIdempotency,
            "StatusLookup" => ish_core::CapabilityTier::StatusLookup,
            _ => ish_core::CapabilityTier::Neither,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let intent = ish_core::SideEffectIntent {
            intent_id: intent_id.to_string(),
            step_id: step_id.to_string(),
            idempotency_key: idempotency_key.to_string(),
            tool_name: tool_name.to_string(),
            arguments_json: arguments_json.to_string(),
            capability_tier: cap,
            status: ish_core::SideEffectStatus::PendingIntent,
            created_at: now,
            updated_at: now,
            result_json: None,
            error_message: None,
        };
        self.inner
            .persist_intent(&intent)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    /// Atomically claim an irreversible side-effect intent using Rust policy.
    pub fn claim_irreversible_intent(&self, intent_json: &str) -> PyResult<String> {
        let intent: ish_core::SideEffectIntent = serde_json::from_str(intent_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let completed_result = self
            .inner
            .claim_irreversible_intent(&intent)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
        serde_json::to_string(&serde_json::json!({
            "claimed": completed_result.is_none(),
            "completed_result_json": completed_result,
        }))
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    #[pyo3(signature = (intent_id, status, result_json=None, error=None))]
    pub fn update_intent_status(
        &self,
        intent_id: &str,
        status: &str,
        result_json: Option<&str>,
        error: Option<&str>,
    ) -> PyResult<u64> {
        let st = match status {
            "PendingIntent" => ish_core::SideEffectStatus::PendingIntent,
            "CommittedIntent" => ish_core::SideEffectStatus::CommittedIntent,
            "Executed" => ish_core::SideEffectStatus::Executed,
            "Completed" => ish_core::SideEffectStatus::Completed,
            "Failed" => ish_core::SideEffectStatus::Failed,
            _ => ish_core::SideEffectStatus::ManualReconciliationRequired,
        };
        self.inner
            .update_intent_status(intent_id, st, result_json, error)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn get_intent<'py>(
        &self,
        py: Python<'py>,
        intent_id: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let opt = self
            .inner
            .get_intent(intent_id)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        if let Some(i) = opt {
            let dict = PyDict::new(py);
            dict.set_item("intent_id", i.intent_id)?;
            dict.set_item("step_id", i.step_id)?;
            dict.set_item("idempotency_key", i.idempotency_key)?;
            dict.set_item("tool_name", i.tool_name)?;
            dict.set_item("arguments_json", i.arguments_json)?;
            dict.set_item("capability_tier", format!("{:?}", i.capability_tier))?;
            dict.set_item("status", format!("{:?}", i.status))?;
            dict.set_item("created_at", i.created_at)?;
            dict.set_item("updated_at", i.updated_at)?;
            dict.set_item("result_json", i.result_json)?;
            dict.set_item("error_message", i.error_message)?;
            Ok(Some(dict))
        } else {
            Ok(None)
        }
    }

    pub fn get_intent_by_idempotency_key<'py>(
        &self,
        py: Python<'py>,
        key: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let opt = self
            .inner
            .get_intent_by_idempotency_key(key)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        if let Some(i) = opt {
            let dict = PyDict::new(py);
            dict.set_item("intent_id", i.intent_id)?;
            dict.set_item("step_id", i.step_id)?;
            dict.set_item("idempotency_key", i.idempotency_key)?;
            dict.set_item("tool_name", i.tool_name)?;
            dict.set_item("arguments_json", i.arguments_json)?;
            dict.set_item("capability_tier", format!("{:?}", i.capability_tier))?;
            dict.set_item("status", format!("{:?}", i.status))?;
            dict.set_item("created_at", i.created_at)?;
            dict.set_item("updated_at", i.updated_at)?;
            dict.set_item("result_json", i.result_json)?;
            dict.set_item("error_message", i.error_message)?;
            Ok(Some(dict))
        } else {
            Ok(None)
        }
    }

    /// Run a synchronous language-binding callback through the Rust durable
    /// side-effect state machine. The callback receives serialized arguments
    /// and must return a serialized result.
    #[pyo3(signature = (intent_id, step_id, idempotency_key, tool_name, arguments_json, capability_tier, execute_fn, status_fn=None))]
    pub fn execute_transactional_side_effect_sync(
        &self,
        py: Python<'_>,
        intent_id: String,
        step_id: String,
        idempotency_key: String,
        tool_name: String,
        arguments_json: String,
        capability_tier: &str,
        execute_fn: Py<PyAny>,
        status_fn: Option<Py<PyAny>>,
    ) -> PyResult<String> {
        let tier = match capability_tier {
            "StableIdempotency" => ish_core::CapabilityTier::StableIdempotency,
            "StatusLookup" => ish_core::CapabilityTier::StatusLookup,
            _ => ish_core::CapabilityTier::Neither,
        };
        let logger = self.inner.clone();
        py.detach(move || {
            let mut intent = ish_core::SideEffectIntent::pending(
                intent_id,
                step_id,
                idempotency_key,
                tool_name,
                arguments_json,
                tier,
            );
            let execute_tool = |serialized_arguments: &str| {
                Python::attach(|py| {
                    execute_fn
                        .bind(py)
                        .call1((serialized_arguments,))
                        .and_then(|result| result.extract::<String>())
                        .map_err(|error| error.to_string())
                })
            };
            if let Some(status_fn) = status_fn {
                logger.execute_transactional_side_effect(
                    &mut intent,
                    execute_tool,
                    Some(|key: &str| {
                        Python::attach(|py| {
                            status_fn
                                .bind(py)
                                .call1((key,))
                                .and_then(|result| result.extract::<Option<String>>())
                                .map_err(|error| error.to_string())
                        })
                    }),
                )
            } else {
                logger.execute_transactional_side_effect(
                    &mut intent,
                    execute_tool,
                    None::<fn(&str) -> Result<Option<String>, String>>,
                )
            }
        })
        .map_err(|error| match error {
            ish_core::DurabilityError::ManualReconciliationRequired {
                intent_id,
                idempotency_key,
            } => pyo3::exceptions::PyRuntimeError::new_err(format!(
                "ManualReconciliationRequired: intent '{intent_id}' with key '{idempotency_key}' requires manual reconciliation."
            )),
            other => pyo3::exceptions::PyRuntimeError::new_err(other.to_string()),
        })
    }

    #[pyo3(signature = (workflow_id, step_name, step_key, input_json, requires_approval=false))]
    pub fn prepare_host_callback_step(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: &str,
        input_json: &str,
        requires_approval: bool,
    ) -> PyResult<String> {
        let input: serde_json::Value = serde_json::from_str(input_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let prepared = ish_workflows::prepare_durable_step(
            &self.inner,
            workflow_id,
            step_name,
            step_key,
            input,
            requires_approval,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        serde_json::to_string(&prepared)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    #[pyo3(signature = (workflow_id, step_name, step_key, input_json, status, output_json=None, error=None, duration_ms=0.0))]
    pub fn finish_host_callback_step(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: &str,
        input_json: &str,
        status: &str,
        output_json: Option<&str>,
        error: Option<&str>,
        duration_ms: f64,
    ) -> PyResult<String> {
        let input: serde_json::Value = serde_json::from_str(input_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let result = match status {
            "completed" => serde_json::from_str(output_json.ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(
                    "completed workflow callback requires output_json",
                )
            })?)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            .map(Ok),
            "failed" => Ok(Err(error.unwrap_or("workflow callback failed").to_string())),
            _ => Err(pyo3::exceptions::PyValueError::new_err(
                "workflow callback status must be completed or failed",
            )),
        }?;
        let outcome = ish_workflows::finish_durable_step(
            &self.inner,
            workflow_id,
            step_name,
            step_key,
            &input,
            result,
            duration_ms,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        serde_json::to_string(&outcome)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    #[pyo3(signature = (trace_id, agent_name="agent", prompt="", start_time=None))]
    pub fn start_trace(
        &self,
        trace_id: &str,
        agent_name: &str,
        prompt: &str,
        start_time: Option<f64>,
    ) -> PyResult<()> {
        self.inner
            .start_trace(
                trace_id,
                agent_name,
                prompt,
                start_time.unwrap_or_else(unix_now_seconds),
            )
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (trace_id, end_time=None, status="completed"))]
    pub fn finish_trace(
        &self,
        trace_id: &str,
        end_time: Option<f64>,
        status: &str,
    ) -> PyResult<()> {
        self.inner
            .finish_trace(trace_id, end_time.unwrap_or_else(unix_now_seconds), status)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (snapshot_id, payload_json, updated_at=None))]
    pub fn save_snapshot(
        &self,
        snapshot_id: &str,
        payload_json: &str,
        updated_at: Option<f64>,
    ) -> PyResult<()> {
        self.inner
            .save_snapshot(
                snapshot_id,
                payload_json,
                updated_at.unwrap_or_else(unix_now_seconds),
            )
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn get_snapshot(&self, snapshot_id: &str) -> PyResult<Option<String>> {
        self.inner
            .get_snapshot(snapshot_id)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (snapshot_id, expected_revision, claim_token, payload_json, updated_at=None))]
    pub fn save_snapshot_claimed(
        &self,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
        payload_json: &str,
        updated_at: Option<f64>,
    ) -> PyResult<Option<i64>> {
        self.inner
            .save_snapshot_claimed(
                snapshot_id,
                expected_revision,
                claim_token,
                payload_json,
                updated_at.unwrap_or_else(unix_now_seconds),
            )
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn get_snapshot_with_revision(&self, snapshot_id: &str) -> PyResult<Option<(String, i64)>> {
        self.inner
            .get_snapshot_with_revision(snapshot_id)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn claim_approval_resume(
        &self,
        snapshot_id: &str,
        expected_revision: i64,
        claim_token: &str,
    ) -> PyResult<bool> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        self.inner
            .claim_approval_resume(snapshot_id, expected_revision, claim_token, now)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn finish_approval_resume(
        &self,
        snapshot_id: &str,
        claim_token: &str,
        status: &str,
    ) -> PyResult<bool> {
        if !matches!(status, "completed" | "uncertain") {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "status must be completed or uncertain",
            ));
        }
        ish_core::engine::approval_resume::ApprovalResumeSession::finish_claim(
            &self.inner,
            snapshot_id,
            claim_token,
            status,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    pub fn get_approval_resume_claim(&self, snapshot_id: &str) -> PyResult<Option<(String, f64)>> {
        self.inner
            .get_approval_resume_claim(snapshot_id)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn reconcile_approval_resume(
        &self,
        snapshot_id: &str,
        resolution: &str,
        process_stopped: bool,
        safe_to_retry: bool,
    ) -> PyResult<bool> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        self.inner
            .reconcile_approval_resume(snapshot_id, resolution, process_stopped, safe_to_retry, now)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (workflow_id, step_name, step_key, input_json, handler, requires_approval=false, retries=0, backoff_seconds=0.5, backoff_factor=2.0))]
    pub fn run_durable_step<'py>(
        &self,
        py: Python<'py>,
        workflow_id: String,
        step_name: String,
        step_key: String,
        input_json: String,
        handler: Py<PyAny>,
        requires_approval: bool,
        retries: usize,
        backoff_seconds: f64,
        backoff_factor: f64,
    ) -> PyResult<Bound<'py, PyDict>> {
        let input: serde_json::Value = serde_json::from_str(&input_json)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let runtime = workflow_runtime().map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let logger = self.inner.clone();
        let step_handler = PyStepFn { handler };
        let result = py.detach(move || {
            runtime.block_on(ish_workflows::run_durable_step(
                &logger,
                &workflow_id,
                &step_name,
                &step_key,
                input,
                requires_approval,
                retries,
                backoff_seconds,
                backoff_factor,
                &step_handler,
            ))
        });
        let outcome = result.map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
        let value = serde_json::to_value(outcome)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        let py_value = pythonize(py, &value)?;
        Ok(py_value.cast::<PyDict>()?.clone())
    }

    #[pyo3(signature = (snapshot_id, workflow_id, step_name, step_key=None, status="completed", input_json=None, output_json=None, error=None, duration_ms=0.0, created_at=None))]
    pub fn save_step_snapshot(
        &self,
        snapshot_id: &str,
        workflow_id: &str,
        step_name: &str,
        step_key: Option<&str>,
        status: &str,
        input_json: Option<&str>,
        output_json: Option<&str>,
        error: Option<&str>,
        duration_ms: f64,
        created_at: Option<f64>,
    ) -> PyResult<()> {
        self.inner
            .save_step_snapshot(
                snapshot_id,
                workflow_id,
                step_name,
                step_key,
                status,
                input_json,
                output_json,
                error,
                duration_ms,
                created_at.unwrap_or_else(unix_now_seconds),
            )
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (snapshot_id, feedback=None))]
    pub fn reject_workflow_step(&self, snapshot_id: &str, feedback: Option<&str>) -> PyResult<()> {
        ish_workflows::reject_durable_step(&self.inner, snapshot_id, feedback)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn get_step_snapshot(&self, snapshot_id: &str) -> PyResult<Option<StepSnapshotTuple>> {
        self.inner
            .get_step_snapshot(snapshot_id)
            .map(|opt| {
                opt.map(|r| {
                    (
                        r.snapshot_id,
                        r.workflow_id,
                        r.step_name,
                        r.step_key,
                        r.status,
                        r.input_json,
                        r.output_json,
                        r.error,
                        r.duration_ms,
                    )
                })
            })
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (workflow_id, step_name, step_key=None))]
    pub fn get_step_result(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: Option<&str>,
    ) -> PyResult<Option<StepSnapshotTuple>> {
        self.inner
            .get_step_result(workflow_id, step_name, step_key)
            .map(|opt| {
                opt.map(|r| {
                    (
                        r.snapshot_id,
                        r.workflow_id,
                        r.step_name,
                        r.step_key,
                        r.status,
                        r.input_json,
                        r.output_json,
                        r.error,
                        r.duration_ms,
                    )
                })
            })
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn get_workflow_steps(&self, workflow_id: &str) -> PyResult<Vec<StepSnapshotTuple>> {
        self.inner
            .get_workflow_steps(workflow_id)
            .map(|vec| {
                vec.into_iter()
                    .map(|r| {
                        (
                            r.snapshot_id,
                            r.workflow_id,
                            r.step_name,
                            r.step_key,
                            r.status,
                            r.input_json,
                            r.output_json,
                            r.error,
                            r.duration_ms,
                        )
                    })
                    .collect()
            })
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn get_workflow_step_claims(
        &self,
        workflow_id: &str,
    ) -> PyResult<Vec<WorkflowStepClaimTuple>> {
        self.inner
            .get_workflow_step_claims(workflow_id)
            .map(|claims| {
                claims
                    .into_iter()
                    .map(|claim| {
                        (
                            claim.workflow_id,
                            claim.step_name,
                            claim.step_key,
                            claim.input_json,
                            claim.status,
                            claim.output_json,
                            claim.error,
                            claim.updated_at,
                        )
                    })
                    .collect()
            })
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (workflow_id, step_name, step_key, resolution, output_json=None, process_stopped=false, safe_to_retry=false))]
    pub fn reconcile_workflow_step_claim(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: &str,
        resolution: &str,
        output_json: Option<&str>,
        process_stopped: bool,
        safe_to_retry: bool,
    ) -> PyResult<Option<String>> {
        let output = output_json
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        ish_workflows::reconcile_workflow_step_claim(
            &self.inner,
            workflow_id,
            step_name,
            step_key,
            resolution,
            output,
            process_stopped,
            safe_to_retry,
        )
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    pub fn list_workflows(&self, limit: &Bound<'_, PyAny>) -> PyResult<Vec<(String, usize)>> {
        let limit = persistence_usize(limit, "limit")?;
        self.inner
            .list_workflows(limit)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (session_id, role, content=None, tool_calls_json=None, tool_call_id=None, name=None, created_at=None))]
    pub fn save_session_message(
        &self,
        session_id: &str,
        role: &str,
        content: Option<&str>,
        tool_calls_json: Option<&str>,
        tool_call_id: Option<&str>,
        name: Option<&str>,
        created_at: Option<f64>,
    ) -> PyResult<()> {
        self.inner
            .save_session_message(
                session_id,
                role,
                content,
                tool_calls_json,
                tool_call_id,
                name,
                created_at.unwrap_or_else(unix_now_seconds),
            )
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn get_session_messages(&self, session_id: &str) -> PyResult<Vec<SessionMessageTuple>> {
        self.inner
            .get_session_messages(session_id)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (limit=None))]
    pub fn list_traces(&self, limit: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<TraceTuple>> {
        let limit = limit
            .map(|value| persistence_usize(value, "limit"))
            .transpose()?
            .unwrap_or(MAX_LIST_LIMIT);
        self.inner
            .list_traces(limit)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    #[pyo3(signature = (span_id, trace_id, name, entity_type, output_json=None, duration_ms=0.0, parent_span_id=None))]
    pub fn log_span(
        &self,
        span_id: &str,
        trace_id: &str,
        name: &str,
        entity_type: &str,
        output_json: Option<&str>,
        duration_ms: f64,
        parent_span_id: Option<&str>,
    ) -> PyResult<()> {
        self.inner
            .log_span_with_parent(
                span_id,
                trace_id,
                name,
                entity_type,
                parent_span_id,
                output_json,
                duration_ms,
            )
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    pub fn list_spans(&self, trace_id: &str) -> PyResult<Vec<SpanTuple>> {
        self.inner
            .list_spans(trace_id)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    pub fn list_spans_with_parents(&self, trace_id: &str) -> PyResult<Vec<SpanWithParentTuple>> {
        self.inner
            .list_spans_with_parents(trace_id)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    pub fn list_spans_by_trace(&self) -> PyResult<Vec<(String, Vec<SpanWithParentTuple>)>> {
        self.inner
            .list_spans_by_trace()
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }
}

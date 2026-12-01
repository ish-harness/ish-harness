use async_trait::async_trait;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pythonize::{depythonize, pythonize};
use std::sync::Arc;

use ish_workflows::sequence::WorkflowStepPositions;
use ish_workflows::{Step as CoreStep, StepFn, Workflow as CoreWorkflow};

use super::{block_on_sync, ensure_not_running_asyncio_loop};

#[pyclass(name = "NativeWorkflowStepPositions")]
#[derive(Default)]
pub(super) struct PyWorkflowStepPositions(WorkflowStepPositions);

#[pymethods]
impl PyWorkflowStepPositions {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn next_position(&mut self, step_name: &str) -> usize {
        self.0.next_position(Some(step_name))
    }
}

pub(super) struct PyStepFn {
    pub(super) handler: Py<PyAny>,
}

#[pyfunction]
#[pyo3(signature = (handle, workflow_id, step_name, step_key, input_json, callback, requires_approval=false, retries=0, backoff_seconds=0.5, backoff_factor=2.0, cancellation_token=None))]
#[allow(clippy::too_many_arguments)]
pub fn workflow_callback_step_run_py(
    py: Python<'_>,
    handle: &str,
    workflow_id: &str,
    step_name: &str,
    step_key: &str,
    input_json: &str,
    callback: Py<PyAny>,
    requires_approval: bool,
    retries: usize,
    backoff_seconds: f64,
    backoff_factor: f64,
    cancellation_token: Option<PyRef<'_, crate::PyCancellationToken>>,
) -> PyResult<String> {
    let input = serde_json::from_str(input_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let registry = ish_core::ffi::global_registry();
    let store: Arc<dyn ish_workflows::DurableStepStore> =
        if let Some(store) = registry.workflow_stores.get(handle) {
            store.clone()
        } else {
            Arc::new(
                registry
                    .persistence
                    .get(handle)
                    .ok_or_else(|| {
                        pyo3::exceptions::PyValueError::new_err("Invalid persistence handle")
                    })?
                    .clone(),
            )
        };
    let workflow_id = workflow_id.to_owned();
    let step_name = step_name.to_owned();
    let step_key = step_key.to_owned();
    let handler = PyStepFn { handler: callback };
    let cancellation = cancellation_token.as_ref().map(|token| token.clone_inner());
    let runtime = crate::workflow_runtime().map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
    let result = py
        .detach(move || {
            runtime.block_on(ish_workflows::run_durable_step_with_store_cancelable(
                store.as_ref(),
                &workflow_id,
                &step_name,
                &step_key,
                input,
                requires_approval,
                retries,
                backoff_seconds,
                backoff_factor,
                &handler,
                cancellation,
            ))
        })
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
    serde_json::to_string(&result)
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
}

#[async_trait]
impl StepFn for PyStepFn {
    async fn execute(&self, state: serde_json::Value) -> Result<serde_json::Value, String> {
        Python::attach(|py| -> Result<serde_json::Value, String> {
            let py_state = pythonize(py, &state).map_err(|e| e.to_string())?;
            let bound = self.handler.bind(py);
            let res = bound.call1((py_state,)).map_err(|e| e.to_string())?;
            let res = if res.hasattr("__await__").unwrap_or(false) {
                py.import("asyncio")
                    .and_then(|asyncio| asyncio.call_method1("run", (res,)))
                    .map_err(|e| e.to_string())?
            } else {
                res
            };
            depythonize(&res).map_err(|e| e.to_string())
        })
    }
}

#[pyclass(name = "NativeWorkflow")]
pub struct PyWorkflow {
    workflow: Arc<CoreWorkflow>,
}

#[pymethods]
impl PyWorkflow {
    #[new]
    pub fn new(steps: Vec<(String, Py<PyAny>)>) -> Self {
        let core_steps = steps
            .into_iter()
            .map(|(name, handler)| CoreStep::new(name, Arc::new(PyStepFn { handler })))
            .collect();
        Self {
            workflow: Arc::new(CoreWorkflow::new(core_steps)),
        }
    }

    pub fn run_sync<'py>(
        &self,
        py: Python<'py>,
        initial_state: Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyDict>> {
        ensure_not_running_asyncio_loop(py, "Workflow.run_sync")?;
        let state_val: serde_json::Value = depythonize(&initial_state)?;
        let wf = self.workflow.clone();
        let res = py
            .detach(move || block_on_sync(wf.run(state_val)))
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;

        let py_res = pythonize(py, &res)?;
        let dict = py_res.cast::<PyDict>()?.clone();
        Ok(dict)
    }
}

#[pyfunction]
pub(super) fn workflow_step_replay_key_py(
    name: &str,
    position: usize,
    input_json: &str,
) -> PyResult<String> {
    ish_workflows::step_replay_key(name, position, input_json)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
pub(super) fn workflow_step_cache_key_py(
    name: &str,
    step_key: &str,
    input_json: &str,
) -> PyResult<String> {
    ish_workflows::step_execution_cache_key(name, step_key, input_json)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
pub(super) fn workflow_step_input_matches_py(
    stored_json: &str,
    current_json: &str,
) -> PyResult<bool> {
    ish_workflows::step_input_matches(stored_json, current_json)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
#[pyo3(signature = (status, stored_input_json, stored_output_json, current_input_json, requires_approval))]
pub(super) fn workflow_step_decision_py(
    status: Option<&str>,
    stored_input_json: Option<&str>,
    stored_output_json: Option<&str>,
    current_input_json: &str,
    requires_approval: bool,
) -> PyResult<String> {
    let stored_input = stored_input_json
        .map(serde_json::from_str::<serde_json::Value>)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let stored_output = stored_output_json
        .map(serde_json::from_str::<serde_json::Value>)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let current_input: serde_json::Value = serde_json::from_str(current_input_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let decision = ish_workflows::decide_step(
        status,
        stored_input.as_ref(),
        stored_output.as_ref(),
        &current_input,
        requires_approval,
    );
    serde_json::to_string(&decision)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (retries, backoff_seconds, backoff_factor, failed_attempt=None))]
pub(super) fn workflow_retry_policy_py(
    retries: usize,
    backoff_seconds: f64,
    backoff_factor: f64,
    failed_attempt: Option<usize>,
) -> (usize, Option<f64>) {
    let policy = ish_workflows::RetryPolicy::new(retries, backoff_seconds, backoff_factor);
    (
        policy.max_attempts(),
        failed_attempt.and_then(|attempt| policy.delay_after_failure(attempt)),
    )
}

/// Host callback bridge only; the shared workflow crate owns every transition.
#[pyclass(name = "NativeWorkflowPersistenceAdapter")]
pub struct PyWorkflowPersistenceAdapter {
    callback: std::sync::Arc<Py<PyAny>>,
    failure: std::sync::Arc<std::sync::Mutex<Option<PyErr>>>,
    handle: String,
}

impl PyWorkflowPersistenceAdapter {
    fn call_callback(
        callback: &Py<PyAny>,
        failure: &std::sync::Mutex<Option<PyErr>>,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        Python::attach(|py| {
            let result = (|| -> PyResult<serde_json::Value> {
                let payload = pythonize(py, &payload)?;
                let result = callback.bind(py).call1((method, payload))?;
                Ok(depythonize(&result)?)
            })();
            result.map_err(|error| {
                let error = if method == "claim_workflow_step" && error.is_instance_of::<pyo3::exceptions::PyAttributeError>(py) {
                    pyo3::exceptions::PyTypeError::new_err("Custom workflow persistence must implement atomic claim_workflow_step(snapshot_id, workflow_id, step_name, step_key, input_payload); use SQLiteLogger or add a transactional claim to the adapter.")
                } else { error };
                let message = error.to_string();
                *failure.lock().unwrap() = Some(error);
                message
            })
        })
    }
    fn call(&self, method: &str, payload: serde_json::Value) -> Result<serde_json::Value, String> {
        Self::call_callback(&self.callback, &self.failure, method, payload)
    }
    fn error(&self, message: String) -> PyErr {
        self.failure
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| pyo3::exceptions::PyRuntimeError::new_err(message))
    }

    fn take_pending_error(&self) -> PyResult<()> {
        if let Some(error) = self.failure.lock().unwrap().take() {
            Err(error)
        } else {
            Ok(())
        }
    }
}

impl Drop for PyWorkflowPersistenceAdapter {
    fn drop(&mut self) {
        ish_core::ffi::global_registry()
            .workflow_stores
            .remove(&self.handle);
    }
}

impl ish_workflows::DurableStepStore for PyWorkflowPersistenceAdapter {
    fn read(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
    ) -> Result<Option<ish_core::persistence::StepSnapshotRecord>, String> {
        ish_workflows::step_store::CallbackStepStore(|method: &str, payload| {
            self.call(method, payload)
        })
        .read(workflow, step, key)
    }
    fn save(
        &self,
        record: &ish_core::persistence::StepSnapshotRecord,
        timestamp: f64,
    ) -> Result<(), String> {
        ish_workflows::step_store::CallbackStepStore(|method: &str, payload| {
            self.call(method, payload)
        })
        .save(record, timestamp)
    }
    fn claim(
        &self,
        workflow: &str,
        step: &str,
        key: &str,
        input: &str,
        timestamp: f64,
    ) -> Result<bool, String> {
        ish_workflows::step_store::CallbackStepStore(|method: &str, payload| {
            self.call(method, payload)
        })
        .claim(workflow, step, key, input, timestamp)
    }
    fn finish(
        &self,
        record: &ish_core::persistence::StepSnapshotRecord,
        claim_status: &str,
        timestamp: f64,
    ) -> Result<(), String> {
        ish_workflows::step_store::CallbackStepStore(|method: &str, payload| {
            self.call(method, payload)
        })
        .finish(record, claim_status, timestamp)
    }
}

#[pymethods]
impl PyWorkflowPersistenceAdapter {
    #[new]
    fn new(callback: Py<PyAny>) -> Self {
        let callback = std::sync::Arc::new(callback);
        let failure = std::sync::Arc::new(std::sync::Mutex::new(None));
        static NEXT_WORKFLOW_STORE: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let handle = format!(
            "workflow_store_py_{}",
            NEXT_WORKFLOW_STORE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let callback_for_store = callback.clone();
        let failure_for_store = failure.clone();
        let store = ish_workflows::step_store::CallbackStepStore(move |method: &str, payload| {
            Self::call_callback(&callback_for_store, &failure_for_store, method, payload)
        });
        ish_core::ffi::global_registry()
            .workflow_stores
            .insert(handle.clone(), std::sync::Arc::new(store));
        Self {
            callback,
            failure,
            handle,
        }
    }
    #[getter]
    fn handle(&self) -> &str {
        &self.handle
    }
    fn close(&self) {
        ish_core::ffi::global_registry()
            .workflow_stores
            .remove(&self.handle);
    }

    fn raise_pending_error(&self) -> PyResult<()> {
        PyWorkflowPersistenceAdapter::take_pending_error(self)
    }
    fn prepare_host_callback_step(
        &self,
        workflow_id: &str,
        step_name: &str,
        step_key: &str,
        input_json: &str,
        requires_approval: bool,
    ) -> PyResult<String> {
        let input = serde_json::from_str(input_json)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let prepared = ish_workflows::prepare_durable_step_with_store(
            self,
            workflow_id,
            step_name,
            step_key,
            input,
            requires_approval,
        )
        .map_err(|e| self.error(e))?;
        serde_json::to_string(&prepared).map_err(|e| self.error(e.to_string()))
    }
    #[pyo3(signature = (workflow_id, step_name, step_key, input_json, status, output_json=None, error=None, duration_ms=0.0))]
    #[allow(clippy::too_many_arguments)]
    fn finish_host_callback_step(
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
        let input = serde_json::from_str(input_json).map_err(|e| self.error(e.to_string()))?;
        let result = match status {
            "completed" => Ok(serde_json::from_str(output_json.unwrap_or("null"))
                .map_err(|e| self.error(e.to_string()))?),
            "failed" => Err(error.unwrap_or("workflow callback failed").into()),
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "workflow callback status must be completed or failed",
                ))
            }
        };
        let outcome = ish_workflows::finish_durable_step_with_store(
            self,
            workflow_id,
            step_name,
            step_key,
            &input,
            result,
            duration_ms,
        )
        .map_err(|e| self.error(e))?;
        serde_json::to_string(&outcome).map_err(|e| self.error(e.to_string()))
    }
}

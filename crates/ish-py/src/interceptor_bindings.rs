use ish_core::interceptors::{
    CycleDetector as CoreCycleDetector, GuardrailChecker as CoreGuardrailChecker,
    MetricsAccumulator as CoreMetricsAccumulator,
};
use pyo3::prelude::*;

#[pyclass(name = "NativeCycleDetector")]
#[derive(Clone)]
pub struct PyCycleDetector {
    inner: CoreCycleDetector,
}

#[pymethods]
impl PyCycleDetector {
    #[new]
    pub fn new(max_repeated_calls: usize, window_size: usize) -> Self {
        Self {
            inner: CoreCycleDetector::new(max_repeated_calls, window_size),
        }
    }

    pub fn record_and_check(&self, tool_name: &str, payload_hash: &str) -> (bool, usize) {
        self.inner.record_and_check(tool_name, payload_hash)
    }

    pub fn record_and_check_payload(
        &self,
        tool_name: &str,
        payload_json: &str,
    ) -> PyResult<String> {
        let (cycle, count, record) = self.inner.record_and_check_payload(tool_name, payload_json);
        let cycles: Vec<serde_json::Value> = record
            .into_iter()
            .map(|record| {
                serde_json::to_value(record)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
            .collect::<PyResult<_>>()?;
        serde_json::to_string(&serde_json::json!({
            "cycle": cycle,
            "repeated_calls": count,
            "records": cycles,
        }))
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn detected_cycles_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.detected_cycles())
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }
}

#[pyclass(name = "NativeMetrics")]
#[derive(Default)]
pub struct PyMetrics {
    inner: CoreMetricsAccumulator,
    handle: Option<String>,
}

impl Drop for PyMetrics {
    fn drop(&mut self) {
        self.release_handle();
    }
}

#[pymethods]
impl PyMetrics {
    #[new]
    pub fn new() -> Self {
        Self::default()
    }

    #[getter]
    pub fn handle(&mut self) -> &str {
        self.handle.get_or_insert_with(|| {
            ish_core::ffi::global_registry().register_metrics(self.inner.clone())
        })
    }

    pub fn release_handle(&mut self) {
        if let Some(handle) = self.handle.take() {
            ish_core::ffi::global_registry().metrics.remove(&handle);
        }
    }

    #[pyo3(signature = (entity_type, duration_ms=None))]
    pub fn record_call(&self, entity_type: &str, duration_ms: Option<f64>) {
        self.inner.record_call(entity_type, duration_ms);
    }

    pub fn record_error(&self) {
        self.inner.record_error();
    }

    pub fn on_lifecycle_json(&self, request_json: &str) -> PyResult<()> {
        let request: serde_json::Value = serde_json::from_str(request_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.inner.on_lifecycle(&request);
        Ok(())
    }

    pub fn snapshot_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.snapshot())
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }
}

#[pyclass(name = "NativeGuardrailChecker")]
#[derive(Clone)]
pub struct PyGuardrailChecker {
    inner: CoreGuardrailChecker,
}

#[pymethods]
impl PyGuardrailChecker {
    #[new]
    pub fn new(denied_commands: Vec<String>, blocked_keywords: Vec<String>) -> Self {
        Self {
            inner: CoreGuardrailChecker::new(denied_commands, blocked_keywords),
        }
    }

    pub fn check(&self, payload_str: &str) -> Option<(String, String)> {
        self.inner.check(payload_str)
    }
}

/// Check multiple guardrails for one stage in a single Rust call. Returns the
/// first violation as `(stage, violation_type, message)` to preserve ordering.
#[pyfunction]
pub fn check_guardrails_py(
    py: Python<'_>,
    checkers: Vec<Py<PyGuardrailChecker>>,
    stage: &str,
    payload: &str,
) -> PyResult<Option<(String, String, String)>> {
    if !matches!(stage, "tool_input" | "tool_output") {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "unsupported tool guardrail stage: {stage}"
        )));
    }
    let checkers = checkers
        .iter()
        .map(|checker| checker.borrow(py).inner.clone())
        .collect::<Vec<_>>();
    Ok(ish_core::interceptors::check_guardrail_checkers(
        &checkers, stage, payload,
    ))
}

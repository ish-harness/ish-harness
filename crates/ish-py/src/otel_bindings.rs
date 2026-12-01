use ish_core::interceptors::{
    build_otlp_span_json, project_otel_value, to_otel_hex, TraceContext, TraceParent,
};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict};
use pythonize::{depythonize, pythonize};

#[pyfunction]
pub fn to_otel_hex_py(val: &str, len: usize) -> String {
    to_otel_hex(val, len)
}

#[pyfunction]
pub fn parse_traceparent_py<'py>(py: Python<'py>, value: &str) -> PyResult<Bound<'py, PyAny>> {
    let parsed = TraceParent::parse(value).map_err(pyo3::exceptions::PyValueError::new_err)?;
    Ok(pythonize(py, &parsed)?)
}

#[pyfunction]
pub fn format_traceparent_py(
    trace_id: &str,
    parent_id: &str,
    trace_flags: &str,
) -> PyResult<String> {
    TraceParent::format(trace_id, parent_id, trace_flags)
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

#[pyfunction]
#[pyo3(signature = (traceparent, tracestate=None))]
pub fn parse_trace_context_py<'py>(
    py: Python<'py>,
    traceparent: &str,
    tracestate: Option<&str>,
) -> PyResult<Bound<'py, PyAny>> {
    let context = TraceContext::parse(traceparent, tracestate)
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    Ok(pythonize(py, &context)?)
}

#[pyfunction]
#[pyo3(signature = (traceparent, child_span_id, tracestate=None))]
pub fn derive_child_trace_context_py<'py>(
    py: Python<'py>,
    traceparent: &str,
    child_span_id: &str,
    tracestate: Option<&str>,
) -> PyResult<Bound<'py, PyAny>> {
    let context = TraceContext::parse(traceparent, tracestate)
        .and_then(|context| context.child(child_span_id))
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    Ok(pythonize(py, &context)?)
}

#[pyfunction]
pub fn project_otel_value_py<'py>(
    py: Python<'py>,
    val: &Bound<'py, PyAny>,
    mode: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let jval: serde_json::Value =
        depythonize(val).unwrap_or_else(|_| serde_json::Value::String(val.to_string()));
    let proj = project_otel_value(&jval, mode);
    Ok(pythonize(py, &proj)?)
}

#[pyfunction]
#[pyo3(signature = (service_name, trace_export_data, trace_id, span_id, parent_span_id, entity_type, entity_name, duration_ms, error, attrs, now_ns))]
pub fn build_otlp_span_py<'py>(
    py: Python<'py>,
    service_name: &str,
    trace_export_data: &str,
    trace_id: &str,
    span_id: &str,
    parent_span_id: Option<&str>,
    entity_type: &str,
    entity_name: &str,
    duration_ms: Option<f64>,
    error: Option<&str>,
    attrs: &Bound<'py, PyDict>,
    now_ns: u64,
) -> PyResult<Bound<'py, PyAny>> {
    let mut map = std::collections::HashMap::new();
    for (k, v) in attrs.iter() {
        let key: String = k.extract()?;
        let jv: serde_json::Value =
            depythonize(&v).unwrap_or_else(|_| serde_json::Value::String(v.to_string()));
        map.insert(key, jv);
    }
    let span = build_otlp_span_json(
        service_name,
        trace_export_data,
        trace_id,
        span_id,
        parent_span_id,
        entity_type,
        entity_name,
        duration_ms,
        error,
        map,
        now_ns,
    );
    Ok(pythonize(py, &span)?)
}

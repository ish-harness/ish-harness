use ish_core::schema::minify_json_schema;
use pyo3::prelude::*;
use pythonize::{depythonize, pythonize};
use serde_json::Value;

#[pyfunction]
pub(crate) fn minify_json_schema_py(
    py: Python<'_>,
    schema: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    let value: Value = depythonize(schema)?;
    Ok(pythonize(py, &minify_json_schema(&value))?.unbind())
}

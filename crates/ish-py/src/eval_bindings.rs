use ish_core::approvals::plan_agent_resume_json;
use ish_core::eval_aggregate::aggregate_eval_artifact_by_tag;
use ish_core::eval_diff::diff_eval_artifacts;
use ish_core::eval_quality::evaluate_eval_quality_gate;
use ish_core::protocols::{
    aggregate_eval_results, evaluate_case_assertions, evaluate_case_result, evaluate_case_suite,
    evaluation_case_id, ExpectedToolCall,
};
use ish_core::types::ChatMessage as CoreChatMessage;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use serde_json::Value;

#[pyfunction]
pub fn evaluation_case_id_py(input: &str) -> String {
    evaluation_case_id(input)
}

#[pyfunction]
#[pyo3(signature = (snapshot_json, approved=true, feedback=None))]
pub fn plan_agent_resume_py(
    snapshot_json: &str,
    approved: bool,
    feedback: Option<&str>,
) -> PyResult<String> {
    plan_agent_resume_json(snapshot_json, approved, feedback)
        .and_then(|value| serde_json::to_string(&value).map_err(|error| error.to_string()))
        .map_err(PyValueError::new_err)
}

#[pyfunction]
#[pyo3(signature = (content, turns, total_tokens, tools_called, expected_tools=None, forbidden_tools=None, expected_output_contains=None, expected_regex=None, expected_output_schema_json=None, expected_tool_sequence=None, max_turns=None, max_tokens=None))]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_case_assertions_py(
    content: &str,
    turns: usize,
    total_tokens: usize,
    tools_called: Vec<String>,
    expected_tools: Option<Vec<String>>,
    forbidden_tools: Option<Vec<String>>,
    expected_output_contains: Option<&str>,
    expected_regex: Option<&str>,
    expected_output_schema_json: Option<&str>,
    expected_tool_sequence: Option<Vec<String>>,
    max_turns: Option<usize>,
    max_tokens: Option<usize>,
) -> PyResult<String> {
    let schema = expected_output_schema_json
        .map(serde_json::from_str::<Value>)
        .transpose()
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let failures = evaluate_case_assertions(
        content,
        turns,
        total_tokens,
        &tools_called,
        expected_tools.as_deref(),
        forbidden_tools.as_deref(),
        expected_output_contains,
        expected_regex,
        schema.as_ref(),
        expected_tool_sequence.as_deref(),
        max_turns,
        max_tokens,
    );
    serde_json::to_string(&failures).map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (content, history_json, duration_ms, total_tokens, total_cost_usd, expected_tools=None, forbidden_tools=None, expected_output_contains=None, expected_regex=None, max_turns=None, max_tokens=None, expected_output_schema_json=None, expected_tool_sequence=None, expected_tool_calls_json=None))]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_case_result_py(
    content: &str,
    history_json: &str,
    duration_ms: f64,
    total_tokens: usize,
    total_cost_usd: f64,
    expected_tools: Option<Vec<String>>,
    forbidden_tools: Option<Vec<String>>,
    expected_output_contains: Option<&str>,
    expected_regex: Option<&str>,
    max_turns: Option<usize>,
    max_tokens: Option<usize>,
    expected_output_schema_json: Option<&str>,
    expected_tool_sequence: Option<Vec<String>>,
    expected_tool_calls_json: Option<&str>,
) -> PyResult<String> {
    let history = serde_json::from_str::<Vec<CoreChatMessage>>(history_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let schema = expected_output_schema_json
        .map(serde_json::from_str::<Value>)
        .transpose()
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let expected_tool_calls = expected_tool_calls_json
        .map(serde_json::from_str::<Vec<ExpectedToolCall>>)
        .transpose()
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let result = evaluate_case_result(
        content,
        &history,
        duration_ms,
        total_tokens,
        total_cost_usd,
        expected_tools.as_deref(),
        forbidden_tools.as_deref(),
        expected_output_contains,
        expected_regex,
        schema.as_ref(),
        expected_tool_sequence.as_deref(),
        expected_tool_calls.as_deref(),
        max_turns,
        max_tokens,
    );
    serde_json::to_string(&result).map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn aggregate_eval_results_py(results_json: &str) -> PyResult<String> {
    let results = serde_json::from_str::<Vec<Value>>(results_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    serde_json::to_string(&aggregate_eval_results(&results))
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn evaluate_case_suite_py(cases_json: &str) -> PyResult<String> {
    let cases = serde_json::from_str::<Vec<Value>>(cases_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let artifact = evaluate_case_suite(&cases).map_err(PyValueError::new_err)?;
    serde_json::to_string(&artifact).map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn diff_eval_artifacts_py(before_json: &str, after_json: &str) -> PyResult<String> {
    let before = serde_json::from_str::<Value>(before_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let after = serde_json::from_str::<Value>(after_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let diff = diff_eval_artifacts(&before, &after).map_err(PyValueError::new_err)?;
    serde_json::to_string(&diff).map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn evaluate_eval_quality_gate_py(artifact_json: &str, policy_json: &str) -> PyResult<String> {
    let artifact = serde_json::from_str::<Value>(artifact_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let policy = serde_json::from_str::<Value>(policy_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let gate = evaluate_eval_quality_gate(&artifact, &policy).map_err(PyValueError::new_err)?;
    serde_json::to_string(&gate).map_err(|error| PyValueError::new_err(error.to_string()))
}

fn check_finite_py(obj: &Bound<'_, PyAny>) -> PyResult<()> {
    if obj.is_instance_of::<pyo3::types::PyFloat>() {
        let val: f64 = obj.extract()?;
        if !val.is_finite() {
            return Err(PyValueError::new_err(
                "non-finite float values are not valid JSON",
            ));
        }
    } else if let Ok(dict) = obj.cast::<pyo3::types::PyDict>() {
        for (_, value) in dict.iter() {
            check_finite_py(&value)?;
        }
    } else if let Ok(list) = obj.cast::<pyo3::types::PyList>() {
        for item in list.iter() {
            check_finite_py(&item)?;
        }
    }
    Ok(())
}

#[pyfunction]
pub fn evaluate_case_suite_direct<'py>(
    py: Python<'py>,
    cases: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    check_finite_py(&cases)?;
    let json_mod = py.import("json")?;
    let kwargs = pyo3::types::PyDict::new(py);
    kwargs.set_item("sort_keys", true)?;
    let seps = pyo3::types::PyTuple::new(py, [",", ":"])?;
    kwargs.set_item("separators", seps)?;
    kwargs.set_item("allow_nan", false)?;
    let cases_str: String = json_mod
        .call_method("dumps", (cases,), Some(&kwargs))?
        .extract()?;
    let cases_val: Vec<Value> =
        serde_json::from_str(&cases_str).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let artifact = evaluate_case_suite(&cases_val).map_err(PyValueError::new_err)?;
    let artifact_str =
        serde_json::to_string(&artifact).map_err(|e| PyValueError::new_err(e.to_string()))?;
    json_mod.call_method1("loads", (artifact_str,))
}

#[pyfunction]
pub fn evaluate_eval_quality_gate_direct<'py>(
    py: Python<'py>,
    artifact: Bound<'py, PyAny>,
    policy: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    check_finite_py(&artifact)?;
    check_finite_py(&policy)?;
    let artifact_val: Value =
        pythonize::depythonize(&artifact).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let policy_val: Value =
        pythonize::depythonize(&policy).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let decision =
        evaluate_eval_quality_gate(&artifact_val, &policy_val).map_err(PyValueError::new_err)?;
    pythonize::pythonize(py, &decision).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyfunction]
pub fn aggregate_eval_results_direct<'py>(
    py: Python<'py>,
    results: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    check_finite_py(&results)?;
    let results_val: Vec<Value> =
        pythonize::depythonize(&results).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let aggregated = aggregate_eval_results(&results_val);
    pythonize::pythonize(py, &aggregated).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyfunction]
pub fn aggregate_eval_artifact_by_tag_direct<'py>(
    py: Python<'py>,
    artifact: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let artifact_value = python_json_value(py, &artifact).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })?;
    let aggregated = aggregate_eval_artifact_by_tag(&artifact_value).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })?;
    pythonize::pythonize(py, &aggregated).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })
}

#[pyfunction]
pub fn diff_eval_artifacts_direct<'py>(
    py: Python<'py>,
    before: Bound<'py, PyAny>,
    after: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let before_val = python_json_value(py, &before).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })?;
    let after_val = python_json_value(py, &after).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })?;
    let diff = diff_eval_artifacts(&before_val, &after_val).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })?;
    pythonize::pythonize(py, &diff).map_err(|error| {
        PyValueError::new_err(format!(
            "Evaluation artifact must contain finite JSON values: {error}"
        ))
    })
}

fn python_json_value(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<Value> {
    let json = py.import("json")?;
    let normalized = if value.is_instance_of::<pyo3::types::PyString>() {
        json.call_method1("loads", (value,))?
    } else {
        value.clone()
    };
    check_finite_py(&normalized)?;
    let kwargs = pyo3::types::PyDict::new(py);
    kwargs.set_item("sort_keys", true)?;
    kwargs.set_item("separators", (",", ":"))?;
    kwargs.set_item("allow_nan", false)?;
    let text: String = json
        .call_method("dumps", (&normalized,), Some(&kwargs))?
        .extract()?;
    serde_json::from_str(&text).map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (content, history, duration_ms, total_tokens, total_cost_usd, expected_tools=None, forbidden_tools=None, expected_output_contains=None, expected_regex=None, max_turns=None, max_tokens=None, expected_output_schema=None, expected_tool_sequence=None, expected_tool_calls=None))]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_case_result_direct<'py>(
    py: Python<'py>,
    content: &str,
    history: Bound<'py, PyAny>,
    duration_ms: f64,
    total_tokens: usize,
    total_cost_usd: f64,
    expected_tools: Option<Vec<String>>,
    forbidden_tools: Option<Vec<String>>,
    expected_output_contains: Option<&str>,
    expected_regex: Option<&str>,
    max_turns: Option<usize>,
    max_tokens: Option<usize>,
    expected_output_schema: Option<Bound<'py, PyAny>>,
    expected_tool_sequence: Option<Vec<String>>,
    expected_tool_calls: Option<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    check_finite_py(&history)?;
    let history_val: Vec<CoreChatMessage> =
        pythonize::depythonize(&history).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let schema_val: Option<Value> = expected_output_schema
        .map(|s| {
            check_finite_py(&s)?;
            pythonize::depythonize(&s).map_err(|e| PyValueError::new_err(e.to_string()))
        })
        .transpose()?;
    let calls_val: Option<Vec<ExpectedToolCall>> = expected_tool_calls
        .map(|c| {
            check_finite_py(&c)?;
            pythonize::depythonize(&c).map_err(|e| PyValueError::new_err(e.to_string()))
        })
        .transpose()?;
    let result = evaluate_case_result(
        content,
        &history_val,
        duration_ms,
        total_tokens,
        total_cost_usd,
        expected_tools.as_deref(),
        forbidden_tools.as_deref(),
        expected_output_contains,
        expected_regex,
        schema_val.as_ref(),
        expected_tool_sequence.as_deref(),
        calls_val.as_deref(),
        max_turns,
        max_tokens,
    );
    pythonize::pythonize(py, &result).map_err(|e| PyValueError::new_err(e.to_string()))
}

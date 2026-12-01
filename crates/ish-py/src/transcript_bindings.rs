use ish_core::runner::transcript::{
    messages_after_persisted_session_prefix, new_run_history_messages,
};
use ish_core::types::ChatMessage;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

fn decode_messages(json: &str, argument: &str) -> PyResult<Vec<ChatMessage>> {
    serde_json::from_str(json)
        .map_err(|error| PyValueError::new_err(format!("invalid {argument} JSON: {error}")))
}

#[pyfunction]
pub fn new_run_history_messages_py(
    history_json: &str,
    previous_history_json: &str,
    user_prompt: &str,
) -> PyResult<String> {
    let history = decode_messages(history_json, "history")?;
    let previous = decode_messages(previous_history_json, "previous_history")?;
    serde_json::to_string(&new_run_history_messages(&history, &previous, user_prompt))
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn messages_after_persisted_session_prefix_py(
    history_json: &str,
    persisted_session_history_json: &str,
    user_prompt: &str,
    caller_history_json: &str,
) -> PyResult<String> {
    let history = decode_messages(history_json, "history")?;
    let persisted = decode_messages(persisted_session_history_json, "persisted_session_history")?;
    let caller = decode_messages(caller_history_json, "caller_history")?;
    serde_json::to_string(&messages_after_persisted_session_prefix(
        &history,
        &persisted,
        user_prompt,
        &caller,
    ))
    .map_err(|error| PyValueError::new_err(error.to_string()))
}

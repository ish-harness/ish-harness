//! `trace.trajectory`: a finished run as an ATIF trajectory, from its result.

use serde_json::{json, Value};
use std::path::Path;

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    match op {
        "trace.trajectory" => Some(export(args)),
        _ => None,
    }
}

/// The file the trajectory is also written to, if the caller names one.
pub(super) fn path_of(args: &Value) -> Result<Option<&str>, String> {
    match args.get("path") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(path)) if !path.is_empty() => Ok(Some(path)),
        Some(_) => Err(super::invalid_argument("path must be a non-empty string")),
    }
}

/// Writes the trajectory to `path`, whole or not at all.
pub(super) fn write(path: Option<&str>, trajectory: &Value) -> Result<(), String> {
    match path {
        None => Ok(()),
        Some(path) => ish_engine::atif::write_atomic(
            Path::new(path),
            ish_engine::atif::encode(trajectory).as_bytes(),
        ),
    }
}

fn export(args: &Value) -> Result<Value, String> {
    let path = path_of(args)?;
    let run = args
        .get("run")
        .filter(|run| run.is_object())
        .ok_or_else(|| super::invalid_argument("run must be the result of a run"))?;
    let model = args.get("model").and_then(Value::as_str);
    let trajectory =
        ish_engine::atif::run_trajectory(run, model).map_err(super::invalid_argument)?;
    write(path, &trajectory)?;
    Ok(json!({"trajectory": trajectory}))
}

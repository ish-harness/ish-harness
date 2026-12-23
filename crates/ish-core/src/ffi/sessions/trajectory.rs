//! `session.trajectory`: a session's log as an ATIF trajectory.

use super::{invalid_argument, session_handle, ui_error};
use ish_engine::atif::SessionTrajectory;
use serde_json::{json, Value};

/// The trajectory of the session's stored events so far, also written to `path` when one is given.
pub(super) fn export(args: &Value) -> Result<Value, String> {
    let path = super::super::trajectory::path_of(args)?;
    let (_, entry) = session_handle(args)?;
    let model = entry
        .session
        .config()
        .into_iter()
        .find(|option| option.key == "model")
        .and_then(|option| option.value.as_str().map(str::to_string))
        .unwrap_or_default();
    let id = entry.session.id();
    let mut trajectory = SessionTrajectory::new(id, &model);
    entry
        .host
        .host()
        .each_history_page(id, |page| {
            page.iter().for_each(|event| trajectory.push(event))
        })
        .map_err(ui_error)?;
    let trajectory = trajectory.finish().map_err(invalid_argument)?;
    super::super::trajectory::write(path, &trajectory)?;
    Ok(json!({"trajectory": trajectory}))
}

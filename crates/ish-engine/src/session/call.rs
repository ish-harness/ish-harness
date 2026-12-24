//! The JSON form of the session operations, one for ACP, HTTP and the SDKs: the members of a
//! request in, the answer out. An adapter only finds the operation's name and its members.

use super::permissions::trust_refusal;
use super::{Session, SessionHost};
use ish_data_plane::events::UiError;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// The members of a request. Each is taken once; what is left over is refused.
struct Members(Map<String, Value>);

impl Members {
    /// A null member is one that was left out.
    fn new(mut members: Map<String, Value>) -> Self {
        members.retain(|_, value| !value.is_null());
        Self(members)
    }

    fn optional<T: DeserializeOwned>(&mut self, name: &str) -> Result<Option<T>, UiError> {
        let Some(value) = self.0.remove(name) else {
            return Ok(None);
        };
        let read = serde_json::from_value(value);
        read.map(Some)
            .map_err(|error| UiError::invalid_argument(format!("'{name}': {error}")))
    }

    fn required<T: DeserializeOwned>(&mut self, name: &str) -> Result<T, UiError> {
        self.optional(name)?
            .ok_or_else(|| UiError::invalid_request(format!("'{name}' is missing")))
    }

    /// Everything that was not taken, as one request.
    fn rest<T: DeserializeOwned>(self) -> Result<T, UiError> {
        serde_json::from_value(Value::Object(self.0)).map_err(|error| bad_member(&error))
    }

    fn end(self) -> Result<(), UiError> {
        match self.0.keys().next() {
            None => Ok(()),
            Some(name) => Err(UiError::invalid_request(format!("unknown member '{name}'"))),
        }
    }
}

/// A member that is missing or that nobody knows makes the request invalid; a value that is not one
/// of its member's makes the argument invalid.
fn bad_member(error: &serde_json::Error) -> UiError {
    let text = error.to_string();
    if text.starts_with("missing field") || text.starts_with("unknown field") {
        UiError::invalid_request(text)
    } else {
        UiError::invalid_argument(text)
    }
}

fn answer(value: impl Serialize) -> Result<Value, UiError> {
    serde_json::to_value(value).map_err(|error| UiError::invalid_request(error.to_string()))
}

/// Run a session operation that needs no session: `session.search`, `session.list`.
pub async fn call_host(
    host: &SessionHost,
    operation: &str,
    members: Map<String, Value>,
) -> Result<Value, UiError> {
    let members = Members::new(members);
    match operation {
        "session.search" => answer(host.search(members.rest()?).await?),
        "session.list" => answer(host.list(&members.rest()?)?),
        other => Err(unknown(other)),
    }
}

/// Whether an operation works with what only an open session has: the record of what it changed, or its rules, folders
/// and trust. A client's request for one opens a stored session of this agent first.
pub(crate) fn reads_record(operation: &str) -> bool {
    matches!(
        operation,
        "session.checkpoints"
            | "session.preview_checkpoint"
            | "session.restore_checkpoint"
            | "session.clear_checkpoint_files"
            | "session.changes"
            | "session.rules"
            | "session.remove_rule"
            | "session.trust"
            | "session.set_trust"
            | "session.add_folder"
            | "session.remove_folder"
    )
}

/// Run a session operation on the session `id`.
pub async fn call(
    host: &SessionHost,
    operation: &str,
    id: &str,
    members: Map<String, Value>,
) -> Result<Value, UiError> {
    call_from(host, operation, id, members, true).await
}

/// [`call`] for a caller that may trust folders only when `may_trust`.
pub(crate) async fn call_from(
    host: &SessionHost,
    operation: &str,
    id: &str,
    members: Map<String, Value>,
    may_trust: bool,
) -> Result<Value, UiError> {
    let mut members = Members::new(members);
    match operation {
        // these work on a session that is not open
        "session.info" => {
            members.end()?;
            super::confinement_known().await;
            answer(host.info(id)?)
        }
        "session.set_title" => {
            let title: String = members.required("title")?;
            members.end()?;
            Ok(json!({ "title": host.set_title(id, &title).await? }))
        }
        "session.history" => answer(host.history(id, members.rest()?)?),
        "session.fork" => {
            let checkpoint: Option<String> = members.optional("checkpoint_id")?;
            members.end()?;
            answer(host.fork(id, checkpoint.as_deref()).await?)
        }
        "session.delete" => {
            members.end()?;
            answer(host.delete_session(id).await?)
        }
        _ => call_open(&host.session(id)?, operation, members, may_trust).await,
    }
}

async fn call_open(
    session: &Arc<Session>,
    operation: &str,
    mut members: Members,
    may_trust: bool,
) -> Result<Value, UiError> {
    match operation {
        "session.enqueue" => answer(session.enqueue(members.rest()?).await?),
        "session.queue" => {
            members.end()?;
            answer(session.queue()?)
        }
        "session.update_queued" => {
            let id: String = members.required("message_id")?;
            answer(session.update_queued(&id, members.rest()?).await?)
        }
        "session.remove_queued" => {
            let id: String = members.required("message_id")?;
            members.end()?;
            session.remove_queued(&id)?;
            Ok(json!({}))
        }
        "session.resume_queue" => {
            members.end()?;
            answer(session.resume_queue().await?)
        }
        "session.answer_question" => {
            let id: String = members.required("request_id")?;
            let outcome = session.answer_question(&id, members.rest()?)?;
            Ok(json!({ "outcome": outcome }))
        }
        "session.answer_plan" => {
            let id: String = members.required("request_id")?;
            let outcome = session.answer_plan(&id, members.rest()?)?;
            Ok(json!({ "outcome": outcome }))
        }
        "session.rules" => {
            members.end()?;
            Ok(json!({ "rules": session.rules()? }))
        }
        "session.remove_rule" => {
            let id: String = members.required("rule_id")?;
            members.end()?;
            session.remove_rule_from(&id, may_trust)?;
            Ok(json!({}))
        }
        "session.trust" => {
            members.end()?;
            Ok(json!({ "folders": session.trust().await? }))
        }
        "session.set_trust" if !may_trust => Err(trust_refusal()),
        "session.set_trust" => answer(session.set_trust_from(members.rest()?, may_trust).await?),
        "session.add_folder" => {
            let path: String = members.required("path")?;
            members.end()?;
            answer(session.add_folder(&path).await?)
        }
        "session.remove_folder" => {
            let path: String = members.required("path")?;
            members.end()?;
            answer(session.remove_folder(&path).await?)
        }
        "session.checkpoints" => {
            members.end()?;
            answer(session.checkpoints().await?)
        }
        "session.preview_checkpoint" => {
            let id: String = members.required("checkpoint_id")?;
            answer(session.preview_checkpoint(&id, members.rest()?).await?)
        }
        "session.restore_checkpoint" => {
            let id: String = members.required("checkpoint_id")?;
            answer(session.restore_checkpoint(&id, members.rest()?).await?)
        }
        "session.clear_checkpoint_files" => {
            let through: Option<String> = members.optional("through_checkpoint_id")?;
            members.end()?;
            answer(session.clear_checkpoint_files(through.as_deref()).await?)
        }
        "session.changes" => answer(session.changes(members.rest()?).await?),
        "session.compact" => {
            let instructions: Option<String> = members.optional("instructions")?;
            members.end()?;
            answer(session.compact(instructions.as_deref()).await?)
        }
        "session.jobs" => {
            members.end()?;
            Ok(json!({ "jobs": session.jobs_listed().await }))
        }
        "session.end_job" => {
            let id: String = members.required("job_id")?;
            members.end()?;
            let end = session.end_job(&id).await?;
            Ok(json!({"job_id": end.job_id, "exit_code": end.exit_code, "signal": end.signal}))
        }
        "session.job_output" => {
            let id: String = members.required("job_id")?;
            answer(session.job_output(&id, members.rest()?).await?)
        }
        other => Err(unknown(other)),
    }
}

fn unknown(operation: &str) -> UiError {
    UiError::invalid_request(format!("no session operation '{operation}'"))
}

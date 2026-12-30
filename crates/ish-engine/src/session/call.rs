//! The JSON form of the session operations, one for ACP, HTTP and the SDKs: the members of a
//! request in, the answer out. An adapter only finds the operation's name and its members.

use super::permissions::trust_refusal;
use super::{Session, SessionHost};
use crate::request_members::{fields_of, only_declared, unknown_option};
use ish_data_plane::events::{ContentPart, UiError};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// The members of a request. Each is taken once; what is left over is refused.
struct Members {
    left: Map<String, Value>,
    /// The names asked for so far: what the operation declares beside the fields of [`Self::rest`].
    taken: Vec<&'static str>,
}

impl Members {
    /// A null member is one that was left out.
    fn new(mut members: Map<String, Value>) -> Self {
        members.retain(|_, value| !value.is_null());
        Self {
            left: members,
            taken: Vec::new(),
        }
    }

    fn optional<T: DeserializeOwned>(&mut self, name: &'static str) -> Result<Option<T>, UiError> {
        self.taken.push(name);
        let Some(value) = self.left.remove(name) else {
            return Ok(None);
        };
        let read = serde_json::from_value(value);
        read.map(Some)
            .map_err(|error| UiError::invalid_argument(format!("'{name}': {error}")))
    }

    fn required<T: DeserializeOwned>(&mut self, name: &'static str) -> Result<T, UiError> {
        self.optional(name)?
            .ok_or_else(|| UiError::invalid_request(format!("'{name}' is missing")))
    }

    /// Everything that was not taken, as one request.
    fn rest<T: DeserializeOwned>(self) -> Result<T, UiError> {
        let mut declared = self.taken;
        declared.extend_from_slice(fields_of::<T>());
        only_declared(&self.left, &declared)?;
        serde_json::from_value(Value::Object(self.left)).map_err(|error| bad_member(&error))
    }

    /// The member `parts`, where it is a list, holds prompt parts ([`prompt_parts`]).
    fn check_parts(&self) -> Result<(), UiError> {
        match self.left.get("parts") {
            Some(parts) if parts.is_array() => prompt_parts(parts).map(drop),
            _ => Ok(()),
        }
    }

    fn end(self) -> Result<(), UiError> {
        only_declared(&self.left, &self.taken)
    }
}

/// A member that is missing makes the request invalid; a value that is not one of its member's makes
/// the argument invalid. A member nothing declares is refused in [`Members::rest`] before it is read; one of
/// a nested object is refused by serde, whose words become the same ones here.
fn bad_member(error: &serde_json::Error) -> UiError {
    let text = error.to_string();
    if text.starts_with("missing field") {
        UiError::invalid_request(text)
    } else {
        UiError::invalid_argument(undeclared_words(&text).unwrap_or(text))
    }
}

/// serde's refusal of a member a `deny_unknown_fields` type does not have (``unknown field `x`, expected ..``), in
/// the words of every such refusal; `None` for any other text.
fn undeclared_words(text: &str) -> Option<String> {
    let rest = text.strip_prefix("unknown field `")?;
    let (name, listed) = rest.rsplit_once("`, expected ").or_else(|| {
        rest.strip_suffix("`, there are no fields")
            .map(|name| (name, ""))
    })?;
    // every other piece between backticks is a name
    let options: Vec<&str> = listed.split('`').skip(1).step_by(2).collect();
    Some(unknown_option(name, &options))
}

/// The members a part of `kind` has, as a caller writes them.
fn part_members(kind: &str) -> &'static [&'static str] {
    match kind {
        "text" => &["type", "text"],
        "image" => &["type", "data", "media_type", "uri"],
        "resource_link" => &["type", "uri", "name", "mime_type", "description"],
        _ => &["type", "uri", "text", "blob", "mime_type"],
    }
}

/// The parts of a prompt a caller sends, however it sends them: the shape a session tells them in.
/// A kind that is none, and a member its kind does not have, are refused: nothing is dropped.
pub fn prompt_parts(parts: &Value) -> Result<Vec<ContentPart>, UiError> {
    let refused = |what: String| UiError::invalid_request(format!("invalid content part: {what}"));
    let read: Vec<ContentPart> =
        serde_json::from_value(parts.clone()).map_err(|error| refused(error.to_string()))?;
    for (given, part) in parts.as_array().into_iter().flatten().zip(&read) {
        let held = serde_json::to_value(part).map_err(|error| refused(error.to_string()))?;
        let mut members = given.as_object().into_iter().flatten();
        // a null member is one that was left out
        if let Some((name, _)) = members.find(|(name, v)| !v.is_null() && held.get(name).is_none())
        {
            let kind = held["type"].as_str().unwrap_or_default();
            return Err(UiError::invalid_argument(format!(
                "invalid content part: {}",
                unknown_option(name, part_members(kind))
            )));
        }
    }
    Ok(read)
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
        "session.enqueue" => {
            members.check_parts()?;
            answer(session.enqueue(members.rest()?).await?)
        }
        "session.queue" => {
            members.end()?;
            answer(session.queue()?)
        }
        "session.update_queued" => {
            let id: String = members.required("message_id")?;
            members.check_parts()?;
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

#[cfg(test)]
mod declared_tests {
    use super::*;
    use ish_data_plane::events as ops;

    /// Every request read whole says the names it declares; one that named none would refuse every member.
    #[test]
    fn every_request_of_an_operation_names_its_members() {
        for names in [
            fields_of::<ops::ListRequest>(),
            fields_of::<ops::SearchRequest>(),
            fields_of::<ops::HistoryRequest>(),
            fields_of::<ops::EnqueueRequest>(),
            fields_of::<ops::QueuedChange>(),
            fields_of::<ops::QuestionAnswer>(),
            fields_of::<ops::PlanAnswer>(),
            fields_of::<ops::SetTrust>(),
            fields_of::<ops::PreviewRequest>(),
            fields_of::<ops::RestoreRequest>(),
            fields_of::<ops::ChangesRequest>(),
            fields_of::<ops::JobOutputRequest>(),
            fields_of::<ops::McpServerSpec>(),
            fields_of::<ops::NameValue>(),
        ] {
            assert!(!names.is_empty());
        }
    }

    #[test]
    fn a_nested_member_nothing_declares_is_refused_in_the_same_words() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct One {
            a: Option<u8>,
        }
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Three {
            a: Option<u8>,
            c: Option<u8>,
            b: Option<u8>,
        }
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Empty {}
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Outer {
            #[serde(default)]
            one: Vec<One>,
            three: Option<Three>,
            none: Option<Empty>,
        }
        for (given, words) in [
            (
                json!({"one": [{"zz": 1}]}),
                "unknown option 'zz'; options are [a]",
            ),
            (
                json!({"three": {"z`z": 1}}),
                "unknown option 'z`z'; options are [a, b, c]",
            ),
            (
                json!({"none": {"zz": 1}}),
                "unknown option 'zz'; options are []",
            ),
        ] {
            let error = bad_member(&serde_json::from_value::<Outer>(given).unwrap_err());
            assert_eq!(
                error.code,
                ish_data_plane::events::UiErrorCode::InvalidArgument
            );
            assert_eq!(error.message, words);
        }
    }

    #[test]
    fn a_part_has_the_members_listed_for_its_kind() {
        let parts = [
            ContentPart::Text { text: "a".into() },
            ContentPart::Image {
                data: "d".into(),
                mime_type: "m".into(),
                uri: Some("u".into()),
            },
            ContentPart::ResourceLink {
                uri: "u".into(),
                name: "n".into(),
                mime_type: Some("m".into()),
                description: Some("d".into()),
            },
            ContentPart::Resource {
                uri: "u".into(),
                text: Some("t".into()),
                blob: Some("b".into()),
                mime_type: Some("m".into()),
            },
        ];
        for part in parts {
            let held = serde_json::to_value(&part).unwrap();
            let mut names: Vec<&str> = held
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let mut listed = part_members(held["type"].as_str().unwrap()).to_vec();
            names.sort_unstable();
            listed.sort_unstable();
            assert_eq!(names, listed);
        }
    }
}

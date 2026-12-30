//! Host persistence for `agent.run`: the 0.1.2 Python duck-typed persistence object
//! (`start_trace`, `get_session_history`, `log_span`, `end_trace`, `save_session_message`) as a
//! Rust-owned protocol every SDK serves through its tool callback.
//!
//! The run request names the hooks the host implements (`host_persistence`); Rust calls each one
//! through the tool callback under [`HOST_PERSISTENCE_CALLBACK_NAME`] with `{"hook": <name>, ...}`
//! and decides everything else: when each hook runs, which spans are logged
//! (`persistence.plan_run_spans`), their ids (`sp_<entity_type>_<trace>_<index>_<6 hex>`), which
//! messages are new to the session, and which failures are ignored (`start_trace` and
//! `end_trace`, as in 0.1.2) or fail the run (the other three). A hook that answers a blocking run
//! with a pending awaitable is not a failure of the hook but a handler the run can never complete:
//! it ends the run with `async_handler_in_sync_call` whichever hook it is, in every SDK.

use super::{
    call_host_tool_callback, plan_run_spans, run_on_shared_ffi_runtime, IshToolCallCallback,
    IshToolResultFreeCallback, HOST_PERSISTENCE_CALLBACK_NAME,
};
use crate::types::ChatMessage;
use serde_json::{json, Value};

/// Every hook of a host persistence object, in the order a run calls them.
pub(crate) const HOST_PERSISTENCE_HOOKS: [&str; 5] = [
    "start_trace",
    "get_session_history",
    "log_span",
    "end_trace",
    "save_session_message",
];

/// The host persistence hooks of one run and the tool callback that serves them.
pub(crate) struct HostPersistence {
    hooks: Vec<String>,
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    started: std::time::Instant,
}

/// What a run continues from: the run history, the persisted session history and the caller's history.
type Begun = (Option<Vec<ChatMessage>>, Vec<ChatMessage>, Vec<ChatMessage>);

/// Seconds since the Unix epoch.
fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// The hooks `request` asks a host store to serve, when it asks for one; the refusal of a
/// `host_persistence` no run takes.
pub(super) fn hooks_of(request: &Value) -> Result<Option<Vec<String>>, String> {
    let hooks: Vec<String> = match request.get("host_persistence") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Bool(true)) => HOST_PERSISTENCE_HOOKS.map(str::to_string).to_vec(),
        Some(Value::Object(object)) => match object.get("hooks") {
            None | Some(Value::Null) => HOST_PERSISTENCE_HOOKS.map(str::to_string).to_vec(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .filter(|hook| HOST_PERSISTENCE_HOOKS.contains(hook))
                        .map(str::to_string)
                        .ok_or_else(|| {
                            super::invalid_argument(format!(
                                "host_persistence.hooks entries must be among {}",
                                HOST_PERSISTENCE_HOOKS.join(", ")
                            ))
                        })
                })
                .collect::<Result<_, _>>()?,
            Some(_) => {
                return Err(crate::ffi::invalid_type(
                    "host_persistence.hooks must be an array",
                ))
            }
        },
        Some(_) => {
            return Err(crate::ffi::invalid_type(
                "host_persistence must be a boolean or an object",
            ))
        }
    };
    // No hooks ask for nothing, as no tools do: nothing is stored by the host.
    if hooks.is_empty() {
        return Ok(None);
    }
    if request
        .get("persistence_handle")
        .is_some_and(|handle| !handle.is_null())
    {
        return Err(super::invalid_argument(
            "host_persistence cannot be combined with persistence_handle (use one store)",
        ));
    }
    Ok(Some(hooks))
}

impl HostPersistence {
    /// The hooks `host_persistence` declares (`true`: all five; `{"hooks": [...]}`: those), or
    /// `None` when the request has none. A declared host persistence needs a tool callback and
    /// cannot be combined with a Rust `persistence_handle`.
    pub(crate) fn from_request(
        request: &Value,
        callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    ) -> Result<Option<Self>, String> {
        let Some(hooks) = hooks_of(request)? else {
            return Ok(None);
        };
        let (callback, release, user_data) = callbacks.ok_or_else(|| {
            crate::ffi::invalid_argument(
                "host_persistence requires the host tool callback that serves its hooks",
            )
        })?;
        Ok(Some(Self {
            hooks,
            callback,
            release,
            user_data,
            started: std::time::Instant::now(),
        }))
    }

    fn has(&self, hook: &str) -> bool {
        self.hooks.iter().any(|declared| declared == hook)
    }

    /// Call `hook` with `fields`; `Ok(None)` when the host does not implement it.
    fn call(&self, hook: &str, fields: Value) -> Result<Option<Value>, String> {
        if !self.has(hook) {
            return Ok(None);
        }
        let mut arguments = json!({"hook": hook});
        if let (Some(target), Value::Object(fields)) = (arguments.as_object_mut(), fields) {
            target.extend(fields);
        }
        let (status, output, failure) = run_on_shared_ffi_runtime(call_host_tool_callback(
            self.callback,
            self.release,
            self.user_data,
            HOST_PERSISTENCE_CALLBACK_NAME,
            arguments.to_string(),
            true,
        ))??;
        if status != 0 {
            // A failed hook whose error ends the run names it; an ignored one is dropped.
            let (failure, message) = super::host_failure::parse_reported(
                failure,
                "tool",
                Some(HOST_PERSISTENCE_CALLBACK_NAME),
                &output,
            );
            return Err(super::host_failure::tag(failure, message));
        }
        if output.trim().is_empty() {
            return Ok(Some(Value::Null));
        }
        super::parse_host_json(&output).map(Some).map_err(|error| {
            let reason = super::json_reason(&error);
            format!("host persistence {hook} returned invalid JSON: {reason}")
        })
    }

    /// The outcome of a hook whose failure is ignored: `Ok` for a failure, except a hook that
    /// answered a blocking run with a pending awaitable (`async_handler_in_sync_call`), which ends
    /// the run like any other hook's failure.
    fn ignore_failure(result: Result<Option<Value>, String>) -> Result<(), String> {
        match result {
            Err(error)
                if super::host_failure::outcome_of(&error).is_some_and(|outcome| {
                    outcome.code == ish_data_plane::host_error::ASYNC_HANDLER_IN_SYNC_CALL
                }) =>
            {
                Err(error)
            }
            _ => Ok(()),
        }
    }

    fn duration_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    /// `start_trace` (a failure is ignored, a pending answer is not), then the session history the host holds for
    /// `session_id`: the history the run continues is that history followed by the caller's.
    /// Returns `(run history, persisted session history, caller's history)`, each with the arguments of its tool calls as
    /// objects, as the run holds them.
    pub(crate) fn begin(
        &self,
        trace_id: &str,
        agent_name: &str,
        user_prompt: &str,
        session_id: Option<&str>,
        mut caller_history: Option<Vec<ChatMessage>>,
    ) -> Result<Begun, String> {
        if let Some(history) = caller_history.as_mut() {
            ish_data_plane::types::object_arguments(history);
        }
        let caller = caller_history.clone().unwrap_or_default();
        Self::ignore_failure(self.call(
            "start_trace",
            json!({"trace_id": trace_id, "agent_name": agent_name, "input_prompt": crate::caps::jobs::current_run_masker().map_or_else(
                       || ish_data_plane::redact::Redactor::default().mask(user_prompt),
                       |masker| masker.mask(user_prompt),
                   ),
                   "start_time": now_seconds()}),
        ))?;
        let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
            return Ok((caller_history, Vec::new(), caller));
        };
        let persisted: Vec<ChatMessage> = match self
            .call("get_session_history", json!({"session_id": session_id}))?
        {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => serde_json::from_value(value).map_err(|error| {
                format!("host persistence get_session_history returned invalid messages: {error}")
            })?,
        };
        if persisted.is_empty() {
            return Ok((caller_history, persisted, caller));
        }
        // After a compaction the run goes on from the summary, not from the rows it replaced.
        let persisted = crate::runner::transcript::stored_model_history(persisted);
        let mut history = persisted.clone();
        history.extend(caller_history.unwrap_or_default());
        Ok((Some(history), persisted, caller))
    }

    /// After a successful run: one `log_span` per planned span of the run's new messages, then
    /// `end_trace` (a failure is ignored, a pending answer is not), then `save_session_message` for each message the
    /// session does not hold yet.
    #[allow(clippy::too_many_arguments)] // The run facts the 0.1.2 finalizer read.
    pub(crate) fn finish(
        &self,
        trace_id: &str,
        result: &Value,
        history_before_run: &[ChatMessage],
        user_prompt: &str,
        session_id: Option<&str>,
        persisted: &[ChatMessage],
        caller_history: &[ChatMessage],
    ) -> Result<(), String> {
        let history: Vec<ChatMessage> =
            serde_json::from_value(result.get("history").cloned().unwrap_or_else(|| json!([])))
                .map_err(|error| format!("agent.run produced an invalid history: {error}"))?;
        let new_messages = crate::runner::transcript::new_run_history_messages(
            &history,
            history_before_run,
            user_prompt,
        );
        let usages = result
            .get("model_usages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let planned = plan_run_spans(
            &serde_json::to_value(&new_messages)
                .map_err(|error| error.to_string())?
                .as_array()
                .cloned()
                .unwrap_or_default(),
            &usages,
        );
        for span in planned {
            let entity_type = span["entity_type"].as_str().unwrap_or("model");
            let index = match &span["index"] {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let span_id =
                crate::protocols::new_id(&format!("sp_{entity_type}_{trace_id}_{index}_"), 6);
            self.call(
                "log_span",
                json!({"trace_id": trace_id, "span_id": span_id, "parent_span_id": null,
                       "entity_type": entity_type, "entity_name": span["entity_name"],
                       "input_payload": {}, "output_payload": span["output"]}),
            )?;
        }
        Self::ignore_failure(self.call(
            "end_trace",
            json!({"trace_id": trace_id,
                   "output_response": result.get("content").cloned().unwrap_or_else(|| json!("")),
                   "end_time": now_seconds(), "duration_ms": self.duration_ms()}),
        ))?;
        let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
            return Ok(());
        };
        if !self.has("save_session_message") {
            return Ok(());
        }
        for message in crate::runner::transcript::messages_after_persisted_session_prefix(
            &history,
            persisted,
            user_prompt,
            caller_history,
        ) {
            self.call(
                "save_session_message",
                json!({"session_id": session_id, "role": message.role, "content": message.content,
                       "tool_calls": message.tool_calls, "tool_call_id": message.tool_call_id,
                       "name": message.name}),
            )?;
        }
        Ok(())
    }

    /// A stream the consumer closed early ends the trace as cancelled (a failure is ignored).
    pub(crate) fn cancelled(&self, trace_id: &str) {
        let _ = self.call(
            "end_trace",
            json!({"trace_id": trace_id, "error": "StreamCancelled: consumer closed the stream",
                   "status": "cancelled", "end_time": now_seconds(),
                   "duration_ms": self.duration_ms()}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn unused(
        _: *const std::ffi::c_char,
        _: *const std::ffi::c_char,
        _: *mut *const std::ffi::c_char,
        _: *mut std::ffi::c_void,
    ) -> i32 {
        1
    }

    unsafe extern "C" fn released(_: *const std::ffi::c_char, _: *mut std::ffi::c_void) {}

    #[test]
    fn a_history_begins_with_object_arguments_with_and_without_a_session() {
        // no hook declared: the host is not called
        let persistence = HostPersistence {
            hooks: Vec::new(),
            callback: unused,
            release: released,
            user_data: 0,
            started: std::time::Instant::now(),
        };
        let given: Vec<ChatMessage> =
            serde_json::from_value(json!([{"role": "assistant", "content": [],
            "tool_calls": [{"id": "call_1", "name": "ship", "arguments": "{\"to\": 1}"}]}]))
            .unwrap();
        for session in [None, Some(""), Some("s")] {
            let (run, _, caller) = persistence
                .begin("trace", "agent", "x", session, Some(given.clone()))
                .unwrap();
            for history in [run.unwrap(), caller] {
                let call = &history[0].tool_calls.as_ref().unwrap()[0];
                assert_eq!(call.arguments, json!({"to": 1}), "{session:?}");
            }
        }
    }
}

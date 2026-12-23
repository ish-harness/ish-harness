//! One turn of a session: build the agent, run the loop with the session's cancellation token,
//! translate the loop's [`StreamEvent`]s into core events, and end the turn with `turn_end`.

use super::gate::GatedTool;
use super::{InFlightCall, Session, SessionFiles, TurnBuild};
use crate::types::{ChatMessage, MessagePart, StreamEvent};
use crate::CoreRunner;
use ish_data_plane::events::{kind, tool_locations, ContentPart, StopReason, ToolKind, UiError};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    /// The session whose turn is running on this task: lets a subagent's run forward its events.
    static CURRENT_SESSION: Arc<Session>;
}

/// Forward an event a subagent produced to its parent's session stream. Returns `false` outside a
/// session turn. Each forwarded event gets the parent's next `sequence`, `parent_tool_call_id`,
/// and keeps the subagent's own `sequence` as `child_sequence`.
pub fn forward_child_event(parent_tool_call_id: &str, event: StreamEvent) -> bool {
    CURRENT_SESSION
        .try_with(|session| session.forward_child_event(parent_tool_call_id, event))
        .is_ok()
}

/// The current turn's session, captured so a spawned task can keep forwarding child events:
/// `let scope = current_scope(); tokio::spawn(async move { match scope { Some(s) => s.run(work).await, None => work.await } })`.
#[derive(Clone)]
pub struct SessionScope(Arc<Session>);

impl SessionScope {
    pub(super) fn session(&self) -> &Arc<Session> {
        &self.0
    }

    pub async fn run<F: std::future::Future>(&self, future: F) -> F::Output {
        let owner = Some(self.0.id.clone());
        CURRENT_SESSION
            .scope(
                self.0.clone(),
                ish_caps::jobs::with_job_owner(owner, future),
            )
            .await
    }
}

pub fn current_scope() -> Option<SessionScope> {
    CURRENT_SESSION
        .try_with(|session| SessionScope(session.clone()))
        .ok()
}

pub(crate) fn tool_title(tool: &str, arguments: &Value) -> String {
    let command = arguments.get("command").and_then(Value::as_str);
    if let Some(command) = command {
        let first: String = command
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        return first;
    }
    match tool_locations(arguments)
        .first()
        .and_then(|l| l["path"].as_str().map(str::to_string))
    {
        Some(path) => format!("{tool} {path}"),
        None => tool.to_string(),
    }
}

const DIFF_FILE_CAP: u64 = 1024 * 1024;

/// The file a call names, as the file tools find it: against the session's folder, with `.` and
/// `..` folded by name (`src/new/../f.txt` is `src/f.txt` even when `src/new` does not exist).
fn resolve(cwd: Option<&str>, path: &str) -> std::path::PathBuf {
    use std::path::Component;
    let path = std::path::Path::new(path);
    let joined = match cwd {
        Some(cwd) if path.is_relative() => std::path::Path::new(cwd).join(path),
        _ => path.to_path_buf(),
    };
    let mut out = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `details.kind` of the error a prompt is refused with when one of its images cannot be used.
const INVALID_IMAGE: &str = "invalid_image";

/// The prompt's parts, once every image among them is known to be one: it has data, its media
/// type is an image type, and it decodes. A prompt with any other image is refused here, before
/// its turn starts: nothing of it is stored and no model is called.
pub(super) async fn decodable_prompt(parts: Vec<ContentPart>) -> Result<Vec<ContentPart>, UiError> {
    if !parts
        .iter()
        .any(|part| matches!(part, ContentPart::Image { .. }))
    {
        return Ok(parts);
    }
    let checked = tokio::task::spawn_blocking(move || {
        // decoding only: the limits of the turn's model are applied when the turn builds its message
        let mut policy = ish_models::images::ImagePolicy::new(true, None);
        policy.max_edge_px = u32::MAX;
        policy.max_bytes = u64::MAX;
        let invalid = parts
            .iter()
            .enumerate()
            .find_map(|(index, part)| match part {
                ContentPart::Image {
                    data, mime_type, ..
                } => {
                    let reason = if data.trim().is_empty() {
                        Some("the image has no data".to_string())
                    } else if !mime_type.starts_with("image/") {
                        Some(format!("'{mime_type}' is not an image media type"))
                    } else {
                        decoding(|| ish_models::images::prepare_image(mime_type, data, &policy))
                            .err()
                    };
                    reason.map(|reason| (index, reason))
                }
                _ => None,
            });
        (parts, invalid)
    })
    .await;
    match checked {
        Ok((parts, None)) => Ok(parts),
        Ok((_, Some((index, reason)))) => Err(UiError::new(
            ish_data_plane::events::UiErrorCode::InvalidArgument,
            format!("prompt part {index} is an image that cannot be used: {reason}"),
        )
        .with_details(json!({"kind": INVALID_IMAGE, "index": index, "reason": reason}))),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(UiError::invalid_request(format!(
            "the prompt's images were not checked: {error}"
        ))),
    }
}

/// Run an image decode: a decoder that panics on an image refuses that image, instead of taking
/// the caller (and over ACP the whole server) with it. This holds where panics unwind (debug and
/// test builds): the release profile sets `panic = "abort"`, and there such a panic ends the
/// process.
fn decoding<T>(decode: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode))
        .unwrap_or_else(|_| Err("the image could not be decoded".to_string()))
}

/// The prompt as the loop takes it: each run of text-like parts as one text part (joined as
/// `prompt_text` joins them) and each image as it came. The run holds the images to the model's
/// limits.
fn message_parts(parts: &[ContentPart]) -> Vec<MessagePart> {
    let mut content: Vec<MessagePart> = Vec::new();
    let mut after_text = false;
    for part in parts {
        match part {
            ContentPart::Image {
                data, mime_type, ..
            } => {
                content.push(MessagePart::image(mime_type.clone(), data.clone()));
                after_text = false;
            }
            other => {
                let Some(text) = other.model_text() else {
                    continue;
                };
                match content.last_mut() {
                    Some(MessagePart::Text { text: joined }) if after_text => {
                        joined.push_str("\n\n");
                        joined.push_str(&text);
                    }
                    _ => content.push(MessagePart::text(text)),
                }
                after_text = true;
            }
        }
    }
    content
}

fn read_small(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > DIFF_FILE_CAP {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// The text of `path` before an edit, where it can be looked up: on this machine alone.
fn text_before(session: &Session, path: &str) -> Option<String> {
    match session.factory().files() {
        SessionFiles::Machine => read_small(&resolve(session.cwd().as_deref(), path)),
        SessionFiles::Sandbox(_) | SessionFiles::Several => None,
    }
}

/// The change a finished edit made to `path`: `None` when the file cannot be shown or is as it was.
fn edit_diff(session: &Session, path: &str, old_text: &Option<String>) -> Option<Value> {
    let cwd = session.cwd();
    let (old_text, new_text) = match session.factory().files() {
        SessionFiles::Machine => (
            old_text.clone(),
            read_small(&resolve(cwd.as_deref(), path))?,
        ),
        SessionFiles::Sandbox(sandbox) => {
            let change = sandbox.take_change(session.id(), cwd.as_deref(), path)?;
            (change.old_text, change.new_text)
        }
        SessionFiles::Several => return None,
    };
    (old_text.as_ref() != Some(&new_text))
        .then(|| json!({"path": path, "old_text": old_text, "new_text": new_text}))
}

/// The edits one subagent run has in progress: the text of each file before its call, by call id, so
/// the call's end shows the change as an edit of the session's own does.
#[derive(Default)]
pub(crate) struct ChildEdits(std::collections::HashMap<String, (String, Option<String>)>);

impl ChildEdits {
    /// Notes the start of an edit, and gives its end the `diff`. Nothing outside a session turn.
    pub(crate) fn note(&mut self, event: &mut StreamEvent) {
        let (start, end) = (
            event.event_type == "tool_start",
            event.event_type == "tool_end",
        );
        let text = |key: &str| event.data.get(key).and_then(Value::as_str);
        let Some(id) = text("id").filter(|_| start || end) else {
            return;
        };
        let Ok(session) = CURRENT_SESSION.try_with(|session| session.clone()) else {
            return;
        };
        if start {
            if text("name").map(ToolKind::of_tool) != Some(ToolKind::Edit) {
                return;
            }
            let locations = tool_locations(event.data.get("arguments").unwrap_or(&Value::Null));
            if let Some(path) = locations.first().and_then(|l| l["path"].as_str()) {
                let old_text = text_before(&session, path);
                self.0.insert(id.to_string(), (path.to_string(), old_text));
            }
            return;
        }
        let edit = self.0.remove(id);
        let completed = event.data.get("failed").and_then(Value::as_bool) != Some(true)
            && matches!(text("status"), None | Some("completed"));
        if let Some(diff) = edit
            .filter(|_| completed)
            .and_then(|(path, old_text)| edit_diff(&session, &path, &old_text))
        {
            event.data["diff"] = diff;
        }
    }
}

impl Session {
    pub(crate) fn forward_child_event(&self, parent_tool_call_id: &str, event: StreamEvent) {
        let child_sequence = event.sequence;
        for (kind, payload) in self.translate(event, false) {
            self.emit_with(
                &kind,
                payload,
                Some(parent_tool_call_id.to_string()),
                child_sequence,
            );
        }
    }

    /// Record an event of the running loop.
    pub(crate) fn ingest(&self, event: StreamEvent) {
        for (kind, payload) in self.translate(event, true) {
            self.emit(&kind, payload);
        }
    }

    /// Loop event → core events `(kind, payload)`. `track` records the call for diffs and the
    /// permission gate (the session's own calls, not a subagent's).
    fn translate(&self, event: StreamEvent, track: bool) -> Vec<(String, Value)> {
        let data = event.data;
        match event.event_type.as_str() {
            "token" | "thought" | "thinking" | "reasoning" => {
                let kind = if event.event_type == "token" {
                    kind::TOKEN
                } else {
                    kind::THOUGHT
                };
                let (text, attempt) = match &data {
                    Value::String(text) => (text.clone(), 1),
                    other => (
                        other
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        other.get("attempt").and_then(Value::as_u64).unwrap_or(1),
                    ),
                };
                vec![(kind.to_string(), json!({"text": text, "attempt": attempt}))]
            }
            "tool_start" => {
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = data
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = data.get("arguments").cloned().unwrap_or(Value::Null);
                let tool_kind = ToolKind::of_tool(&name);
                let locations = tool_locations(&arguments);
                if track {
                    let path = locations
                        .first()
                        .and_then(|l| l["path"].as_str())
                        .map(str::to_string);
                    let old_text = if tool_kind == ToolKind::Edit {
                        path.as_ref().and_then(|path| text_before(self, path))
                    } else {
                        None
                    };
                    self.in_flight.lock().push(InFlightCall {
                        id: id.clone(),
                        name: name.clone(),
                        path,
                        old_text,
                        kind: tool_kind,
                        locations: locations.clone(),
                        gated: false,
                        rejected: false,
                        terminal_id: None,
                        signal: None,
                        unfinished: false,
                    });
                }
                vec![(
                    kind::TOOL_START.to_string(),
                    json!({
                        "id": id, "name": name, "kind": tool_kind.as_str(),
                        "title": tool_title(&name, &arguments),
                        "arguments": arguments, "locations": locations,
                    }),
                )]
            }
            "tool_end" => {
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = data
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let result = data.get("result").cloned().unwrap_or(Value::Null);
                let call = if track {
                    let mut calls = self.in_flight.lock();
                    calls
                        .iter()
                        .position(|c| c.id == id)
                        .map(|i| calls.remove(i))
                } else {
                    None
                };
                let status = match data.get("status").and_then(Value::as_str) {
                    Some(status) => status.to_string(),
                    // The loop marks a call whose tool returned an error; a result's text
                    // (a grep hit, a compiler line) never makes a call failed.
                    None if call.as_ref().is_some_and(|c| c.rejected || c.unfinished)
                        || data.get("failed").and_then(Value::as_bool) == Some(true) =>
                    {
                        "failed".to_string()
                    }
                    None => "completed".to_string(),
                };
                let tool_kind = call
                    .as_ref()
                    .map(|c| c.kind)
                    .unwrap_or_else(|| ToolKind::of_tool(&name));
                let locations = call
                    .as_ref()
                    .map(|c| c.locations.clone())
                    .unwrap_or_else(|| {
                        tool_locations(data.get("arguments").unwrap_or(&Value::Null))
                    });
                let mut payload = Map::new();
                payload.insert("id".into(), json!(id));
                payload.insert("name".into(), json!(name));
                payload.insert("status".into(), json!(status));
                payload.insert("kind".into(), json!(tool_kind.as_str()));
                payload.insert("locations".into(), Value::Array(locations));
                payload.insert("result".into(), result);
                if let Some(path) = data.get("raw_output_path").filter(|p| !p.is_null()) {
                    payload.insert("raw_output_path".into(), path.clone());
                }
                if let Some(terminal) = call.as_ref().and_then(|c| c.terminal_id.as_ref()) {
                    payload.insert("terminal_id".into(), json!(terminal));
                }
                if let Some(signal) = call.as_ref().and_then(|c| c.signal.as_ref()) {
                    payload.insert("signal".into(), json!(signal));
                }
                let mut out = Vec::new();
                let diff = match &call {
                    Some(call) if status == "completed" && call.kind == ToolKind::Edit => call
                        .path
                        .as_ref()
                        .and_then(|path| edit_diff(self, path, &call.old_text)),
                    Some(_) => None,
                    // a subagent's: its run found the change ([`ChildEdits`])
                    None => data.get("diff").cloned(),
                };
                if let Some(diff) = diff {
                    payload.insert("diff".into(), diff);
                }
                out.push((kind::TOOL_END.to_string(), Value::Object(payload)));
                if name == "update_plan" && status == "completed" {
                    if let Some(entries) =
                        plan_entries(data.get("arguments"), &self.last_arguments(&id))
                    {
                        out.push((kind::PLAN.to_string(), json!({"entries": entries})));
                    }
                }
                out
            }
            // the loop's final event: the session ends the turn itself with `turn_end`
            "done" | "approval_required" => Vec::new(),
            other => {
                if other == kind::USAGE {
                    self.usage_streamed
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let payload = match data {
                    Value::Object(_) => data,
                    Value::Null => json!({}),
                    value => json!({"value": value}),
                };
                vec![(other.to_string(), payload)]
            }
        }
    }

    fn last_arguments(&self, id: &str) -> Value {
        self.plan_arguments.lock().remove(id).unwrap_or(Value::Null)
    }

    /// The turn's task: runs the loop and always ends with exactly one `turn_end`.
    pub(crate) async fn run_turn(
        self: &Arc<Self>,
        turn_id: String,
        parts: Vec<ContentPart>,
        cancel: CancellationToken,
    ) {
        let session = self.clone();
        // Background jobs the turn's shell calls start belong to this session (its job host lists them,
        // ends them and finds them again after a restart).
        let owner = Some(self.id.clone());
        CURRENT_SESSION
            .scope(
                session,
                ish_caps::jobs::with_job_owner(owner, async move {
                    self.run_turn_inner(turn_id, parts, cancel).await;
                }),
            )
            .await;
    }

    async fn run_turn_inner(
        self: &Arc<Self>,
        turn_id: String,
        parts: Vec<ContentPart>,
        cancel: CancellationToken,
    ) {
        let (mode, config, cwd, agent_options, history_values) = {
            let state = self.state.lock();
            (
                ish_data_plane::events::Mode::parse(&state.mode)
                    .unwrap_or(ish_data_plane::events::Mode::Auto),
                state.config.clone(),
                state.cwd.clone(),
                state.agent.clone(),
                state.history.clone(),
            )
        };
        let build = TurnBuild {
            session_id: &self.id,
            mode,
            config: &config,
            cwd: cwd.as_deref(),
            agent: agent_options.as_ref(),
            client: self.client_backend(),
            closing: self.closing.clone(),
            cancel: cancel.clone(),
        };
        let factory = self.factory();
        let agent = match factory.build_turn(&build) {
            Ok(agent) => agent,
            Err(error) => {
                let mut failure = json!(error);
                failure["code"] = json!(error.code.as_str());
                self.emit(kind::ERROR, failure.clone());
                self.end_turn(
                    &turn_id,
                    StopReason::Error,
                    Some(failure),
                    None,
                    String::new(),
                    false,
                );
                return;
            }
        };

        let mut tools: Vec<Arc<dyn ToolBackend>> = agent.tools;
        // MCP tools get names that are unique and short enough for every provider
        let taken = tools.iter().map(|tool| tool.name().to_string()).collect();
        tools.extend(super::mcp::session_tools(&self.mcp.lock().await, &taken));
        let delegation = if factory.wraps_client_tools() {
            self.client_backend()
                .map(|client| super::delegate::Delegation {
                    client,
                    session_id: self.id.clone(),
                    cwd: cwd.clone(),
                })
        } else {
            None
        };
        let gated: Vec<Arc<dyn ToolBackend>> = tools
            .into_iter()
            .map(|inner| {
                Arc::new(GatedTool::new(inner, self.clone(), delegation.clone()))
                    as Arc<dyn ToolBackend>
            })
            .collect();
        let barrier = agent.config.artifact_barrier.clone().unwrap_or_default();
        // The session keeps its compaction archives: a summary in the stored history points at
        // them, and every turn can read them.
        let archives = Arc::new(parking_lot::Mutex::new(
            self.state.lock().context_archives.clone(),
        ));
        let mut run_config = agent.config;
        run_config.context_archives = Some(archives.clone());
        let runner = CoreRunner::with_config(
            agent.model,
            gated,
            run_config.max_turns,
            barrier,
            run_config,
        );

        let history: Vec<ChatMessage> = history_values
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let prompt = message_parts(&parts);
        let partial = Arc::new(Mutex::new(String::new()));
        let sink_partial = partial.clone();
        let session = self.clone();
        // Chunks get the attempt of the model call they belong to; the partial text keeps only
        // the current attempt's chunks of the call in progress.
        let mut attempts = crate::turn_loop::ChunkAttempts::default();
        let mut call_start = 0usize;
        let host = agent.host;
        let told = host.clone();
        let mut on_event = move |event: StreamEvent| {
            if let Some(host) = &told {
                host.event(&event);
            }
            let event = attempts.number(event);
            match event.event_type.as_str() {
                "stream_retry" => sink_partial.lock().truncate(call_start),
                "usage" | "compaction" => call_start = sink_partial.lock().len(),
                _ => {}
            }
            if event.event_type == "token" {
                if let Some(text) = event.data.as_str() {
                    sink_partial.lock().push_str(text);
                } else if let Some(text) = event.data.get("text").and_then(Value::as_str) {
                    sink_partial.lock().push_str(text);
                }
            }
            if event.event_type == "tool_start"
                && event.data.get("name") == Some(&json!("update_plan"))
            {
                if let Some(id) = event.data.get("id").and_then(Value::as_str) {
                    session.plan_arguments.lock().insert(
                        id.to_string(),
                        event.data.get("arguments").cloned().unwrap_or(Value::Null),
                    );
                }
            }
            session.ingest(event);
        };
        let outcome = runner
            .run_with_parts_streaming_cancellable(
                uuid::Uuid::new_v4().to_string(),
                agent.system_prompt,
                prompt,
                Some(history),
                &mut on_event,
                cancel.clone(),
            )
            .await;
        let text = partial.lock().clone();
        // What the turn still asked of the host is over before its end is logged.
        if let Some(host) = &host {
            host.finish();
        }
        if let Some(failure) = host.as_ref().and_then(|host| host.failure()) {
            self.end_open_calls("failed");
            self.emit(kind::ERROR, failure.clone());
            self.end_turn(
                &turn_id,
                StopReason::Error,
                Some(failure),
                None,
                text,
                false,
            );
            return;
        }
        match outcome {
            Ok(result) => {
                let mut json = serde_json::to_value(&result).unwrap_or(Value::Null);
                let history = json
                    .as_object_mut()
                    .and_then(|o| o.remove("history"))
                    .and_then(|h| h.as_array().cloned())
                    .unwrap_or_default();
                let reason = json
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .and_then(StopReason::parse)
                    .unwrap_or(StopReason::EndTurn);
                {
                    let mut state = self.state.lock();
                    state.history = history;
                    state.context_archives = archives.lock().clone();
                }
                self.save_state();
                if reason == StopReason::Cancelled {
                    self.end_open_calls("cancelled");
                }
                self.end_turn(&turn_id, reason, None, Some(json), text, true);
            }
            Err(error) => {
                let cancelled = error.is_cancelled() || cancel.is_cancelled();
                self.end_open_calls(if cancelled { "cancelled" } else { "failed" });
                if cancelled {
                    self.end_turn(&turn_id, StopReason::Cancelled, None, None, text, false);
                } else {
                    let reason = match error {
                        crate::CoreRunnerError::ContextOverflow(_) => StopReason::ContextOverflow,
                        _ => StopReason::Error,
                    };
                    let mut failure = error.event_payload();
                    if let Some(host) = &host {
                        failure = host.error_payload(failure);
                    }
                    self.emit(kind::ERROR, failure.clone());
                    self.end_turn(&turn_id, reason, Some(failure), None, text, false);
                }
            }
        }
    }

    /// Calls the loop started and never ended (a cancel aborted them): end them.
    pub(super) fn end_open_calls(&self, status: &str) {
        let open: Vec<InFlightCall> = self.in_flight.lock().drain(..).collect();
        let how = match status {
            "failed" => "failed".to_string(),
            other => format!("was {other}"),
        };
        for call in open {
            self.emit(kind::TOOL_END, {
                let mut payload = json!({"id": call.id, "name": call.name, "status": status,
                           "kind": call.kind.as_str(), "locations": call.locations,
                           "result": format!("the call {how} before it finished")});
                if let Some(terminal) = call.terminal_id {
                    payload["terminal_id"] = json!(terminal);
                }
                if let Some(signal) = call.signal {
                    payload["signal"] = json!(signal);
                }
                payload
            });
        }
    }

    fn end_turn(
        &self,
        turn_id: &str,
        reason: StopReason,
        failure: Option<Value>,
        result: Option<Value>,
        partial_text: String,
        had_result: bool,
    ) {
        let mut result = result.unwrap_or_else(|| {
            json!({"content": partial_text, "stop_reason": reason.as_str(), "tool_calls_count": 0})
        });
        if let Some(object) = result.as_object_mut() {
            object
                .entry("stop_reason")
                .or_insert(json!(reason.as_str()));
            object.insert("jobs".into(), json!(self.jobs()));
            // The run reports the warnings of its own store, which may be this one.
            let known = object.get("warnings").and_then(Value::as_array);
            let mut warnings = known.cloned().unwrap_or_default();
            for warning in self.host.store.warnings().iter().map(|w| json!(w)) {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            if !warnings.is_empty() {
                object.insert("warnings".into(), Value::Array(warnings));
            }
        }
        // usage fallback: a loop that reported per-call usage only in its result
        if had_result {
            let streamed_usage = self
                .usage_streamed
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            if !streamed_usage {
                if let Some(usages) = result
                    .get("model_usages")
                    .and_then(Value::as_array)
                    .cloned()
                {
                    for usage in usages {
                        self.emit(kind::USAGE, usage);
                    }
                }
            }
        }
        let mut payload =
            json!({"turn_id": turn_id, "stop_reason": reason.as_str(), "result": result});
        if let Some(failure) = failure {
            payload["message"] = failure["message"].clone();
            payload["error"] = failure;
        }
        // The turn stops being the running one as its end is recorded (both under the turn lock):
        // a prompt sent as soon as the end arrives finds the session free, and a close sees either
        // the running turn or its end already in the log.
        let finished = {
            let mut active = self.active.lock();
            let finished = active.take();
            self.emit(kind::TURN_END, payload);
            finished
        };
        if let Some(turn) = finished {
            turn.done.cancel();
            self.turn_over.notify_waiters();
        }
    }
}

fn plan_entries(arguments: Option<&Value>, remembered: &Value) -> Option<Vec<Value>> {
    let steps = arguments
        .and_then(|a| a.get("steps"))
        .or_else(|| remembered.get("steps"))?
        .as_array()?;
    Some(
        steps
            .iter()
            .map(|step| {
                let content = step
                    .get("title")
                    .or_else(|| step.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let status = step
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "pending" | "in_progress" | "completed"))
                    .unwrap_or("pending");
                json!({"content": content, "priority": "medium", "status": status})
            })
            .collect(),
    )
}

#[cfg(test)]
mod attempt_tests {
    use super::super::tests::{host_with, text};
    use super::super::{SessionFactory, SessionOptions, TurnAgent, TurnBuild, UiError};
    use crate::models::{ModelBackend, ModelCallOptions, ModelError, ModelEvent, ModelReply};
    use crate::types::{ChatMessage, ModelResponse};
    use crate::RunnerConfig;
    use serde_json::{json, Value};
    use std::sync::Arc;

    /// A model whose first attempt is overloaded mid-stream and whose retry answers.
    struct OverloadedOnce;

    #[async_trait::async_trait]
    impl ModelBackend for OverloadedOnce {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            Err("the model answers through `call`".into())
        }

        async fn call(
            &self,
            _history: &[ChatMessage],
            _tools: &[Value],
            _schema: Option<&Value>,
            _options: &ModelCallOptions,
            on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            on_event(ModelEvent::Reasoning {
                attempt: 0,
                text: "thinking".into(),
            });
            on_event(ModelEvent::Text {
                attempt: 0,
                text: "half an ans".into(),
            });
            on_event(ModelEvent::Retry {
                attempt: 1,
                reason: "overloaded".into(),
                status: Some(529),
                delay_ms: 0,
                usage: None,
            });
            on_event(ModelEvent::Text {
                attempt: 1,
                text: "the answer".into(),
            });
            let response: ModelResponse = serde_json::from_value(json!({
                "content": "the answer", "tool_calls": [],
                "prompt_tokens": 10, "cached_prompt_tokens": 0, "cache_write_tokens": 0,
                "completion_tokens": 5, "reasoning_tokens": 0, "total_tokens": 15,
                "latency_ms": 0.0, "provider": "mock", "model": "mock",
                "estimated_cost_usd": null
            }))
            .unwrap();
            let mut reply = ModelReply::from_response(response);
            reply.attempt = 1;
            Ok(reply)
        }
    }

    struct Factory;

    impl SessionFactory for Factory {
        fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            Ok(TurnAgent {
                model: Arc::new(OverloadedOnce),
                tools: vec![],
                config: RunnerConfig::default(),
                system_prompt: None,
                host: None,
            })
        }
    }

    #[tokio::test]
    async fn a_retried_attempts_chunks_carry_its_number_in_the_session_log() {
        let (host, _) = host_with(Arc::new(Factory));
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let mut turn = session.prompt(text("go")).await.unwrap();
        while turn.next().await.is_some() {}
        let log: Vec<(String, Value)> = host
            .stored_events(session.id(), 0)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.kind.as_str(), "token" | "thought" | "stream_retry"))
            .map(|e| {
                let value = if e.kind == "stream_retry" {
                    json!(e.payload["attempt"])
                } else {
                    json!([e.payload["text"], e.payload["attempt"]])
                };
                (e.kind, value)
            })
            .collect();
        assert_eq!(
            log,
            vec![
                ("thought".to_string(), json!(["thinking", 1])),
                ("token".to_string(), json!(["half an ans", 1])),
                ("stream_retry".to_string(), json!(2)),
                ("token".to_string(), json!(["the answer", 2])),
            ]
        );
    }

    /// The database file is a link, whose target ish leaves as it is: every turn says so, once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_reports_that_its_session_store_is_not_private() {
        use super::super::{ProcessJobs, SessionHost, SessionHostConfig, SessionStore};
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("real.db"), dir.path().join("sessions.db"));
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&link).unwrap()),
            factory: Arc::new(Factory),
            jobs: ProcessJobs::new(),
        });
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let mut turn = session.prompt(text("go")).await.unwrap();
        while turn.next().await.is_some() {}
        let events = host.stored_events(session.id(), 0).unwrap();
        let end = events.iter().find(|e| e.kind == "turn_end").unwrap();
        let warnings = end.payload["result"]["warnings"].as_array().unwrap();
        let stored = warnings.iter().filter(|w| w["code"] == "store_not_private");
        assert_eq!(stored.count(), 1, "{warnings:?}");
    }
}

#[cfg(test)]
mod decoding_tests {
    use super::decoding;

    #[test]
    fn a_decoder_that_panics_refuses_the_image() {
        let refused = decoding(|| -> Result<(), String> { panic!("decoder bug") });
        assert_eq!(refused, Err("the image could not be decoded".to_string()));
        assert_eq!(decoding(|| Ok(1)), Ok(1));
        assert_eq!(
            decoding(|| Err::<(), _>("bad".to_string())),
            Err("bad".to_string())
        );
    }
}

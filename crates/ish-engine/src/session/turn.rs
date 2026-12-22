//! One turn of a session: build the agent, run the loop with the session's cancellation token,
//! translate the loop's [`StreamEvent`]s into core events, and end the turn with `turn_end`.

use super::gate::{is_read_only, GatedTool};
use super::{InFlightCall, Session, TurnBuild};
use crate::types::{ChatMessage, StreamEvent};
use crate::CoreRunner;
use ish_data_plane::events::{
    kind, prompt_text, tool_locations, ContentPart, StopReason, ToolKind,
};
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

fn resolve(cwd: Option<&str>, path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    match cwd {
        Some(cwd) if path.is_relative() => std::path::Path::new(cwd).join(path),
        _ => path.to_path_buf(),
    }
}

fn read_small(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > DIFF_FILE_CAP {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn looks_failed(result: &str) -> bool {
    let head: String = result.chars().take(64).collect::<String>().to_lowercase();
    head.starts_with("error")
        || head.starts_with("tool error")
        || head.starts_with("permission denied")
        || head.starts_with("tool '")
        || head.starts_with("[error")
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
                    let cwd = self.cwd();
                    let old_text = if tool_kind == ToolKind::Edit {
                        path.as_ref()
                            .and_then(|p| read_small(&resolve(cwd.as_deref(), p)))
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
                let result_text = result.as_str().unwrap_or("");
                let status = match data.get("status").and_then(Value::as_str) {
                    Some(status) => status.to_string(),
                    None if call.as_ref().is_some_and(|c| c.rejected)
                        || looks_failed(result_text) =>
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
                let mut out = Vec::new();
                if let Some(call) = &call {
                    if status == "completed" && call.kind == ToolKind::Edit {
                        if let Some(path) = &call.path {
                            let cwd = self.cwd();
                            let new_text = read_small(&resolve(cwd.as_deref(), path));
                            if let Some(new_text) = new_text {
                                if call.old_text.as_deref() != Some(new_text.as_str()) {
                                    payload.insert(
                                        "diff".into(),
                                        json!({"path": path, "old_text": call.old_text, "new_text": new_text}),
                                    );
                                }
                            }
                        }
                    }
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
        };
        let agent = match self.host.factory.build_turn(&build) {
            Ok(agent) => agent,
            Err(error) => {
                self.emit(
                    kind::ERROR,
                    json!({"code": error.code.as_str(), "message": error.message}),
                );
                self.end_turn(
                    &turn_id,
                    StopReason::Error,
                    Some(error.message),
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
        let delegation = if self.host.factory.wraps_client_tools() {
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
                let read_only = is_read_only(&*inner);
                Arc::new(GatedTool {
                    inner,
                    session: self.clone(),
                    read_only,
                    delegation: delegation.clone(),
                }) as Arc<dyn ToolBackend>
            })
            .collect();
        let barrier = agent.config.artifact_barrier.clone().unwrap_or_default();
        let runner = CoreRunner::with_config(
            agent.model,
            gated,
            agent.config.max_turns,
            barrier,
            agent.config,
        );

        let history: Vec<ChatMessage> = history_values
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let user_text = prompt_text(&parts);
        let partial = Arc::new(Mutex::new(String::new()));
        let sink_partial = partial.clone();
        let session = self.clone();
        // Chunks get the attempt of the model call they belong to; the partial text keeps only
        // the current attempt's chunks of the call in progress.
        let mut attempts = crate::turn_loop::ChunkAttempts::default();
        let mut call_start = 0usize;
        let mut on_event = move |event: StreamEvent| {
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
            .run_with_history_streaming_cancellable(
                uuid::Uuid::new_v4().to_string(),
                agent.system_prompt,
                user_text,
                Some(history),
                &mut on_event,
                cancel.clone(),
            )
            .await;
        let text = partial.lock().clone();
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
                self.state.lock().history = history;
                self.save_state();
                if reason == StopReason::Cancelled {
                    self.end_open_calls("cancelled");
                }
                self.end_turn(&turn_id, reason, None, Some(json), text, true);
            }
            Err(message) => {
                let cancelled = message.contains("StreamCancelled") || cancel.is_cancelled();
                self.end_open_calls(if cancelled { "cancelled" } else { "failed" });
                if cancelled {
                    self.end_turn(&turn_id, StopReason::Cancelled, None, None, text, false);
                } else {
                    let lower = message.to_lowercase();
                    let (reason, code) = if lower.contains("context_overflow")
                        || lower.contains("contextoverflow")
                        || lower.contains("context window")
                    {
                        (StopReason::ContextOverflow, "context_overflow")
                    } else {
                        (StopReason::Error, "model_failure")
                    };
                    self.emit(kind::ERROR, json!({"code": code, "message": message}));
                    self.end_turn(&turn_id, reason, Some(message), None, text, false);
                }
            }
        }
    }

    /// Calls the loop started and never ended (a cancel aborted them): end them.
    fn end_open_calls(&self, status: &str) {
        let open: Vec<InFlightCall> = self.in_flight.lock().drain(..).collect();
        for call in open {
            self.emit(
                kind::TOOL_END,
                json!({"id": call.id, "name": call.name, "status": status, "kind": call.kind.as_str(),
                       "locations": call.locations,
                       "result": format!("the call was {status} before it finished")}),
            );
        }
    }

    fn end_turn(
        &self,
        turn_id: &str,
        reason: StopReason,
        message: Option<String>,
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
        if let Some(message) = message {
            payload["message"] = json!(message);
        }
        self.emit(kind::TURN_END, payload);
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
}

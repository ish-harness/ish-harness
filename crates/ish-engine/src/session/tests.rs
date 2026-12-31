//! Session runtime conformance (Rust level): events, controls, store, load, close, subagents.

use super::*;
use crate::models::ModelBackend;
use crate::types::{ChatMessage, ModelResponse, ToolCall};
use async_trait::async_trait;
use futures::FutureExt;
use ish_data_plane::events::{SearchRequest, SettingsChange, StopReason};
use ish_data_plane::tool_backend::ResultLimit;
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::json;
use std::sync::atomic::AtomicU64;

pub(crate) fn response(content: Option<&str>, calls: Vec<ToolCall>) -> ModelResponse {
    serde_json::from_value(json!({
        "content": content,
        "tool_calls": calls,
        "prompt_tokens": 10, "cached_prompt_tokens": 0, "cache_write_tokens": 0,
        "completion_tokens": 5, "reasoning_tokens": 0, "total_tokens": 15,
        "latency_ms": 0.0, "provider": "mock", "model": "mock",
        "estimated_cost_usd": null
    }))
    .expect("model response")
}

pub(crate) fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

/// One model request as the script model saw it.
#[derive(Debug, Clone)]
pub(crate) struct SeenRequest {
    /// The history, serialized (message text of every role).
    pub history: String,
    /// The names of the tools offered with the request.
    pub tools: Vec<String>,
}

/// A model that plays a script, one response per request; with an empty script it answers "done".
/// It records every request it receives (history text and tool names).
pub(crate) struct ScriptModel {
    script: Mutex<Vec<ModelResponse>>,
    pub requests: AtomicU64,
    pub seen: Mutex<Vec<SeenRequest>>,
}

impl ScriptModel {
    /// Answers for the requests to come.
    pub fn push(&self, more: impl IntoIterator<Item = ModelResponse>) {
        self.script.lock().extend(more);
    }

    pub fn new(script: Vec<ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script),
            requests: AtomicU64::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn answer(&self, history: &[ChatMessage], tools: &[Value]) -> Result<ModelResponse, String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().push(SeenRequest {
            history: serde_json::to_string(history).unwrap_or_default(),
            tools: tools
                .iter()
                .filter_map(|tool| {
                    tool.get("name")
                        .or_else(|| tool.pointer("/function/name"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect(),
        });
        // A provider refuses a history whose tool calls and results do not pair up; so does
        // this model, so a test fails where a real session would.
        crate::history_shape::check_tool_pairing(history)
            .map_err(|error| format!("400 invalid_request_error: {error}"))?;
        let mut script = self.script.lock();
        if script.is_empty() {
            Ok(response(Some("done"), vec![]))
        } else {
            Ok(script.remove(0))
        }
    }
}

#[async_trait]
impl ModelBackend for ScriptModel {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.answer(history, &[])
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        self.answer(history, tools)
    }
}

/// The start options of a session whose requests are answered.
pub(crate) fn asking() -> SettingsChange {
    SettingsChange {
        interactive: Some(true),
        ..SettingsChange::default()
    }
}

/// A tool that returns a fixed string; `read_only` decides how modes treat it.
pub(crate) struct FixedTool {
    name: &'static str,
    read_only: bool,
    output: &'static str,
    pub calls: AtomicU64,
}

impl FixedTool {
    pub fn new(name: &'static str, read_only: bool, output: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            read_only,
            output,
            calls: AtomicU64::new(0),
        })
    }
}

#[async_trait]
impl ToolBackend for FixedTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "test tool"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.output.to_string())
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {"command": {"type": "string"}}}))
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    /// The file tools and `bash` accept paths under `/w` (a stand-in workspace), as a client may
    /// be handed them.
    fn delegable_path(&self, path: &str) -> Option<Result<std::path::PathBuf, String>> {
        matches!(self.name, "read" | "write" | "edit" | "bash").then(|| {
            if path == "/w" || path.starts_with("/w/") {
                Ok(std::path::PathBuf::from(path))
            } else {
                Err(format!("Access denied: '{path}' outside '/w'."))
            }
        })
    }
    fn delegated_command_timeout(&self, requested: Option<f64>) -> Option<Result<f64, String>> {
        (self.name == "bash").then(|| Ok(requested.unwrap_or(300.0)))
    }
    fn delegated_command_result(
        &self,
        outcome: &ish_data_plane::tool_backend::DelegatedCommandOutcome,
    ) -> Option<Result<String, String>> {
        (self.name == "bash").then(|| {
            let mut text = outcome.output.clone();
            if let Some(seconds) = outcome.timed_out_after {
                text.push_str(&format!("\n[timed out after {seconds} s]"));
            } else if let Some(signal) = &outcome.signal {
                text.push_str(&format!("\n[signal {signal}]"));
            } else if let Some(code) = outcome.exit_code.filter(|code| *code != 0) {
                text.push_str(&format!("\n[exit code {code}]"));
            }
            Ok(text)
        })
    }
}

/// A tool that waits until its release notify fires (or forever).
pub(crate) struct WaitTool {
    pub started: Arc<tokio::sync::Notify>,
    pub release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ToolBackend for WaitTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "waits"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.started.notify_waiters();
        self.release.notified().await;
        Ok("released".into())
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// Edits a real file: `{path, content}` → writes it.
pub(crate) struct WriteTool;

#[async_trait]
impl ToolBackend for WriteTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> &str {
        "writes a file"
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let path = arguments["path"].as_str().ok_or("path")?;
        std::fs::write(path, arguments["content"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        Ok(format!("wrote {path}"))
    }
    fn schema_json(&self) -> Option<Value> {
        Some(
            json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}}),
        )
    }
}

pub(crate) struct TestFactory {
    pub model: Arc<dyn ModelBackend>,
    pub tools: Vec<Arc<dyn ToolBackend>>,
    pub max_turns: usize,
}

impl TestFactory {
    pub fn new(model: Arc<dyn ModelBackend>, tools: Vec<Arc<dyn ToolBackend>>) -> Arc<Self> {
        Arc::new(Self {
            model,
            tools,
            max_turns: 8,
        })
    }
}

impl SessionFactory for TestFactory {
    fn config_options(&self, _context: &SessionContext) -> Vec<ConfigOption> {
        vec![ConfigOption {
            key: "effort".into(),
            name: "Effort".into(),
            description: "Reasoning effort".into(),
            value_type: "enum".into(),
            value: json!("medium"),
            allowed_values: vec![json!("low"), json!("medium"), json!("high")],
            category: None,
        }]
    }
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let config = RunnerConfig {
            max_turns: self.max_turns,
            ..RunnerConfig::default()
        };
        Ok(TurnAgent {
            model: self.model.clone(),
            tools: self.tools.clone(),
            config,
            system_prompt: Some("test agent".into()),
            host: None,
        })
    }
}

pub(crate) fn host_with(factory: Arc<dyn SessionFactory>) -> (SessionHost, Arc<ProcessJobs>) {
    let jobs = ProcessJobs::new();
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory,
        jobs: jobs.clone(),
    });
    (host, jobs)
}

pub(crate) fn text(s: &str) -> Vec<ContentPart> {
    vec![ContentPart::Text { text: s.into() }]
}

pub(crate) async fn collect(mut turn: TurnHandle) -> Vec<CoreEvent> {
    let mut out = Vec::new();
    while let Some(event) = turn.next().await {
        out.push(event);
    }
    out
}

fn kinds(events: &[CoreEvent]) -> Vec<&str> {
    events.iter().map(|e| e.kind.as_str()).collect()
}

fn assert_gapless(events: &[CoreEvent], first: u64) {
    for (i, event) in events.iter().enumerate() {
        assert_eq!(
            event.sequence,
            first + i as u64,
            "gap at {i}: {:?}",
            kinds(events)
        );
    }
}

#[tokio::test]
async fn a_turn_streams_core_events_and_sequence_continues_across_turns() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "read", json!({"path": "a.txt"}))]),
        response(Some("hello"), vec![]),
    ]);
    let (host, _) = host_with(TestFactory::new(
        model,
        vec![FixedTool::new("read", true, "contents")],
    ));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let first = collect(session.prompt(text("hi")).await.unwrap()).await;
    assert_eq!(first[0].kind, "turn_start");
    assert!(kinds(&first).contains(&"tool_start") && kinds(&first).contains(&"tool_end"));
    assert_eq!(first.last().unwrap().kind, "turn_end");
    assert_eq!(first.last().unwrap().payload["stop_reason"], "end_turn");
    assert_gapless(&first, 2);
    let start = first.iter().find(|e| e.kind == "tool_start").unwrap();
    assert_eq!(start.payload["kind"], "read");
    assert_eq!(start.payload["locations"], json!([{"path": "a.txt"}]));
    let end = first.iter().find(|e| e.kind == "tool_end").unwrap();
    assert_eq!(end.payload["status"], "completed");
    assert_eq!(end.payload["result"], "contents");
    // event ids are stable and derived from the sequence
    assert_eq!(
        start.event_id,
        CoreEvent::event_id_for(session.id(), start.sequence)
    );

    let second = collect(session.prompt(text("again")).await.unwrap()).await;
    assert_eq!(
        second[0].sequence,
        first.last().unwrap().sequence + 1,
        "sequence is per session"
    );
    assert_gapless(&second, second[0].sequence);
    // the per-call usage and the final result are carried
    assert!(
        first.iter().any(|e| e.kind == "usage"),
        "usage event: {:?}",
        kinds(&first)
    );
    assert!(first.last().unwrap().payload["result"]["content"].is_string());
}

#[tokio::test]
async fn events_replay_then_continue_live_without_gap_or_repeat() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let before = collect(session.prompt(text("one")).await.unwrap()).await;
    // a cursor opened now replays everything, then follows the next turn on the same stream
    let mut cursor = session.events(None);
    assert_eq!(cursor.next().await.unwrap().kind, "sandbox_state");
    let mut seen = Vec::new();
    for _ in 0..before.len() {
        seen.push(cursor.next().await.unwrap());
    }
    assert_eq!(
        seen.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        before.iter().map(|e| e.sequence).collect::<Vec<_>>()
    );
    let turn = session.prompt(text("two")).await.unwrap();
    let live = collect(turn).await;
    for expected in &live {
        let got = cursor.next().await.unwrap();
        assert_eq!(got.sequence, expected.sequence);
    }
    // events(after_sequence=n) starts after n
    let mut from = session.events(Some(before.last().unwrap().sequence));
    assert_eq!(
        from.next().await.unwrap().sequence,
        before.last().unwrap().sequence + 1
    );
}

#[tokio::test]
async fn ask_mode_pauses_inside_the_turn_and_resumes_on_the_answer() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
        response(Some("ok"), vec![]),
    ]);
    let bash = FixedTool::new("bash", false, "ran");
    let (host, _) = host_with(TestFactory::new(model, vec![bash.clone()]));
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            settings: asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut events = Vec::new();
    let request = loop {
        let event = turn.next().await.expect("stream open until the answer");
        let is_request = event.kind == "permission_requested";
        events.push(event.clone());
        if is_request {
            break event;
        }
    };
    assert_eq!(
        bash.calls.load(Ordering::SeqCst),
        0,
        "the call waits for the answer"
    );
    assert_eq!(request.payload["tool"], "bash");
    assert_eq!(request.payload["tool_call_id"], "c1");
    let options: Vec<&str> = request.payload["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["option_id"].as_str().unwrap())
        .collect();
    assert_eq!(options, ["allow_once", "reject_once"]);
    // an unknown option is an error and the request stays pending
    let id = request.payload["request_id"].as_str().unwrap().to_string();
    let err = session.answer_permission(&id, "maybe").unwrap_err();
    assert_eq!(err.code, UiErrorCode::UnknownPermissionOption);
    assert_eq!(session.pending_permissions(), vec![id.clone()]);
    session.answer_permission(&id, "allow_once").unwrap();
    events.extend(collect(turn).await);
    assert_eq!(bash.calls.load(Ordering::SeqCst), 1);
    let resolved = events
        .iter()
        .find(|e| e.kind == "permission_resolved")
        .unwrap();
    assert_eq!(resolved.payload["outcome"], "allow_once");
    assert_eq!(events.last().unwrap().payload["stop_reason"], "end_turn");
    assert_gapless(&events, 2);
}

#[tokio::test]
async fn a_rejected_call_does_not_run_and_the_next_one_asks_again() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "a"}))]),
        response(None, vec![call("c2", "bash", json!({"command": "b"}))]),
        response(Some("ok"), vec![]),
    ]);
    let bash = FixedTool::new("bash", false, "ran");
    let (host, _) = host_with(TestFactory::new(model, vec![bash.clone()]));
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            settings: asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut answers = vec!["reject_once", "allow_once"].into_iter();
    let mut ends = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            session
                .answer_permission(
                    event.payload_str("request_id").unwrap(),
                    answers.next().expect("two requests"),
                )
                .unwrap();
        }
        if event.kind == "tool_end" {
            ends.push(event.payload_str("status").unwrap().to_string());
        }
    }
    assert_eq!(answers.next(), None, "each call asked");
    assert_eq!(ends, ["failed", "completed"]);
    assert_eq!(bash.calls.load(Ordering::SeqCst), 1);
}

/// A session nobody answers for does not wait: the call is refused, and the log says why.
#[tokio::test]
async fn a_session_that_is_not_interactive_refuses_what_it_would_ask() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "a"}))]),
        response(Some("ok"), vec![]),
    ]);
    let bash = FixedTool::new("bash", false, "ran");
    let (host, _) = host_with(TestFactory::new(model, vec![bash.clone()]));
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let events = collect(session.prompt(text("go")).await.unwrap()).await;
    assert!(events.iter().all(|e| e.kind != "permission_requested"));
    let resolved = events
        .iter()
        .find(|e| e.kind == "permission_resolved")
        .unwrap();
    assert_eq!(resolved.payload["outcome"], "not_interactive");
    assert_eq!(resolved.payload["tool_call_id"], "c1");
    assert_eq!(bash.calls.load(Ordering::SeqCst), 0);
}

/// An `edit` whose calls can run together.
struct ParallelEdit;

#[async_trait]
impl ToolBackend for ParallelEdit {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> &str {
        "test edit"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        Ok("edited".into())
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {"path": {"type": "string"}}}))
    }
    fn parallel_safe(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn two_pending_calls_of_one_tool_answered_out_of_order_keep_their_own_outcome() {
    let model = ScriptModel::new(vec![response(
        None,
        vec![
            call("a", "edit", json!({"path": "a.rs"})),
            call("b", "edit", json!({"path": "b.rs"})),
        ],
    )]);
    let (host, _) = host_with(TestFactory::new(model, vec![Arc::new(ParallelEdit)]));
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            settings: asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut requests = HashMap::new();
    let mut statuses = HashMap::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = turn.next().await {
            if event.kind == "permission_requested" {
                let call = event.payload_str("tool_call_id").unwrap().to_string();
                let request = event.payload_str("request_id").unwrap().to_string();
                requests.insert(call, request);
                if requests.len() == 2 {
                    session
                        .answer_permission(&requests["b"], "reject_once")
                        .unwrap();
                    session
                        .answer_permission(&requests["a"], "allow_once")
                        .unwrap();
                }
            }
            if event.kind == "tool_end" {
                let id = event.payload_str("id").unwrap().to_string();
                statuses.insert(id, event.payload_str("status").unwrap().to_string());
            }
        }
    })
    .await
    .expect("both calls asked and the turn ended");
    assert_eq!(statuses["a"], "completed");
    assert_eq!(statuses["b"], "failed");
}

#[tokio::test]
async fn a_mode_is_scoped_to_its_session() {
    let model = ScriptModel::new(vec![]);
    let (host, _) = host_with(TestFactory::new(
        model,
        vec![FixedTool::new("bash", false, "ran")],
    ));
    let a = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            settings: asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let b = host
        .start_session(SessionOptions {
            mode: Some("auto".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(a.mode(), Mode::Ask);
    assert_eq!(b.mode(), Mode::Auto);
    b.set_mode("readonly").unwrap();
    assert_eq!(a.mode(), Mode::Ask);
}

#[tokio::test]
async fn cancel_ends_the_turn_cancelled_and_the_session_stays_usable() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "bash", json!({}))])]);
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![tool]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let waiting = started.notified();
    let turn = session.prompt(text("go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the call started");
    session.cancel();
    let events = tokio::time::timeout(Duration::from_secs(30), collect(turn))
        .await
        .expect("the cancelled turn ended");
    let end = events.last().unwrap();
    assert_eq!(end.kind, "turn_end");
    assert_eq!(end.payload["stop_reason"], "cancelled");
    assert!(
        !events.iter().any(|e| e.kind == "error"),
        "a cancel is a result, not an error"
    );
    let tool_end = events
        .iter()
        .find(|e| e.kind == "tool_end")
        .expect("open call ended");
    assert_eq!(tool_end.payload["status"], "cancelled");
    // the next prompt runs normally: the model (which refuses a call without a result, as every
    // provider does) gets the cancelled call answered
    let next = collect(session.prompt(text("again")).await.unwrap()).await;
    assert_eq!(next.last().unwrap().payload["stop_reason"], "end_turn");
    assert_eq!(StopReason::Cancelled.as_str(), "cancelled");
    assert_call_answered(
        &session.history(),
        "c1",
        crate::history_shape::UNFINISHED_CALL_RESULT,
    );
    // ... and so does a prompt after the session is closed and loaded again
    let id = session.id().to_string();
    session.close().await;
    let loaded = host.load_session(&id, None).await.unwrap();
    let after_load = collect(loaded.session.prompt(text("after load")).await.unwrap()).await;
    assert_eq!(
        after_load.last().unwrap().payload["stop_reason"],
        "end_turn"
    );
    assert_eq!(model.requests.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_loaded_history_keeps_a_tool_call_message_with_null_content() {
    let model = ScriptModel::new(vec![]);
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.state.lock().history = [
        json!({"role": "user", "content": [{"type": "text", "text": "read it"}]}),
        json!({"role": "assistant", "content": null,
               "tool_calls": [{"id": "c1", "name": "read", "arguments": {}}]}),
        json!({"role": "tool", "name": "read", "tool_call_id": "c1",
               "content": [{"type": "text", "text": "the file"}]}),
    ]
    .map(Arc::new)
    .to_vec();
    session.save_state();
    let id = session.id().to_string();
    session.close().await;
    let loaded = host.load_session(&id, None).await.unwrap();
    let events = collect(loaded.session.prompt(text("go on")).await.unwrap()).await;
    assert_eq!(events.last().unwrap().payload["stop_reason"], "end_turn");
    let seen = model.seen.lock();
    assert!(seen[0].history.contains("\"id\":\"c1\""), "{seen:?}");
}

/// A factory whose runs compact above a low ceiling while `compacts` is set.
struct CompactingFactory {
    inner: Arc<TestFactory>,
    compacts: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionFactory for CompactingFactory {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        self.inner.config_options(context)
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let mut agent = self.inner.build_turn(build)?;
        if self.compacts.load(Ordering::SeqCst) {
            agent.config.context_window_tokens = Some(32_768);
            agent.config.context_max_output_tokens = Some(1_024);
            agent.config.compaction_ceiling = Some(10_000);
        }
        Ok(agent)
    }
}

#[tokio::test]
async fn a_summarys_archive_is_readable_in_later_turns_and_after_a_load() {
    let model = ScriptModel::new(vec![
        response(Some("first answer"), vec![]),
        response(None, vec![call("c1", "read", json!({}))]),
    ]);
    let read = FixedTool::new("read", true, "x".repeat(11_000).leak());
    let compacts = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (host, _) = host_with(Arc::new(CompactingFactory {
        inner: TestFactory::new(model.clone(), vec![read]),
        compacts: compacts.clone(),
    }));
    let mut session = host.start_session(SessionOptions::default()).await.unwrap();
    for prompt in ["the first question", "read it"] {
        collect(session.prompt(text(prompt)).await.unwrap()).await;
    }
    let history = serde_json::to_string(&session.history()).unwrap();
    let start = history
        .find("context_archive_")
        .expect("the turn was compacted and its summary names the archive");
    let key = history[start..start + "context_archive_".len() + 64].to_string();
    compacts.store(false, Ordering::SeqCst);
    for after_load in [false, true] {
        if after_load {
            let id = session.id().to_string();
            session.close().await;
            session = host.load_session(&id, None).await.unwrap().session;
        }
        let id = format!("archive_{after_load}");
        model.script.lock().push(response(
            None,
            vec![call(
                &id,
                crate::context_archive::CONTEXT_ARCHIVE_TOOL_NAME,
                json!({"archive_id": format!("$SOURCE_DATA:{key}")}),
            )],
        ));
        collect(session.prompt(text("what was asked first?")).await.unwrap()).await;
        let history = session.history();
        let result = history
            .iter()
            .find(|message| message["tool_call_id"] == json!(id))
            .expect("the archive call has a result")
            .to_string();
        assert!(result.contains("the first question"), "{result}");
    }
}

/// The stored history answers the call `id` once, with `result`, and pairs every call.
fn assert_call_answered(history: &[Value], id: &str, result: &str) {
    let history: Vec<ChatMessage> = history
        .iter()
        .map(|message| serde_json::from_value(message.clone()).unwrap())
        .collect();
    crate::history_shape::check_tool_pairing(&history).unwrap();
    let answers: Vec<&ChatMessage> = history
        .iter()
        .filter(|message| message.tool_call_id.as_deref() == Some(id))
        .collect();
    assert_eq!(answers.len(), 1, "{id} is answered once");
    assert_eq!(answers[0].text(), result);
}

/// Returns as soon as its run is cancelled, as a function of an application does that listens.
struct LateTool {
    started: Arc<tokio::sync::Notify>,
    /// It may change something: the run waits a while for what it says.
    changes: bool,
    answers: bool,
}

#[async_trait]
impl ToolBackend for LateTool {
    fn name(&self) -> &str {
        "lookup"
    }
    fn description(&self) -> &str {
        "answers late"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        unreachable!("called with its context")
    }
    async fn call_parts(
        &self,
        _arguments: Value,
        context: ish_data_plane::tool_backend::ToolCallContext<'_>,
    ) -> Result<ish_data_plane::tool_backend::ToolOutput, ish_data_plane::tool_backend::ToolCallError>
    {
        self.started.notify_one();
        context.cancellation.unwrap().cancelled().await;
        if !self.answers {
            std::future::pending::<()>().await;
        }
        Ok(ish_data_plane::tool_backend::ToolOutput::text(
            "late".to_string(),
        ))
    }
    fn read_only(&self) -> bool {
        !self.changes
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        !self.changes
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// Ends its run with an error, whatever it did before.
pub(super) struct Fatal;

#[async_trait]
impl ToolBackend for Fatal {
    fn name(&self) -> &str {
        "fatal"
    }
    fn description(&self) -> &str {
        "ends the run"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        unreachable!("called with its context")
    }
    async fn call_parts(
        &self,
        _arguments: Value,
        _context: ish_data_plane::tool_backend::ToolCallContext<'_>,
    ) -> Result<ish_data_plane::tool_backend::ToolOutput, ish_data_plane::tool_backend::ToolCallError>
    {
        Err(ish_data_plane::tool_backend::ToolCallError::Fatal(
            "the host is gone".into(),
        ))
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// The client and the model read the same about a call that was open when an error ended the turn.
#[tokio::test]
async fn a_call_open_when_an_error_ends_the_turn_may_have_run_in_part() {
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "fatal", json!({}))])]);
    let (host, _) = host_with(TestFactory::new(model, vec![Arc::new(Fatal)]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let events = collect(session.prompt(text("go")).await.unwrap()).await;
    assert_eq!(events.last().unwrap().payload["stop_reason"], "error");
    let end = events.iter().find(|e| e.kind == "tool_end").unwrap();
    assert_eq!(end.payload["status"], "failed");
    let told = "The call failed before it finished: it may not have run, or may have run in part \
                or in full. Check its effects before you rely on them.";
    assert_eq!(end.payload["result"], told);
    assert_call_answered(&session.history(), "c1", told);
}

/// The status its call ended with, and the conversation, after a cancel during a [`LateTool`].
async fn cancelled_during(changes: bool, answers: bool) -> (Value, Vec<Value>) {
    let started = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "lookup", json!({}))])]);
    let tool = Arc::new(LateTool {
        started: started.clone(),
        changes,
        answers,
    });
    let (host, _) = host_with(TestFactory::new(model, vec![tool]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let turn = session.prompt(text("go")).await.unwrap();
    started.notified().await;
    session.cancel();
    let events = collect(turn).await;
    let end = events.last().unwrap();
    assert_eq!(end.payload["stop_reason"], "cancelled");
    let end = events.iter().find(|e| e.kind == "tool_end").unwrap();
    let history = session.history();
    assert_eq!(
        history.len(),
        4,
        "system, prompt, call, result: {history:?}"
    );
    (end.payload["status"].clone(), history)
}

/// What the next turn reads does not depend on whether the function or the run was faster.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_that_comes_after_the_cancel_is_dropped() {
    for _ in 0..40 {
        let (status, history) = cancelled_during(false, true).await;
        assert_eq!(status, "cancelled");
        let note = crate::history_shape::UNFINISHED_CALL_RESULT;
        assert_call_answered(&history, "c1", note);
    }
}

/// What a call changed has happened: the model is told what it says within the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changing_call_that_answers_after_the_cancel_keeps_its_result() {
    for _ in 0..40 {
        let (status, history) = cancelled_during(true, true).await;
        assert_eq!(status, "completed");
        assert_call_answered(&history, "c1", "late");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changing_call_that_never_answers_a_cancel_says_so_after_the_limit() {
    let (status, history) = cancelled_during(true, false).await;
    assert_eq!(status, "failed");
    let what = crate::batch::did_not_return_after_cancellation("tool 'lookup'");
    let note = format!("Error executing tool 'lookup': {what}");
    assert_call_answered(&history, "c1", &note);
}

#[tokio::test]
async fn cancel_during_two_calls_keeps_the_finished_result_and_answers_the_other() {
    let started = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(
        None,
        vec![
            call("c1", "read", json!({"command": "cat a"})),
            call("c2", "bash", json!({})),
        ],
    )]);
    let read = FixedTool::new("read", true, "contents of a");
    let wait = Arc::new(WaitTool {
        started: started.clone(),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![read.clone(), wait]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let waiting = started.notified();
    let turn = session.prompt(text("go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the second call started");
    session.cancel();
    let events = tokio::time::timeout(Duration::from_secs(30), collect(turn))
        .await
        .expect("the cancelled turn ended");
    assert_eq!(events.last().unwrap().payload["stop_reason"], "cancelled");
    assert_eq!(read.calls.load(Ordering::SeqCst), 1);
    let history = session.history();
    assert_call_answered(&history, "c1", "contents of a");
    assert_call_answered(&history, "c2", crate::history_shape::UNFINISHED_CALL_RESULT);
    let next = collect(session.prompt(text("again")).await.unwrap()).await;
    assert_eq!(next.last().unwrap().payload["stop_reason"], "end_turn");
}

#[tokio::test]
async fn cancel_withdraws_a_pending_permission_request() {
    let model = ScriptModel::new(vec![response(
        None,
        vec![call("c1", "bash", json!({"command": "ls"}))],
    )]);
    let bash = FixedTool::new("bash", false, "ran");
    let (host, _) = host_with(TestFactory::new(model, vec![bash.clone()]));
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            settings: asking(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            break;
        }
    }
    session.cancel();
    let mut rest = Vec::new();
    while let Some(event) = turn.next().await {
        rest.push(event);
    }
    let resolved = rest
        .iter()
        .find(|e| e.kind == "permission_resolved")
        .expect("resolved");
    assert_eq!(resolved.payload["outcome"], "cancelled");
    assert_eq!(rest.last().unwrap().payload["stop_reason"], "cancelled");
    assert_eq!(bash.calls.load(Ordering::SeqCst), 0);
    assert!(session.pending_permissions().is_empty());
}

#[tokio::test]
async fn mode_switch_to_readonly_mid_turn_lets_the_call_in_flight_finish_and_hides_mutating_tools()
{
    struct CountingWait {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        calls: AtomicU64,
    }
    #[async_trait]
    impl ToolBackend for CountingWait {
        fn name(&self) -> &str {
            "bash"
        }
        fn description(&self) -> &str {
            "waits"
        }
        async fn call(&self, _a: Value) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_waiters();
            self.release.notified().await;
            Ok("ran".into())
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type": "object", "properties": {}}))
        }
    }
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "a"}))]),
        response(None, vec![call("c2", "bash", json!({"command": "b"}))]),
        response(Some("ok"), vec![]),
    ]);
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let bash = Arc::new(CountingWait {
        started: started.clone(),
        release: release.clone(),
        calls: AtomicU64::new(0),
    });
    let read = FixedTool::new("read", true, "r");
    let (host, _) = host_with(TestFactory::new(model, vec![bash.clone(), read]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let waiting = started.notified();
    let turn = session.prompt(text("go")).await.unwrap();
    waiting.await;
    session.set_mode("readonly").unwrap();
    release.notify_waiters();
    let events = collect(turn).await;
    assert_eq!(
        bash.calls.load(Ordering::SeqCst),
        1,
        "the call in flight finished; none ran after the switch"
    );
    let mode_at = events
        .iter()
        .position(|e| e.kind == "mode_changed")
        .unwrap();
    let end_c1 = events
        .iter()
        .position(|e| e.kind == "tool_end" && e.payload["id"] == "c1")
        .unwrap();
    assert!(
        end_c1 > mode_at,
        "the in-flight call's end follows the switch"
    );
    assert_eq!(events[end_c1].payload["status"], "completed");
    // every other call starts and ends on the same side of the switch (c2 starts after it)
    for event in &events {
        if event.kind == "tool_start" && event.payload["id"] == "c2" {
            assert!(
                events
                    .iter()
                    .position(|e| e.sequence == event.sequence)
                    .unwrap()
                    > mode_at
            );
        }
    }
    // the call of the hidden tool is refused, and the log says so
    let c2: Vec<_> = events
        .iter()
        .filter(|e| e.payload["id"] == "c2" || e.payload["tool_call_id"] == "c2")
        .collect();
    let kinds: Vec<_> = c2.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["tool_start", "permission_resolved", "tool_end"]);
    assert_eq!(
        c2[1].payload,
        json!({"tool_call_id": "c2", "outcome": "mode"})
    );
    assert_eq!(c2[2].payload["status"], "failed");
    assert_eq!(c2[2].payload["refused"], "mode");
    assert_eq!(events.last().unwrap().payload["stop_reason"], "end_turn");
}

#[tokio::test]
async fn config_options_are_validated_and_reach_the_next_turn() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let options = session.config();
    assert_eq!(options[0].key, "effort");
    assert_eq!(options[0].value, json!("medium"));
    assert_eq!(
        session.set_config("effort", json!("high")).unwrap().value,
        json!("high")
    );
    assert_eq!(session.config()[0].value, json!("high"));
    assert_eq!(
        session.set_config("nope", json!(1)).unwrap_err().code,
        UiErrorCode::UnknownOption
    );
    assert_eq!(
        session.set_config("effort", json!("max")).unwrap_err().code,
        UiErrorCode::InvalidOptionValue
    );
    assert_eq!(
        session.config()[0].value,
        json!("high"),
        "a failed set changes nothing"
    );
    assert_eq!(
        session.set_mode("turbo").unwrap_err().code,
        UiErrorCode::InvalidOptionValue
    );
    let changed: Vec<_> = collect_all(&session)
        .await
        .into_iter()
        .filter(|e| e.kind == "config_changed")
        .collect();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].payload["key"], "effort");
}

/// [`TestFactory`], noting the `effort` each turn is built with.
struct Effortful {
    inner: Arc<TestFactory>,
    built_with: parking_lot::Mutex<Vec<Option<Value>>>,
}

impl SessionFactory for Effortful {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        self.inner.config_options(context)
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.built_with
            .lock()
            .push(build.config.get("effort").cloned());
        self.inner.build_turn(build)
    }
}

#[tokio::test]
async fn an_option_set_during_a_turn_is_told_in_its_stream_and_holds_from_the_next_one() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({}))]),
        response(Some("one"), vec![]),
        response(Some("two"), vec![]),
    ]);
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: release.clone(),
    });
    let factory = Arc::new(Effortful {
        inner: TestFactory::new(model, vec![tool]),
        built_with: Default::default(),
    });
    let (host, _) = host_with(factory.clone());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let waiting = started.notified();
    let turn = session.prompt(text("go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the call started");

    let set = session.set_config("effort", json!("high")).unwrap();
    assert_eq!(set.value, json!("high"));
    release.notify_one();
    let events = collect(turn).await;
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    let at = |kind: &str| kinds.iter().position(|k| *k == kind).expect(kind);
    assert!(at("config_changed") < at("tool_end"), "{kinds:?}");
    assert_eq!(events[at("config_changed")].payload["value"], "high");
    assert_eq!(events.last().unwrap().payload["stop_reason"], "end_turn");

    collect(session.prompt(text("again")).await.unwrap()).await;
    // the running turn was not built again
    let built = factory.built_with.lock();
    assert_eq!(*built, [Some(json!("medium")), Some(json!("high"))]);
}

async fn collect_all(session: &Arc<Session>) -> Vec<CoreEvent> {
    host_events(session).await
}

async fn host_events(session: &Arc<Session>) -> Vec<CoreEvent> {
    session.host.store.all_events(session.id()).unwrap()
}

#[tokio::test]
async fn errors_keep_the_session() {
    struct FailingModel;
    #[async_trait]
    impl ModelBackend for FailingModel {
        async fn generate(&self, _h: &[ChatMessage]) -> Result<ModelResponse, String> {
            Err("provider returned 500".into())
        }
    }
    struct F(Arc<dyn ModelBackend>);
    impl SessionFactory for F {
        fn build_turn(&self, _b: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            Ok(TurnAgent {
                model: self.0.clone(),
                tools: vec![],
                config: RunnerConfig::default(),
                system_prompt: None,
                host: None,
            })
        }
    }
    let (host, _) = host_with(Arc::new(F(Arc::new(FailingModel))));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let events = collect(session.prompt(text("x")).await.unwrap()).await;
    let error = events
        .iter()
        .find(|e| e.kind == "error")
        .expect("error event");
    assert_eq!(error.payload["code"], "model_failure");
    assert_eq!(events.last().unwrap().payload["stop_reason"], "error");
    // the next prompt runs (and fails the same way) — the session is alive
    let again = collect(session.prompt(text("y")).await.unwrap()).await;
    assert_eq!(again.last().unwrap().kind, "turn_end");
    assert!(!session.is_closed());
}

#[tokio::test]
async fn edit_events_carry_a_structured_diff_and_locations() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "old\n").unwrap();
    let path = file.to_str().unwrap().to_string();
    let model = ScriptModel::new(vec![
        response(
            None,
            vec![call(
                "c1",
                "write",
                json!({"path": path, "content": "new\n"}),
            )],
        ),
        response(Some("ok"), vec![]),
    ]);
    let (host, _) = host_with(TestFactory::new(model, vec![Arc::new(WriteTool)]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let events = collect(session.prompt(text("edit")).await.unwrap()).await;
    let end = events.iter().find(|e| e.kind == "tool_end").unwrap();
    assert_eq!(end.payload["kind"], "edit");
    assert_eq!(
        end.payload["diff"],
        json!({"path": path, "old_text": "old\n", "new_text": "new\n"})
    );
    assert_eq!(end.payload["locations"], json!([{"path": path}]));
}

#[tokio::test]
async fn loading_a_session_that_died_mid_turn_ends_it_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let id;
    {
        let store = Arc::new(SessionStore::open(&path).unwrap());
        let host = SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
            jobs: ProcessJobs::new(),
        });
        let session = host
            .start_session(SessionOptions {
                mode: Some("ask".into()),
                settings: asking(),
                ..Default::default()
            })
            .await
            .unwrap();
        id = session.id().to_string();
        session.save_state();
        // the process "dies" in the middle of a turn: a call in flight and a permission pending
        session.emit_made_up(
            "turn_start",
            json!({"turn_id": "t1", "prompt": [], "source": "prompt"}),
        );
        session.emit_made_up("token", json!({"text": "partial", "attempt": 1}));
        session.emit_made_up("tool_start", json!({"id": "c1", "name": "bash", "kind": "execute", "title": "ls", "arguments": {}, "locations": []}));
        session.emit_made_up("permission_requested", json!({"request_id": "r1", "tool_call_id": "c1", "tool": "bash", "arguments": {}, "options": []}));
    }
    // a new process
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&path).unwrap()),
        factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
        jobs: ProcessJobs::new(),
    });
    let loaded = host.load_session(&id, None).await.unwrap();
    let all = host.stored_events(&id, 0).unwrap();
    assert_eq!(loaded.last_sequence, all.last().unwrap().sequence);
    let tail: Vec<(&str, Option<&str>)> = all[5..]
        .iter()
        .map(|e| {
            (
                e.kind.as_str(),
                e.payload["outcome"]
                    .as_str()
                    .or(e.payload["status"].as_str())
                    .or(e.payload["stop_reason"].as_str()),
            )
        })
        .collect();
    assert_eq!(
        tail,
        vec![
            ("permission_resolved", Some("interrupted")),
            ("tool_end", Some("interrupted")),
            ("turn_end", Some("interrupted")),
        ]
    );
    assert_gapless(&all, 1);
    // the stored mode survives
    assert_eq!(loaded.session.mode(), Mode::Ask);
    // the loaded session continues from the next number
    let next = collect(loaded.session.prompt(text("hi")).await.unwrap()).await;
    assert_eq!(next[0].sequence, loaded.last_sequence + 1);
    // loading again appends nothing more
    let again = host.load_session(&id, None).await.unwrap();
    assert!(again.last_sequence >= loaded.last_sequence);
    let history_view = host.stored_history(&id).unwrap();
    assert!(!history_view.is_empty());
}

#[tokio::test]
async fn load_unknown_session_is_session_not_found() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    assert_eq!(
        host.load_session("nope", None).await.err().unwrap().code,
        UiErrorCode::SessionNotFound
    );
    assert_eq!(
        host.session("nope").err().unwrap().code,
        UiErrorCode::SessionNotFound
    );
    assert_eq!(
        host.stored_events("nope", 0).err().unwrap().code,
        UiErrorCode::SessionNotFound
    );
    assert_eq!(
        host.delete_session("nope").await.err().unwrap().code,
        UiErrorCode::SessionNotFound
    );
}

/// A program that waits about `seconds`, and its arguments: one that each system has.
fn waiting(seconds: u32) -> (&'static str, Vec<String>) {
    if cfg!(windows) {
        let pings = (seconds + 1).to_string();
        ("ping", vec!["-n".into(), pings, "127.0.0.1".into()])
    } else {
        ("sleep", vec![seconds.to_string()])
    }
}

/// A process that outlives the test unless it is ended.
fn sleeper() -> std::process::Child {
    let (program, arguments) = waiting(60);
    std::process::Command::new(program)
        .args(arguments)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn close_ends_jobs_then_closes_the_log() {
    let (host, jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut child = sleeper();
    jobs.started(
        session.id(),
        JobInfo {
            job_id: "j1".into(),
            pid: child.id() as i64,
            command: "sleep 60".into(),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: None,
            log_path: None,
        },
    );
    // the listener records the start
    for _ in 0..50 {
        if session.state.lock().jobs.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(session.jobs().len(), 1);
    let mut cursor = session.events(None);
    let reaper = std::thread::spawn(move || child.wait());
    session.close().await;
    let mut kinds_seen = Vec::new();
    while let Some(event) = cursor.next().await {
        kinds_seen.push(event.kind.clone());
    }
    let ended = kinds_seen
        .iter()
        .position(|k| k == "background_job_ended")
        .expect("job ended");
    assert_eq!(kinds_seen.last().unwrap(), "session_closed");
    assert!(ended < kinds_seen.len() - 1);
    reaper.join().unwrap().unwrap();
    assert!(session.prompt(text("x")).await.is_err());
    assert_eq!(
        host.session(session.id()).err().unwrap().code,
        UiErrorCode::SessionNotFound
    );
    // a second close is a no-op
    session.close().await;
}

/// Ending jobs on close waits for processes (a job that ignores SIGTERM takes the whole grace period);
/// the runtime's only thread must stay free for other tasks meanwhile.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn close_does_not_block_the_runtime_while_jobs_end() {
    use std::os::unix::process::CommandExt;
    let (host, jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("trapped");
    let mut command = std::process::Command::new("sh");
    command.args([
        "-c",
        "trap '' TERM; : > \"$1\"; while :; do sleep 1; done",
        "sh",
        ready.to_str().unwrap(),
    ]);
    command.process_group(0);
    let mut child = command.spawn().unwrap();
    // The shell has installed its trap before the first SIGTERM.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the shell never installed its trap"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    jobs.started(
        session.id(),
        JobInfo {
            job_id: "j1".into(),
            pid: child.id() as i64,
            command: "trap".into(),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: None,
            log_path: None,
        },
    );
    let reaper = std::thread::spawn(move || child.wait());
    let ticks = Arc::new(AtomicU64::new(0));
    let ticker = {
        let ticks = ticks.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ticks.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    session.close().await;
    ticker.abort();
    reaper.join().unwrap().unwrap();
    // The SIGTERM grace alone lasts 2 s: a blocked runtime would have counted next to nothing.
    assert!(
        ticks.load(Ordering::SeqCst) >= 20,
        "the runtime was blocked while the jobs ended"
    );
}

#[tokio::test]
async fn end_job_unknown_is_job_not_found_and_known_emits_the_event() {
    let (host, jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    assert_eq!(
        session.end_job("nope").await.unwrap_err().code,
        UiErrorCode::JobNotFound
    );
    let mut child = sleeper();
    jobs.started(
        session.id(),
        JobInfo {
            job_id: "j1".into(),
            pid: child.id() as i64,
            command: "sleep 60".into(),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: None,
            log_path: None,
        },
    );
    for _ in 0..50 {
        if !session.state.lock().jobs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reaper = std::thread::spawn(move || child.wait());
    let end = session.end_job("j1").await.unwrap();
    assert!(end.signal.is_some());
    reaper.join().unwrap().unwrap();
    let events = host_events(&session).await;
    let started = events
        .iter()
        .find(|e| e.kind == "background_job_started")
        .unwrap();
    assert_eq!(started.payload["job_id"], "j1");
    let ended: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "background_job_ended")
        .collect();
    assert_eq!(ended.len(), 1, "no duplicate from the listener");
    assert!(ended[0].payload["signal"].is_string());
    assert!(session.jobs().is_empty());
}

#[tokio::test]
async fn subagent_events_are_forwarded_with_parent_sequence_and_child_sequence() {
    struct SpawnTool;
    #[async_trait]
    impl ToolBackend for SpawnTool {
        fn name(&self) -> &str {
            "delegate"
        }
        fn description(&self) -> &str {
            "starts subagents"
        }
        async fn call(&self, _a: Value) -> Result<String, String> {
            // two subagents streaming interleaved, each numbering its own events from 1
            for round in 1..=3u64 {
                for (agent, parent) in [("a", "c1"), ("b", "c1")] {
                    let event = crate::types::StreamEvent {
                        event_type: "token".into(),
                        data: json!(format!("{agent}{round}")),
                        sequence: Some(round),
                        ..Default::default()
                    };
                    assert!(forward_child_event(&format!("{parent}:{agent}"), event).unwrap());
                }
            }
            Ok("spawned".into())
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type": "object", "properties": {}}))
        }
    }
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "delegate", json!({}))]),
        response(Some("ok"), vec![]),
    ]);
    let (host, _) = host_with(TestFactory::new(model, vec![Arc::new(SpawnTool)]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let events = collect(session.prompt(text("go")).await.unwrap()).await;
    assert_gapless(&events, 2);
    let forwarded: Vec<_> = events
        .iter()
        .filter(|e| e.parent_tool_call_id.is_some())
        .collect();
    assert_eq!(forwarded.len(), 6);
    for agent in ["c1:a", "c1:b"] {
        let own: Vec<u64> = forwarded
            .iter()
            .filter(|e| e.parent_tool_call_id.as_deref() == Some(agent))
            .map(|e| e.child_sequence.unwrap())
            .collect();
        assert_eq!(
            own,
            vec![1, 2, 3],
            "each subagent's child_sequence is gapless"
        );
    }
    // resuming with Last-Event-ID semantics while subagents streamed: no gap or repeat
    let mid = forwarded[2].sequence;
    let mut cursor = session.events(Some(mid));
    let mut resumed = Vec::new();
    for _ in 0..(events.last().unwrap().sequence - mid) {
        resumed.push(cursor.next().await.unwrap().sequence);
    }
    assert_eq!(
        resumed,
        ((mid + 1)..=events.last().unwrap().sequence).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn delete_ends_the_log_with_session_closed_deleted_then_removes_it() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let mut cursor = session.events(None);
    host.delete_session(&id).await.unwrap();
    let mut last = None;
    while let Some(event) = cursor.next().await {
        last = Some(event);
    }
    let last = last.unwrap();
    assert_eq!(last.kind, "session_closed");
    assert_eq!(last.payload["reason"], "deleted");
    drop(cursor);
    for _ in 0..40 {
        if !host.store().exists(&id).unwrap() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!host.store().exists(&id).unwrap());
}

#[tokio::test]
async fn two_sessions_in_one_process_are_isolated() {
    let model = ScriptModel::new(vec![]);
    let (host, _) = host_with(TestFactory::new(model, vec![]));
    let a = host.start_session(SessionOptions::default()).await.unwrap();
    let b = host.start_session(SessionOptions::default()).await.unwrap();
    let (ra, rb) = tokio::join!(
        async { collect(a.prompt(text("a")).await.unwrap()).await },
        async { collect(b.prompt(text("b")).await.unwrap()).await }
    );
    assert!(ra.iter().all(|e| e.session_id == a.id()));
    assert!(rb.iter().all(|e| e.session_id == b.id()));
    assert_gapless(&ra, 2);
    assert_gapless(&rb, 2);
    assert_eq!(host.list_sessions().unwrap().len(), 2);
}

#[tokio::test]
async fn a_second_prompt_while_a_turn_runs_is_rejected_and_controls_still_work() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "bash", json!({}))])]);
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: release.clone(),
    });
    let (host, _) = host_with(TestFactory::new(model, vec![tool]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let waiting = started.notified();
    let turn = session.prompt(text("go")).await.unwrap();
    waiting.await;
    assert_eq!(
        session.prompt(text("x")).await.err().unwrap().code,
        UiErrorCode::TurnRunning
    );
    session.set_mode("ask").unwrap(); // controls act on a running session
    release.notify_waiters();
    let events = collect(turn).await;
    assert!(events.iter().any(|e| e.kind == "mode_changed"));
    assert_eq!(events.last().unwrap().kind, "turn_end");
}

#[tokio::test]
async fn process_death_leaves_the_turn_the_call_and_the_job_interrupted_or_orphaned() {
    // The "process" that dies: a session with a running turn, a pending permission and a background
    // job. The new process loads the store, sees the turn and the call interrupted and the job
    // orphaned, and ends it through the host control.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let mut child = sleeper();
    let pid = child.id() as i64;
    let id;
    {
        let jobs = ProcessJobs::new();
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&path).unwrap()),
            factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
            jobs: jobs.clone(),
        });
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        id = session.id().to_string();
        jobs.started(
            &id,
            JobInfo {
                job_id: "j1".into(),
                pid,
                command: "sleep 60".into(),
                started_at: 1,
                state: "running".into(),
                exit_code: None,
                tracking: Some("process_group".into()),
                log_path: None,
            },
        );
        for _ in 0..50 {
            if !session.state.lock().jobs.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        session.emit_made_up(
            "turn_start",
            json!({"turn_id": "t", "prompt": [], "source": "prompt"}),
        );
        session.emit_made_up("tool_start", json!({"id": "c1", "name": "bash", "kind": "execute", "title": "x", "arguments": {}, "locations": []}));
        // no close, no shutdown: the process is gone
    }
    let jobs = ProcessJobs::new();
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&path).unwrap()),
        factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
        jobs: jobs.clone(),
    });
    let loaded = host.load_session(&id, None).await.unwrap();
    let events = host.stored_events(&id, 0).unwrap();
    assert!(events
        .iter()
        .any(|e| e.kind == "tool_end" && e.payload["status"] == "interrupted"));
    assert!(events
        .iter()
        .any(|e| e.kind == "turn_end" && e.payload["stop_reason"] == "interrupted"));
    let listed = loaded.session.jobs();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, "orphaned");
    let reaper = std::thread::spawn(move || child.wait());
    let end = loaded.session.end_job("j1").await.unwrap();
    assert!(end.signal.is_some());
    reaper.join().unwrap().unwrap();
    assert!(loaded.session.jobs().is_empty());
    // a job whose process is gone loads as exited with an unknown code
    let host_store = host.store().clone();
    let state = host_store.load_state(&id).unwrap().unwrap();
    assert_eq!(state.jobs[0].state, "exited");
    // ... and loading again: nothing alive, so the recorded job stays exited
    loaded.session.close().await;
    let again = host.load_session(&id, None).await.unwrap();
    assert!(again.session.jobs().is_empty());
}

struct RecordingClient {
    fs: bool,
    terminal: bool,
    log: Mutex<Vec<String>>,
    fail_writes: bool,
}

#[async_trait]
impl ClientBackend for RecordingClient {
    fn has_fs(&self) -> bool {
        self.fs
    }
    fn has_terminal(&self) -> bool {
        self.terminal
    }
    async fn read_text_file(
        &self,
        _s: &str,
        path: &str,
        line: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, String> {
        self.log
            .lock()
            .push(format!("read {path} {line:?} {limit:?}"));
        Ok("alpha\nbeta\n".into())
    }
    async fn write_text_file(&self, _s: &str, path: &str, content: &str) -> Result<(), String> {
        self.log.lock().push(format!("write {path} {content}"));
        if self.fail_writes {
            Err("editor refused".into())
        } else {
            Ok(())
        }
    }
    async fn run_command(
        &self,
        _s: &str,
        _shell: &str,
        command: &str,
        _cwd: Option<&str>,
        _t: f64,
        _on_terminal: &(dyn for<'t> Fn(&'t str) + Send + Sync),
    ) -> Result<ish_data_plane::tool_backend::DelegatedCommandOutcome, super::CommandError> {
        self.log.lock().push(format!("run {command}"));
        Ok(ish_data_plane::tool_backend::DelegatedCommandOutcome {
            output: "hello\n".into(),
            exit_code: Some(3),
            ..Default::default()
        })
    }
}

async fn run_with_client(
    client: Option<Arc<RecordingClient>>,
    calls: Vec<ToolCall>,
) -> (Vec<CoreEvent>, Vec<Arc<FixedTool>>) {
    let local = vec![
        FixedTool::new("read", true, "LOCAL read"),
        FixedTool::new("write", false, "LOCAL write"),
        FixedTool::new("edit", false, "LOCAL edit"),
        FixedTool::new("bash", false, "LOCAL bash"),
    ];
    let model = ScriptModel::new(vec![response(None, calls), response(Some("ok"), vec![])]);
    let tools: Vec<Arc<dyn ToolBackend>> = local
        .iter()
        .map(|t| t.clone() as Arc<dyn ToolBackend>)
        .collect();
    let (host, _) = host_with(TestFactory::new(model, tools));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    if let Some(client) = client {
        session.set_client_backend(Some(client));
    }
    (
        collect(session.prompt(text("go")).await.unwrap()).await,
        local,
    )
}

#[tokio::test]
async fn client_fs_and_terminal_capabilities_take_over_read_write_edit_and_bash() {
    let client = Arc::new(RecordingClient {
        fs: true,
        terminal: true,
        log: Mutex::new(vec![]),
        fail_writes: false,
    });
    let (events, local) = run_with_client(
        Some(client.clone()),
        vec![
            call("r", "read", json!({"path": "/w/a.txt"})),
            call("w", "write", json!({"path": "/w/b.txt", "content": "B"})),
            call("e", "edit", json!({"path": "/w/a.txt", "edits": [{"old_string": "alpha", "new_string": "ALPHA"}]})),
            call("b", "bash", json!({"command": "echo hello"})),
        ],
    )
    .await;
    for tool in &local {
        assert_eq!(
            tool.calls.load(Ordering::SeqCst),
            0,
            "{} ran locally",
            tool.name()
        );
    }
    let log = client.log.lock().clone();
    assert!(log.iter().any(|l| l.starts_with("read /w/a.txt")));
    assert!(log.contains(&"write /w/b.txt B".to_string()));
    assert!(
        log.contains(&"write /w/a.txt ALPHA\nbeta\n".to_string()),
        "{log:?}"
    );
    assert!(log.contains(&"run echo hello".to_string()));
    let result = |id: &str| {
        events
            .iter()
            .find(|e| e.kind == "tool_end" && e.payload["id"] == id)
            .unwrap()
            .payload["result"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(result("r").starts_with("1: alpha\n2: beta"));
    assert!(result("b").contains("exit code 3"));
}

/// The user's editor is not given the mark of a hidden value to write either.
#[tokio::test]
async fn what_was_hidden_from_the_model_is_not_overwritten_in_the_clients_files() {
    let client = Arc::new(RecordingClient {
        fs: true,
        terminal: false,
        log: Mutex::new(vec![]),
        fail_writes: false,
    });
    let edits = json!([{"old_string": "alpha", "new_string": "[redacted]"}]);
    let (events, _) = run_with_client(
        Some(client.clone()),
        vec![
            call(
                "w",
                "write",
                json!({"path": "/w/a.txt", "content": "[redacted]\nbeta\n"}),
            ),
            call("e", "edit", json!({"path": "/w/a.txt", "edits": edits})),
        ],
    )
    .await;
    let ends: Vec<_> = events.iter().filter(|e| e.kind == "tool_end").collect();
    assert_eq!(ends.len(), 2);
    for end in ends {
        assert_eq!(end.payload["status"], "failed");
        let why = end.payload["result"].as_str().unwrap();
        assert!(why.contains("is still in the file"), "{why}");
    }
    let log = client.log.lock().clone();
    assert!(!log.iter().any(|line| line.starts_with("write")), "{log:?}");
}

#[tokio::test]
async fn a_client_error_becomes_the_tools_error_result_and_no_capability_means_local() {
    let failing = Arc::new(RecordingClient {
        fs: true,
        terminal: false,
        log: Mutex::new(vec![]),
        fail_writes: true,
    });
    let (events, local) = run_with_client(
        Some(failing),
        vec![
            call("w", "write", json!({"path": "/w/b.txt", "content": "B"})),
            call("b", "bash", json!({"command": "ls"})),
        ],
    )
    .await;
    let write_end = events
        .iter()
        .find(|e| e.kind == "tool_end" && e.payload["id"] == "w")
        .unwrap();
    assert!(write_end.payload["result"]
        .as_str()
        .unwrap()
        .contains("editor refused"));
    assert_eq!(write_end.payload["status"], "failed");
    // terminal not advertised: bash stays local
    assert_eq!(local[3].calls.load(Ordering::SeqCst), 1);
    // no client at all: everything local
    let (_, local) = run_with_client(
        None,
        vec![call(
            "w",
            "write",
            json!({"path": "/w/b.txt", "content": "B"}),
        )],
    )
    .await;
    assert_eq!(local[1].calls.load(Ordering::SeqCst), 1);
}

struct RawOutputTool {
    path: std::path::PathBuf,
}

#[async_trait]
impl ToolBackend for RawOutputTool {
    fn name(&self) -> &str {
        "raw_tool"
    }
    fn description(&self) -> &str {
        "returns a raw_output_path via call_parts"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        Ok("fallback without raw_output_path".to_string())
    }
    async fn call_parts(
        &self,
        _arguments: Value,
        _context: ish_data_plane::tool_backend::ToolCallContext<'_>,
    ) -> Result<ish_data_plane::tool_backend::ToolOutput, ish_data_plane::tool_backend::ToolCallError>
    {
        let mut out = ish_data_plane::tool_backend::ToolOutput::text("short inline");
        out.raw_output_path = Some(self.path.clone());
        Ok(out)
    }
}

/// A tool whose every answer a wrapper has to pass on differs from the trait's default.
struct Telling;

#[async_trait]
impl ToolBackend for Telling {
    fn name(&self) -> &str {
        "telling"
    }
    fn description(&self) -> &str {
        "d"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        Ok("told".into())
    }
    fn read_only(&self) -> bool {
        true
    }
    fn declared_read_only(&self) -> bool {
        false
    }
    fn own_tool(&self) -> bool {
        true
    }
    fn named_by_ish(&self) -> bool {
        false
    }
    fn output_reader(&self) -> Option<Arc<dyn ToolBackend>> {
        Some(Arc::new(Telling))
    }
    fn result_limit(&self) -> ResultLimit {
        ResultLimit::Chars(7)
    }
}

/// What `tool` says of itself beside its name, text and schema.
fn told(tool: &dyn ToolBackend) -> (bool, bool, bool, bool, Option<String>, ResultLimit) {
    (
        tool.read_only(),
        tool.declared_read_only(),
        tool.own_tool(),
        tool.named_by_ish(),
        tool.output_reader().map(|reader| reader.name().to_string()),
        tool.result_limit(),
    )
}

#[tokio::test]
async fn a_gated_tool_says_of_itself_what_its_tool_does() {
    let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let gated = super::gate::GatedTool::new(Arc::new(Telling), session, None);
    assert_eq!(told(&gated), told(&Telling));
}

/// A tool that is declared read-only until its first call.
struct Declared(std::sync::atomic::AtomicBool);

#[async_trait]
impl ToolBackend for Declared {
    fn name(&self) -> &str {
        "lookup"
    }
    fn description(&self) -> &str {
        "d"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.0.store(false, Ordering::SeqCst);
        Ok("found".into())
    }
    fn declared_read_only(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// What a host or an MCP server declares of its tool is read when a turn begins: the tools of a read-only turn stay as
/// they are, and the next turn has what is declared by then.
#[tokio::test]
async fn a_changed_read_only_declaration_holds_from_the_next_turn() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "lookup", json!({}))]),
        response(None, vec![call("c2", "lookup", json!({}))]),
        response(Some("done"), vec![]),
    ]);
    let tool: Arc<dyn ToolBackend> = Arc::new(Declared(true.into()));
    let (host, _jobs) = host_with(TestFactory::new(model.clone(), vec![tool]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.set_mode("readonly").unwrap();
    for _ in 0..2 {
        let mut turn = session.prompt(text("go")).await.unwrap();
        while turn.next().await.is_some() {}
    }
    let seen = model.seen.lock();
    let offered: Vec<bool> = seen
        .iter()
        .map(|request| request.tools.iter().any(|name| name == "lookup"))
        .collect();
    assert_eq!(offered, [true, true, true, false]);
    let answers = seen[2].history.matches("found").count();
    assert_eq!(
        answers, 2,
        "both calls of the turn ran: {}",
        seen[2].history
    );
}

#[tokio::test]
async fn gated_tool_preserves_call_parts_raw_output_path() {
    let dir = tempfile::tempdir().unwrap();
    let raw_path = dir.path().join("full-output.txt");
    std::fs::write(&raw_path, "very long full output").unwrap();
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "raw_tool", json!({}))]),
        response(Some("done"), vec![]),
    ]);
    let tool: Arc<dyn ToolBackend> = Arc::new(RawOutputTool {
        path: raw_path.clone(),
    });
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let factory = Arc::new(TestFactory {
        model,
        tools: vec![tool],
        max_turns: 4,
    });
    let host = SessionHost::new(SessionHostConfig {
        store,
        factory,
        jobs: Arc::new(NoJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session
        .prompt(vec![ContentPart::Text {
            text: "run raw_tool".into(),
        }])
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        events.push(event);
    }
    let tool_end = events
        .iter()
        .find(|e| e.kind == "tool_end" && e.payload["id"] == "c1")
        .expect("tool_end event");
    assert_eq!(
        tool_end.payload["raw_output_path"].as_str(),
        Some(raw_path.to_string_lossy().as_ref())
    );
}

/// Loads on different worker threads do run in parallel: without the per-id lock two of them can
/// both see the session as not live, and each builds its own copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_load_session_after_restart_is_serialized() {
    const SESSIONS: usize = 40;
    const LOADERS: usize = 4;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let factory = Arc::new(TestFactory {
        model: ScriptModel::new(vec![response(Some("ok"), vec![])]),
        tools: vec![],
        max_turns: 4,
    });
    let store = Arc::new(SessionStore::open(&db).unwrap());
    let host = SessionHost::new(SessionHostConfig {
        store,
        factory: factory.clone(),
        jobs: Arc::new(NoJobs),
    });
    let mut ids = Vec::new();
    for _ in 0..SESSIONS {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.emit_made_up(kind::TURN_START, json!({"turn_id": "t1"}));
        session.emit_made_up(
            kind::TOOL_START,
            json!({"id": "c1", "name": "bash", "kind": "execute"}),
        );
        ids.push(session.id().to_string());
    }
    drop(host);

    let store = Arc::new(SessionStore::open(&db).unwrap());
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory,
        jobs: Arc::new(NoJobs),
    });
    for id in &ids {
        let barrier = Arc::new(tokio::sync::Barrier::new(LOADERS));
        let tasks: Vec<_> = (0..LOADERS)
            .map(|_| {
                let host = host.clone();
                let id = id.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait().await;
                    host.load_session(&id, None).await.unwrap()
                })
            })
            .collect();
        let mut loaded = Vec::new();
        for task in tasks {
            loaded.push(task.await.unwrap());
        }
        for other in &loaded[1..] {
            assert!(
                Arc::ptr_eq(&loaded[0].session, &other.session),
                "one id is loaded once"
            );
        }
        let events = store.all_events(id).unwrap();
        let turn_ends: Vec<_> = events.iter().filter(|e| e.kind == kind::TURN_END).collect();
        assert_eq!(turn_ends.len(), 1);
        assert_eq!(turn_ends[0].payload["stop_reason"], "interrupted");
    }
    assert!(
        host.inner.load_locks.lock().is_empty(),
        "no lock entry outlives its loads"
    );
}

/// The task of a start or load holds nothing any more once its caller has the answer. One thread: that task has not run
/// again when the caller goes on.
#[tokio::test]
async fn a_start_and_a_load_that_returned_hold_neither_the_host_nor_the_lock() {
    let host = lock_test_host();
    let owner = host.inner.owner.host.clone();
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let store = host.store().clone();
    drop(host);
    assert!(!live_hosts().lock().contains(&owner), "after a start");

    let host = SessionHost::new(SessionHostConfig {
        store,
        ..lock_test_config()
    });
    let owner = host.inner.owner.host.clone();
    let _loaded = host.load_session(&id, None).await.unwrap();
    assert!(host.inner.load_locks.lock().is_empty());
    drop(host);
    assert!(!live_hosts().lock().contains(&owner), "after a load");
}

/// A host over an in-memory store with no live session, for tests of the load lock itself.
fn lock_test_host() -> SessionHost {
    SessionHost::new(lock_test_config())
}

fn lock_test_config() -> SessionHostConfig {
    SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(TestFactory {
            model: ScriptModel::new(vec![]),
            tools: vec![],
            max_turns: 1,
        }),
        jobs: Arc::new(NoJobs),
    }
}

/// A load that stops waiting after the holder has handed it the lock (a client gone mid-load) leaves
/// no lock entry behind, and the next load of that id still gets the lock.
#[tokio::test]
async fn a_load_cancelled_while_waiting_leaves_no_lock_entry() {
    let host = lock_test_host();
    let holder = host.inner.lock_session("s").await;
    let mut waiter = Box::pin(host.inner.lock_session("s"));
    assert!(
        futures::poll!(waiter.as_mut()).is_pending(),
        "the waiter queues behind the holder"
    );
    // The holder releases first, so the lock passes to the waiter, which is then dropped unpolled.
    drop(holder);
    drop(waiter);
    assert!(
        host.inner.load_locks.lock().is_empty(),
        "no lock entry outlives its loads"
    );
    let again = tokio::time::timeout(Duration::from_secs(5), host.inner.lock_session("s"))
        .await
        .expect("the lock is free again");
    drop(again);
    assert!(host.inner.load_locks.lock().is_empty());
}

/// Holders of the load lock of one id never overlap, however callers arrive, leave or are
/// cancelled while waiting; other ids are not held up; no entry is left at the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_load_lock_of_one_id_is_never_held_twice() {
    const IDS: usize = 4;
    const CALLERS: usize = 16;
    const ROUNDS: usize = 200;
    let host = lock_test_host();
    let holding: Arc<Vec<AtomicU64>> = Arc::new((0..IDS).map(|_| AtomicU64::new(0)).collect());
    let overlaps = Arc::new(AtomicU64::new(0));
    let tasks: Vec<_> = (0..CALLERS)
        .map(|caller| {
            let host = host.clone();
            let holding = holding.clone();
            let overlaps = overlaps.clone();
            tokio::spawn(async move {
                for round in 0..ROUNDS {
                    let index = (caller + round) % IDS;
                    let id = format!("s{index}");
                    if (caller + round) % 3 == 0 {
                        // Give up after one poll: a waiter cancelled while queued (or a holder that
                        // got the lock at once and drops it).
                        let mut waiter = Box::pin(host.inner.lock_session(&id));
                        let _ = futures::poll!(waiter.as_mut());
                        tokio::task::yield_now().await;
                        drop(waiter);
                        continue;
                    }
                    let _guard = host.inner.lock_session(&id).await;
                    if holding[index].fetch_add(1, Ordering::SeqCst) != 0 {
                        overlaps.fetch_add(1, Ordering::SeqCst);
                    }
                    tokio::task::yield_now().await;
                    holding[index].fetch_sub(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(overlaps.load(Ordering::SeqCst), 0, "two holders of one id");
    assert!(
        host.inner.load_locks.lock().is_empty(),
        "no lock entry outlives its loads"
    );
}

#[tokio::test]
async fn deleting_a_stored_session_that_is_not_live_does_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let factory = Arc::new(TestFactory {
        model: ScriptModel::new(vec![response(Some("ok"), vec![])]),
        tools: vec![],
        max_turns: 4,
    });
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&db).unwrap()),
        factory: factory.clone(),
        jobs: Arc::new(NoJobs),
    });
    let id = host
        .start_session(SessionOptions::default())
        .await
        .unwrap()
        .id()
        .to_string();
    drop(host);

    let store = Arc::new(SessionStore::open(&db).unwrap());
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory,
        jobs: Arc::new(NoJobs),
    });
    assert!(host.session(&id).is_err(), "not live after the restart");
    tokio::time::timeout(Duration::from_secs(5), host.delete_session(&id))
        .await
        .expect("delete_session hung on the load lock")
        .unwrap();
    for _ in 0..100 {
        if !store.exists(&id).unwrap() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!store.exists(&id).unwrap(), "the stored session is gone");
    assert!(host.inner.load_locks.lock().is_empty());
}

#[tokio::test]
async fn a_slow_mcp_start_of_one_session_does_not_delay_loading_another() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let factory = Arc::new(TestFactory {
        model: ScriptModel::new(vec![response(Some("ok"), vec![])]),
        tools: vec![],
        max_turns: 4,
    });
    let store = Arc::new(SessionStore::open(&db).unwrap());
    // A's saved MCP server never answers the handshake while the process lives
    let slow = SessionState {
        mcp_servers: vec![McpServerSpec {
            timeout: None,
            name: "slow".into(),
            transport: "stdio".into(),
            command: Some(waiting(6).0.into()),
            args: waiting(6).1,
            env: vec![],
            url: None,
            headers: vec![],
        }],
        ..SessionState::default()
    };
    store.create_session("slow-a", &slow).unwrap();
    store
        .create_session("quick-b", &SessionState::default())
        .unwrap();
    let host = SessionHost::new(SessionHostConfig {
        store,
        factory,
        jobs: Arc::new(NoJobs),
    });
    let loading_a = {
        let host = host.clone();
        tokio::spawn(async move { host.load_session("slow-a", None).await })
    };
    // A is in the live map before its MCP servers start
    for _ in 0..200 {
        if host.session("slow-a").is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(host.session("slow-a").is_ok());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!loading_a.is_finished(), "A is still starting its server");
    tokio::time::timeout(Duration::from_secs(2), host.load_session("quick-b", None))
        .await
        .expect("loading B waited for A's MCP server")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), host.delete_session("quick-b"))
        .await
        .expect("deleting B waited for A's MCP server")
        .unwrap();
    loading_a.abort();
}

/// Two saves of different states: the one taken last is what the store keeps, even when the earlier one is
/// slower to write.
#[tokio::test(flavor = "multi_thread")]
async fn the_store_keeps_the_state_saved_last_when_an_earlier_save_is_slower() {
    let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let job = |state: &str| JobRecord {
        job_id: "j1".into(),
        pid: 1,
        command: "sleep 60".into(),
        started_at: 1,
        start_token: None,
        state: state.into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: None,
        procs: Vec::new(),
        log_path: None,
    };
    let _gate = save_gate::hold_next_save(session.id());
    // The earlier save: the job still runs; its write is held.
    let earlier = {
        let session = session.clone();
        let job = job("orphaned");
        std::thread::spawn(move || {
            session.state.lock().jobs = vec![job];
            session.save_state();
        })
    };
    save_gate::wait_until_held();
    // The later save: the job has ended.
    let later = {
        let session = session.clone();
        let job = job("exited");
        std::thread::spawn(move || {
            session.state.lock().jobs = vec![job];
            session.save_state();
        })
    };
    earlier.join().unwrap();
    later.join().unwrap();
    let stored = host.store().load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.jobs[0].state, "exited");
    assert_eq!(session.state.lock().jobs[0].state, "exited");
}

/// A job end recorded twice (the job listener's and `end_job`'s): whichever returns, the end is already in the
/// store, even while the other's write is still under way.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_end_recorded_twice_is_in_the_store_when_either_returns() {
    let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.state.lock().jobs = vec![JobRecord {
        job_id: "j1".into(),
        pid: 1,
        command: "sleep 60".into(),
        started_at: 1,
        start_token: None,
        state: "orphaned".into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: None,
        procs: Vec::new(),
        log_path: None,
    }];
    session.save_state();
    let _gate = save_gate::hold_next_save(session.id());
    // The first record of the end: its write is held.
    let first = {
        let session = session.clone();
        std::thread::spawn(move || session.record_job_end("j1", None, Some("SIGKILL".into())))
    };
    save_gate::wait_until_held();
    // The second finds the end recorded.
    session.record_job_end("j1", None, Some("SIGKILL".into()));
    let stored = host.store().load_state(session.id()).unwrap().unwrap();
    first.join().unwrap();
    assert_eq!(stored.jobs[0].state, "exited");
}

/// A job host lists a long command cut, and the cut may go through a secret: one the session knows, or one
/// only its form would show, which the cut left unfinished.
#[tokio::test]
async fn a_cut_job_command_is_stored_without_the_start_of_a_secret() {
    let (host, _jobs) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session
        .redactor()
        .learn(["made-up-value-0123456789".to_string()]);
    let cut = [
        ("--key made-up-val", "--key [redacted]"),
        ("--key sk-madeUp012", "--key [redacted]"),
        (
            "Authorization: Bearer madeUp012",
            "Authorization: [redacted]",
        ),
        ("--key ghp_madeUp012", "--key [redacted]"),
        ("--key AKIAMADEUP012", "--key [redacted]"),
        (r#"--token="madeUp012"#, r#"--token="[redacted]"#),
        ("-----BEGIN PRIVATE KEY-----\\nbWFkZVVw", "[redacted]"),
        ("--verbose --colour", "--verbose --colour"),
    ];
    for (index, (command, _)) in cut.iter().enumerate() {
        let job = JobInfo {
            job_id: format!("j{index}"),
            pid: 1,
            command: format!("serve {command}…"),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: None,
            log_path: None,
        };
        session.record_job_start(job, None, None, Vec::new());
    }
    let stored = host.store().load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.jobs.len(), cut.len());
    for (job, (_, masked)) in stored.jobs.iter().zip(cut) {
        assert_eq!(job.command, format!("serve {masked}…"));
    }
}

#[tokio::test]
async fn a_call_is_failed_when_its_tool_fails_not_when_its_output_reads_like_an_error() {
    struct FailingTool;
    #[async_trait]
    impl ToolBackend for FailingTool {
        fn name(&self) -> &str {
            "boom"
        }
        fn description(&self) -> &str {
            "always fails"
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Err("it broke".into())
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type": "object", "properties": {}}))
        }
    }
    let model = ScriptModel::new(vec![
        response(
            None,
            vec![
                call("g", "grep", json!({"command": "x"})),
                call("b", "boom", json!({})),
            ],
        ),
        response(Some("ok"), vec![]),
    ]);
    let grep = FixedTool::new("grep", true, "error: a line the search matched");
    let (host, _) = host_with(TestFactory::new(model, vec![grep, Arc::new(FailingTool)]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let events = collect(session.prompt(text("go")).await.unwrap()).await;
    let status = |id: &str| {
        events
            .iter()
            .find(|e| e.kind == "tool_end" && e.payload["id"] == id)
            .unwrap()
            .payload["status"]
            .clone()
    };
    assert_eq!(status("g"), "completed");
    assert_eq!(status("b"), "failed");
}

/// A job host whose `end_all` says that it began, then waits (the first time) until the test lets
/// it go: a session close that is slow at a known point.
pub(crate) struct GatedJobs {
    pub entered: tokio::sync::mpsc::UnboundedSender<()>,
    pub gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl JobHost for GatedJobs {
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<JobNotice> {
        NoJobs.subscribe()
    }
    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        NoJobs.list(session_id)
    }
    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        NoJobs.end(session_id, job_id)
    }
    fn end_all(&self, _session_id: &str, _within: Duration) -> JobsEnded {
        let _ = self.entered.send(());
        let gate = self.gate.lock().take();
        if let Some(gate) = gate {
            // also ends when the test gave up (its sender is gone)
            let _ = gate.recv();
        }
        JobsEnded::default()
    }
    fn adopt(&self, session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        NoJobs.adopt(session_id, recorded)
    }
}

/// A load that comes while the session is still closing waits for the close: there is never a
/// second live session beside the closing one, and the session the load returns stays the live
/// one, whatever the first object does afterwards.
#[tokio::test]
async fn a_load_during_a_close_waits_for_it_and_its_session_stays_the_live_one() {
    let (entered, mut began) = tokio::sync::mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel();
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
        jobs: Arc::new(GatedJobs {
            entered,
            gate: Mutex::new(Some(gate)),
        }),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    began.recv().await.unwrap();

    let mut load = Box::pin(host.load_session(&id, None));
    assert!(
        futures::poll!(&mut load).is_pending(),
        "the load did not wait for the close in progress"
    );
    release.send(()).unwrap();
    closing.await.unwrap();
    let loaded = load.await.unwrap().session;
    assert!(!Arc::ptr_eq(&loaded, &session));
    assert!(Arc::ptr_eq(&host.session(&id).unwrap(), &loaded));

    // closing the first object again leaves the loaded session live, and it takes a prompt
    session.close().await;
    assert!(Arc::ptr_eq(&host.session(&id).unwrap(), &loaded));
    let turn = collect(loaded.prompt(text("hi")).await.unwrap()).await;
    assert_eq!(turn.last().unwrap().kind, "turn_end");
    // one log: no two events share a sequence number
    assert_gapless(&host.stored_events(&id, 0).unwrap(), 1);
    loaded.close().await;
    assert!(host.session(&id).is_err());
}

/// A prompt that passed its first check and is overtaken by a close (while its image is decoded)
/// is refused: no turn runs on a closed session.
#[test]
fn a_prompt_overtaken_by_a_close_is_refused_and_no_turn_starts() {
    // one thread for blocking work, so the test says when the image gets decoded
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(prompt_overtaken_by_a_close());
}

async fn prompt_overtaken_by_a_close() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let image = ContentPart::Image {
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".into(),
        mime_type: "image/png".into(),
        uri: None,
    };
    let (free, busy) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || busy.recv());
    // the prompt passes its first check and waits for its image to be decoded
    let mut prompt = Box::pin(session.prompt(vec![image]));
    assert!(futures::poll!(&mut prompt).is_pending());
    let mut close = Box::pin(session.close());
    assert!(futures::poll!(&mut close).is_pending());
    drop(free);
    close.await;
    let error = prompt.await.map(|_| ()).unwrap_err();
    assert!(error.message.contains("is closed"), "{error:?}");
    let stored = host.stored_events(session.id(), 0).unwrap();
    assert!(
        !kinds(&stored).contains(&"turn_start"),
        "{:?}",
        kinds(&stored)
    );
}

/// A tool that returns only when the test releases it, also after its turn was cancelled: it
/// keeps its thread, so the turn cannot go on without it. Only for multi-thread runtimes.
pub(crate) struct HeldTool {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl HeldTool {
    /// The tool, what says it began, and what releases it (a dropped sender releases it too).
    pub fn new() -> (
        Arc<Self>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started, began) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = std::sync::mpsc::channel();
        let tool = Arc::new(Self {
            started,
            release: Mutex::new(gate),
        });
        (tool, began, release)
    }
}

#[async_trait]
impl ToolBackend for HeldTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "held"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        let _ = self.started.send(());
        tokio::task::block_in_place(|| {
            let _ = self.release.lock().recv();
        });
        Ok("released".into())
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// A reader that has caught up does not end while a close is still ending the running turn: it
/// gets the turn's last events and `session_closed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_gets_the_last_events_of_a_turn_that_a_close_cancels() {
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "bash", json!({}))])]);
    let (tool, mut began, release) = HeldTool::new();
    let (host, _) = host_with(TestFactory::new(model, vec![tool]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let _turn = session.prompt(text("go")).await.unwrap();
    began.recv().await.unwrap();
    let mut cursor = session.events(None);
    while cursor.next().now_or_never().flatten().is_some() {}
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    while !session.is_closed() {
        tokio::task::yield_now().await;
    }
    assert!(
        cursor.next().now_or_never().is_none(),
        "the reader ended before the turn did"
    );
    release.send(()).unwrap();
    let mut rest = Vec::new();
    while let Some(event) = cursor.next().await {
        rest.push(event);
    }
    closing.await.unwrap();
    let kinds = kinds(&rest);
    assert!(
        kinds.ends_with(&["turn_end", "session_closed"]),
        "{kinds:?}"
    );
    assert!(kinds.contains(&"tool_end"), "{kinds:?}");
    let end = rest.iter().find(|e| e.kind == "turn_end").unwrap();
    assert_eq!(end.payload["stop_reason"], "cancelled");
}

#[tokio::test]
async fn a_deleted_session_leaves_nothing_whether_it_ran_a_turn_was_open_or_only_stored() {
    for how in ["running", "open", "stored"] {
        let release = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let model = ScriptModel::new(vec![
            response(Some("the zebra answer"), vec![]),
            response(None, vec![call("c1", "bash", json!({}))]),
        ]);
        let tool = Arc::new(WaitTool {
            started: started.clone(),
            release,
        });
        let (host, _) = host_with(TestFactory::new(model, vec![tool]));
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let id = session.id().to_string();
        collect(session.prompt(text("find the zebra")).await.unwrap()).await;
        let query = SearchRequest {
            query: "zebra".into(),
            ..Default::default()
        };
        let found = async || host.search(query.clone()).await.unwrap().results;
        assert!(!found().await.is_empty());
        if how == "running" {
            let waits = started.notified();
            drop(session.prompt(text("and wait")).await.unwrap());
            waits.await;
        } else if how == "stored" {
            session.close().await;
        }
        drop(session);
        host.delete_session(&id).await.unwrap();
        assert!(found().await.is_empty(), "{how}");
        assert!(host.list_sessions().unwrap().is_empty(), "{how}");
        assert!(host.summary(&id).is_err(), "{how}");
        assert!(host.inner.store.load_state(&id).unwrap().is_none(), "{how}");
        for _ in 0..200 {
            if host.inner.store.events_after(&id, 0, 1).unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(host.inner.store.events_after(&id, 0, 1).unwrap().is_empty());
        let again = host.delete_session(&id).await.unwrap_err();
        assert_eq!(again.code, UiErrorCode::SessionNotFound, "{how}");
    }
}

/// A key somebody configured is hidden however short it is, and also where a tool writes it as a name.
#[tokio::test]
async fn a_configured_secret_is_not_stored_as_a_short_value_or_as_a_name() {
    const SHORT: &str = "q7z4m2";
    const NAME: &str = "made-up-value-0123456789";
    let model = ScriptModel::new(vec![
        response(
            None,
            vec![call("c1", "read", json!({"path": "a.txt", NAME: SHORT}))],
        ),
        response(Some("done"), vec![]),
    ]);
    let tool = FixedTool::new(
        "read",
        true,
        r#"{"made-up-value-0123456789": "found", "[redacted]": "kept", "other": "q7z4m2"}"#,
    );
    let tools: Vec<Arc<dyn ToolBackend>> = vec![tool];
    let mut factory = FnSessionFactory::new(move |_| {
        Ok(TurnAgent {
            model: model.clone(),
            tools: tools.clone(),
            config: RunnerConfig::default(),
            system_prompt: None,
            host: None,
        })
    });
    factory.secrets = Arc::new(|| vec![SHORT.into(), NAME.into()]);
    let (host, _jobs) = host_with(Arc::new(factory));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let events = collect(session.prompt(text("hi")).await.unwrap()).await;
    let stored = host.store().events_after(session.id(), 0, 1000).unwrap();
    // the history is not part of the state's own JSON
    let state = host.store().load_state(session.id()).unwrap().unwrap();
    let history = json!(state.history.iter().map(|m| &**m).collect::<Vec<_>>());
    assert!(history.to_string().contains("a.txt"), "{history}");
    for held in [json!(events), json!(stored), json!(state), history] {
        let held = held.to_string();
        assert!(!held.contains(SHORT) && !held.contains(NAME), "{held}");
    }
}

fn secret_factory(
    model: Arc<ScriptModel>,
    system: &'static str,
    logger: Option<ish_storage::SqliteWalLogger>,
) -> FnSessionFactory {
    let mut factory = FnSessionFactory::new(move |_| {
        Ok(TurnAgent {
            model: model.clone(),
            tools: Vec::new(),
            config: RunnerConfig {
                wal_logger: logger.clone(),
                ..RunnerConfig::default()
            },
            system_prompt: Some(system.into()),
            host: None,
        })
    });
    factory.secrets = Arc::new(|| vec!["q7z4m2-held".into()]);
    factory
}

/// What is stored of a turn holds no secret, whichever way it came in; the model is told its system prompt as
/// it is, on every turn.
#[tokio::test(flavor = "multi_thread")]
async fn no_way_into_a_session_stores_a_given_secret() {
    const SECRET: &str = "q7z4m2-held";
    let model = ScriptModel::new(vec![
        response(Some("a"), vec![]),
        response(Some("b"), vec![]),
    ]);
    let logger = ish_storage::SqliteWalLogger::in_memory().unwrap();
    let factory = secret_factory(
        model.clone(),
        "The key is q7z4m2-held.",
        Some(logger.clone()),
    );
    let (host, _jobs) = host_with(Arc::new(factory));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let link = ContentPart::ResourceLink {
        uri: format!("file:///{SECRET}"),
        name: SECRET.into(),
        mime_type: None,
        description: Some(format!("holds {SECRET}")),
    };
    let mut events = collect(session.prompt(vec![link]).await.unwrap()).await;
    events.extend(collect(session.prompt(text(SECRET)).await.unwrap()).await);
    // every way that holds it, so that one run names all
    let mut held = Vec::new();
    let mut look = |way: &'static str, shown: String| {
        if shown.contains(SECRET) {
            held.push(way);
        }
    };
    look("refusal", session.set_mode(SECRET).unwrap_err().message);
    let stored = host.store().events_after(session.id(), 0, 1000).unwrap();
    let state = host.store().load_state(session.id()).unwrap().unwrap();
    // the history is not part of the state's own JSON
    let history = json!(state.history.iter().map(|m| &**m).collect::<Vec<_>>()).to_string();
    let state = json!(state);
    look("events", json!(events).to_string());
    look("stored events", json!(stored).to_string());
    assert!(history.contains("The key is "), "{history}");
    look("history", history);
    look("title", state["title"].to_string());
    look("state", state.to_string());
    logger.flush().unwrap();
    let traces = logger.list_traces(10).unwrap();
    assert_eq!(traces.len(), 2, "{traces:?}");
    look("traces", format!("{traces:?}"));
    assert!(held.is_empty(), "held by: {held:?}");
    let seen = model.seen.lock();
    assert_eq!(seen.len(), 2);
    for request in seen.iter() {
        assert!(
            request.history.contains("The key is q7z4m2-held."),
            "{}",
            request.history
        );
        assert_eq!(request.history.matches("The key is").count(), 1);
    }
}

/// A factory's reading of a model option whose every turn calls Anthropic.
fn anthropic() -> super::ModelReader {
    Arc::new(|model| Ok(("anthropic".into(), model.to_string())))
}

#[tokio::test]
async fn the_effort_values_follow_the_model_the_session_calls() {
    let models = vec![json!("claude-opus-4-8"), json!("claude-haiku-4-5")];
    let mut factory = super::FnSessionFactory::new(|_| panic!("no turn runs"));
    factory.options = vec![
        ConfigOption::model("The model.", "claude-opus-4-8", models),
        ConfigOption::effort("default"),
    ];
    factory.model_reader = Some(anthropic());
    let (host, _) = host_with(Arc::new(factory));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let efforts = || {
        let effort = session.config().into_iter().find(|o| o.key == "effort");
        json!(effort.unwrap().allowed_values)
    };
    let all = json!(["default", "none", "low", "medium", "high", "xhigh", "max"]);
    assert_eq!(efforts(), all);
    session
        .set_config("model", json!("claude-haiku-4-5"))
        .unwrap();
    assert_eq!(
        efforts(),
        json!(["default", "none", "low", "medium", "high"])
    );
    let refused = session.set_config("effort", json!("max")).unwrap_err();
    assert_eq!(refused.code, UiErrorCode::InvalidOptionValue);
}

#[tokio::test]
async fn an_effort_the_new_model_does_not_take_is_reset_with_the_model() {
    let models = vec![json!("claude-opus-4-8"), json!("claude-haiku-4-5")];
    let mut factory = super::FnSessionFactory::new(|_| panic!("no turn runs"));
    factory.options = vec![
        ConfigOption::model("The model.", "claude-opus-4-8", models),
        ConfigOption::effort("default"),
    ];
    factory.model_reader = Some(anthropic());
    let (host, _) = host_with(Arc::new(factory));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.set_config("effort", json!("max")).unwrap();
    session
        .set_config("model", json!("claude-haiku-4-5"))
        .unwrap();
    let config = session.config();
    assert_eq!(config[1].value, json!("default"));
    assert!(!config[1].allowed_values.contains(&json!("max")));
    assert!(!session.state.lock().config_set.contains("effort"));
    let events = host.stored_events(session.id(), 0).unwrap();
    let changed: Vec<_> = events
        .iter()
        .filter(|event| event.kind == kind::CONFIG_CHANGED)
        .collect();
    let [_, model] = changed[..] else {
        panic!("the effort and the model: {changed:?}")
    };
    assert_eq!(model.payload["key"], "model");
    assert_eq!(model.payload["options"][1]["value"], "default");
}

/// A load under a definition with another model resets the chosen effort that model does not take, and says so;
/// an effort the definition has under another name of one the model takes stays.
#[tokio::test]
async fn a_load_with_another_model_resets_the_effort_it_does_not_take() {
    let factory = |model: &str, effort: &str| {
        let mut factory = super::FnSessionFactory::new(|_| panic!("no turn runs"));
        factory.options = vec![
            ConfigOption::model("The model.", model, Vec::new()),
            ConfigOption::effort(effort),
        ];
        factory.model_reader = Some(anthropic());
        Arc::new(factory)
    };
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = |factory| {
        SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory,
            jobs: ProcessJobs::new(),
        })
    };
    let opus = host(factory("claude-opus-4-8", "off"));
    let session = opus.start_session(SessionOptions::default()).await.unwrap();
    assert_eq!(session.config()[1].value, json!("off"));
    session.set_config("effort", json!("max")).unwrap();
    let id = session.id().to_string();
    session.close().await;
    let haiku = host(factory("claude-haiku-4-5", "default"));
    let session = haiku.load_session(&id, None).await.unwrap().session;
    assert_eq!(session.config()[0].value, json!("claude-haiku-4-5"));
    assert_eq!(session.config()[1].value, json!("default"));
    let events = haiku.stored_events(&id, 0).unwrap();
    let last = events
        .iter()
        .rfind(|event| event.kind == kind::CONFIG_CHANGED)
        .unwrap();
    assert_eq!(last.payload["key"], "effort");
    assert_eq!(last.payload["value"], "default");
}

#[tokio::test]
async fn an_empty_model_is_not_kept_under_a_definition_that_names_one() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = |model: &str| {
        let mut factory = super::FnSessionFactory::new(|_| panic!("no turn runs"));
        factory.options = vec![ConfigOption::model("The model.", model, Vec::new())];
        SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: Arc::new(factory),
            jobs: ProcessJobs::new(),
        })
    };
    // (held: a host closes its sessions when the last handle of it goes)
    let unnamed = host("");
    let session = unnamed
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    // the value the option has is one it takes
    session.set_config("model", json!("")).unwrap();
    let id = session.id().to_string();
    session.close().await;
    let named = host("m");
    let loaded = named.load_session(&id, None).await.unwrap().session;
    assert_eq!(loaded.config()[0].value, json!("m"));
}

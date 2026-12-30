//! Loop-level acceptance cases for the 0.2.1 engine items, run against scripted
//! stub models that record every request.

use crate::barrier::ArtifactBarrierConfig;
use crate::types::{ChatMessage, ModelResponse, StopReason, ToolCall};
use crate::{CoreRunner, ModelBackend, RunnerConfig, ToolBackend};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// `Some(text)` for a message with text, else `None`.
pub(crate) trait TextOpt {
    fn text_opt(&self) -> Option<String>;
}

impl TextOpt for ChatMessage {
    fn text_opt(&self) -> Option<String> {
        Some(self.text()).filter(|t| !t.is_empty())
    }
}

type RequestHook = Box<dyn Fn(usize) + Send + Sync>;
type Script = dyn Fn(usize, &[ChatMessage]) -> ModelResponse + Send + Sync;

/// A model that answers from a function of (request number, history) and
/// records every request exactly as the loop sent it.
struct Scripted {
    script: Box<Script>,
    requests: Mutex<Vec<(Vec<ChatMessage>, Vec<Value>)>>,
    on_request: Mutex<Option<RequestHook>>,
}

impl Scripted {
    fn new(
        script: impl Fn(usize, &[ChatMessage]) -> ModelResponse + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            script: Box::new(script),
            requests: Mutex::new(Vec::new()),
            on_request: Mutex::new(None),
        })
    }
    fn count(&self) -> usize {
        self.requests.lock().len()
    }
}

#[async_trait]
impl ModelBackend for Scripted {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }
    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        let n = {
            let mut requests = self.requests.lock();
            requests.push((history.to_vec(), tools.to_vec()));
            requests.len() - 1
        };
        if let Some(hook) = self.on_request.lock().as_ref() {
            hook(n);
        }
        // A provider refuses a history whose tool calls and results do not pair up.
        crate::history_shape::check_tool_pairing(history)
            .map_err(|error| format!("400 invalid_request_error: {error}"))?;
        Ok((self.script)(n, history))
    }
}

fn reply(content: Option<&str>, calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_string),
        tool_calls: calls,
        prompt_tokens: 10,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 15,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: Some(0.0),
        cost_rate_provenance: None,
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

/// A tool that records when each call starts and ends and can mutate state.
struct Probe {
    name: &'static str,
    read_only: bool,
    parallel: bool,
    mutates: bool,
    log: Arc<Mutex<Vec<String>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    delay_ms: u64,
    value: Arc<Mutex<String>>,
}

impl Probe {
    /// Declared as ish's own tools are: only what reads is safe beside other calls.
    fn new(name: &'static str, read_only: bool, mutates: bool) -> Self {
        Self {
            name,
            read_only,
            parallel: read_only,
            mutates,
            log: Arc::new(Mutex::new(Vec::new())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
            delay_ms: 20,
            value: Arc::new(Mutex::new("v0".into())),
        }
    }
    fn sharing(&self, name: &'static str, read_only: bool, mutates: bool) -> Self {
        Self {
            name,
            read_only,
            parallel: read_only,
            mutates,
            log: self.log.clone(),
            in_flight: self.in_flight.clone(),
            max_in_flight: self.max_in_flight.clone(),
            delay_ms: self.delay_ms,
            value: self.value.clone(),
        }
    }
}

#[async_trait]
impl ToolBackend for Probe {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "probe"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "command": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": []
        }))
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn parallel_safe(&self) -> bool {
        self.parallel
    }
    fn mutates(&self) -> bool {
        self.mutates
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let label = format!(
            "{}:{}",
            self.name,
            arguments
                .get("path")
                .or_else(|| arguments.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("")
        );
        self.log.lock().push(format!("start {label}"));
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        let out = if self.mutates {
            let content = arguments
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("edited")
                .to_string();
            *self.value.lock() = content.clone();
            format!("wrote {content}")
        } else {
            format!("saw {}", self.value.lock())
        };
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.log.lock().push(format!("end {label}"));
        Ok(out)
    }
}

fn runner(
    model: Arc<Scripted>,
    tools: Vec<Arc<dyn ToolBackend>>,
    max_turns: usize,
    config: RunnerConfig,
) -> CoreRunner {
    CoreRunner::with_config(
        model,
        tools,
        max_turns,
        ArtifactBarrierConfig::default(),
        config,
    )
}

// ---------------------------------------------------------------- Replies

#[tokio::test]
async fn five_malformed_calls_are_each_answered_and_the_sixth_runs() {
    let tool = Arc::new(Probe::new("read", true, false));
    let log = tool.log.clone();
    let model = Scripted::new(|n, _| match n {
        0..=4 => reply(
            None,
            vec![call(&format!("c{n}"), "read", json!("{not json"))],
        ),
        5 => reply(None, vec![call("c5", "read", json!({"path": "a.txt"}))]),
        _ => reply(Some("done"), vec![]),
    });
    let result = runner(model.clone(), vec![tool], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "done");
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    let errors = result
        .history
        .iter()
        .filter(|m| m.role == "tool" && m.text().contains("not valid JSON"))
        .count();
    assert_eq!(errors, 5, "each malformed call is answered");
    assert_eq!(
        log.lock().iter().filter(|l| l.starts_with("start")).count(),
        1
    );
}

#[tokio::test]
async fn unknown_tool_and_bad_arguments_are_answered_and_the_run_continues() {
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(|n, _| match n {
        0 => reply(None, vec![call("u", "no_such_tool", json!({}))]),
        1 => reply(None, vec![call("b", "read", json!({"path": 5}))]),
        _ => reply(Some("fine"), vec![]),
    });
    let result = runner(model, vec![tool], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "fine");
    let tools: Vec<String> = result
        .history
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| m.text())
        .collect();
    assert_eq!(tools.len(), 2);
    assert!(
        tools[0].contains("no_such_tool") && tools[0].contains("read"),
        "{}",
        tools[0]
    );
    // the answer to wrong arguments has every parameter, not only the wrong one
    for parameter in ["path", "command", "content"] {
        assert!(tools[1].contains(parameter), "{parameter}: {}", tools[1]);
    }
}

/// Every tool of the coding preset and of its read-only form, not of a stand-in: a wrong name, broken JSON and wrong
/// arguments are each answered with what is wrong, and the call that follows runs.
#[tokio::test]
async fn a_wrong_call_of_each_coding_tool_is_answered_and_the_right_one_runs() {
    let valid = |tool: &str| match tool {
        "bash" => json!({"command": "echo needle"}),
        "read" => json!({"path": "a.txt"}),
        "write" => json!({"path": "new.txt", "content": "needle"}),
        "edit" => json!({"path": "a.txt", "old_string": "needle", "new_string": "needle two"}),
        "grep" => json!({"pattern": "needle"}),
        "glob" => json!({"pattern": "*.txt"}),
        other => panic!("give {other} arguments here"),
    };
    let mut seen = Vec::new();
    for read_only_mode in [false, true] {
        let selection = ish_caps::coding_tools::ToolSelection {
            read_only_mode,
            grep: read_only_mode,
            glob: read_only_mode,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let sandbox = ish_caps::LocalSandbox::new(dir.path().to_str().unwrap());
        let tools = sandbox.coding_tools(&selection).tools;
        for name in tools.iter().map(|tool| tool.name().to_string()) {
            std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
            let (tool, arguments) = (name.clone(), valid(&name));
            let model = Scripted::new(move |n, _| {
                let calls = [
                    call("name", &format!("{tool}_file_now"), arguments.clone()),
                    call("json", &tool, json!("{not json")),
                    call("arguments", &tool, json!({})),
                    call("right", &tool, arguments.clone()),
                ];
                match calls.get(n) {
                    Some(call) => reply(None, vec![call.clone()]),
                    None => reply(Some("done"), vec![]),
                }
            });
            let result = runner(model, tools.clone(), 20, RunnerConfig::default())
                .run("t".into(), None, "go".into())
                .await
                .unwrap();
            assert_eq!(result.content, "done", "{name}");
            let answer = |id: &str| -> String {
                let of = |m: &&ChatMessage| m.tool_call_id.as_deref() == Some(id);
                result.history.iter().find(of).unwrap().text()
            };
            let unknown = answer("name");
            assert!(unknown.contains(&format!("{name}_file_now")), "{unknown}");
            assert!(unknown.contains(&name), "names what there is: {unknown}");
            assert!(answer("json").contains("not valid JSON"), "{name}");
            let member = valid(&name).as_object().unwrap().keys().next().cloned();
            let missing = answer("arguments");
            assert!(missing.contains(&member.unwrap()), "{name}: {missing}");
            let right = answer("right");
            let ran = match name.as_str() {
                "write" => dir.path().join("new.txt").exists(),
                "edit" => {
                    std::fs::read_to_string(dir.path().join("a.txt")).unwrap() == "needle two\n"
                }
                "glob" => right.contains("a.txt"),
                _ => right.contains("needle"),
            };
            assert!(ran, "{name}: {right}");
            seen.push(name);
        }
    }
    let expected = ["bash", "read", "edit", "write", "read", "grep", "glob"];
    seen.sort();
    let mut expected = expected.map(String::from);
    expected.sort();
    assert_eq!(seen, expected);
}

/// A ceiling below what a compaction has to keep: the run goes on to its end, is told once, and
/// does not compact again right after.
#[tokio::test]
async fn a_run_whose_ceiling_cannot_be_reached_warns_once_and_runs_to_its_end() {
    let tool = Arc::new(Probe::new("read", true, false));
    *tool.value.lock() = "z".repeat(40_000);
    // a summary that alone is above the ceiling: no compaction can get below it
    let calls = AtomicUsize::new(0);
    let model = Scripted::new(move |_, history| {
        let asked = |m: &ChatMessage| m.text() == "go" || m.text().starts_with("[Summary");
        if history
            .last()
            .is_some_and(|m| m.role == "user" && !asked(m))
        {
            return reply(Some(&"s ".repeat(30_000)), vec![]);
        }
        let next = calls.fetch_add(1, Ordering::SeqCst);
        match next {
            4 => reply(Some("done"), vec![]),
            _ => {
                let id = format!("c{next}");
                reply(None, vec![call(&id, "read", json!({"path": id}))])
            }
        }
    });
    let config = RunnerConfig {
        context_window_tokens: Some(131_072),
        compaction_ceiling: Some(8_000),
        ..RunnerConfig::default()
    };
    let mut kinds = Vec::new();
    let result = {
        let mut on_event = |event: crate::types::StreamEvent| kinds.push(event.event_type);
        runner(model, vec![tool], 20, config)
            .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap()
    };
    assert_eq!(result.content, "done", "{kinds:?}");
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    let warned = |code: &str| result.warnings.iter().filter(|w| w.code == code).count();
    assert_eq!(warned("ceiling_unattainable"), 1, "{:?}", result.warnings);
    let compactions = kinds.iter().filter(|kind| *kind == "compaction").count();
    assert_eq!(compactions, 1, "{kinds:?}");
}

/// A 1M window leaves its own trigger far away: the run compacts at the fixed ceiling, and no
/// request reaches it. The same run without a ceiling never compacts.
#[tokio::test]
async fn a_run_compacts_at_the_fixed_ceiling() {
    const CEILING: u64 = 40_000;
    const CALLS: usize = 40;
    for ceiling in [Some(CEILING), None] {
        let tool = Arc::new(Probe::new("read", true, false));
        *tool.value.lock() = "z".repeat(8_000);
        // the size of every request that is not for a summary, at four bytes a token
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let calls = AtomicUsize::new(0);
        let seen = sizes.clone();
        let model = Scripted::new(move |_, history| {
            let tokens = history.iter().map(|m| m.text().len() as u64).sum::<u64>() / 4;
            let asked = |m: &ChatMessage| m.text() == "go" || m.text().starts_with("[Summary");
            let summary = history
                .last()
                .is_some_and(|m| m.role == "user" && !asked(m));
            let mut response = if summary {
                reply(Some("what was read so far"), vec![])
            } else {
                seen.lock().push(tokens);
                match calls.fetch_add(1, Ordering::SeqCst) {
                    CALLS => reply(Some("done"), vec![]),
                    next => {
                        let id = format!("c{next}");
                        reply(None, vec![call(&id, "read", json!({"path": id}))])
                    }
                }
            };
            response.prompt_tokens = tokens;
            response
        });
        let config = RunnerConfig {
            context_window_tokens: Some(1_048_576),
            compaction_ceiling: ceiling.map(|k| k as usize),
            ..RunnerConfig::default()
        };
        let mut compactions = 0;
        let result = {
            let mut on_event = |event: crate::types::StreamEvent| {
                compactions += usize::from(event.event_type == "compaction");
            };
            runner(model, vec![tool], CALLS + 5, config)
                .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
                .await
                .unwrap()
        };
        assert_eq!(result.content, "done");
        assert_eq!(result.stop_reason, StopReason::EndTurn);
        let largest = sizes.lock().iter().copied().max().unwrap_or(0);
        if ceiling.is_none() {
            assert_eq!(compactions, 0, "the window alone is not reached");
            assert!(largest > CEILING, "{largest}: the run outgrows the ceiling");
            continue;
        }
        assert!(compactions >= 1, "the run compacts at the ceiling");
        assert!(
            largest < CEILING,
            "{largest}: a request reached the ceiling"
        );
        assert!(largest > CEILING / 2, "{largest}: it compacted early");
        let dropped = result
            .warnings
            .iter()
            .any(|w| w.code == "ceiling_unattainable");
        assert!(!dropped, "{:?}", result.warnings);
    }
}

/// On a window large enough, a compaction keeps 20,000 tokens of recent history and no more.
#[tokio::test]
async fn a_compaction_on_a_large_window_keeps_at_most_20_000_recent_tokens() {
    const CALLS: usize = 70;
    let tool = Arc::new(Probe::new("read", true, false));
    *tool.value.lock() = "z".repeat(8_000);
    // the tokens of the tool results in the first request after a summary, as ish counts them: the newest was
    // in no request yet, so no provider figure covers it and it counts a token a byte; the others were
    // reported, at four bytes a token
    let kept = Arc::new(Mutex::new(None));
    let calls = AtomicUsize::new(0);
    let summarised = std::sync::atomic::AtomicBool::new(false);
    let seen = kept.clone();
    let model = Scripted::new(move |_, history| {
        let size = |m: &ChatMessage| m.text().len() as u64;
        let asked = |m: &ChatMessage| m.text() == "go" || m.text().starts_with("[Summary");
        let summary = history
            .last()
            .is_some_and(|m| m.role == "user" && !asked(m));
        let mut response = if summary {
            summarised.store(true, Ordering::SeqCst);
            reply(Some("what was read so far"), vec![])
        } else {
            if summarised.load(Ordering::SeqCst) {
                let mut results = history.iter().filter(|m| m.role == "tool").map(size);
                seen.lock().get_or_insert_with(|| {
                    let newest = results.next_back().unwrap_or(0);
                    newest + results.sum::<u64>() / 4
                });
            }
            match calls.fetch_add(1, Ordering::SeqCst) {
                CALLS => reply(Some("done"), vec![]),
                next => {
                    let id = format!("c{next}");
                    reply(None, vec![call(&id, "read", json!({"path": id}))])
                }
            }
        };
        response.prompt_tokens = history.iter().map(size).sum::<u64>() / 4;
        response
    });
    let config = RunnerConfig {
        context_window_tokens: Some(131_072),
        ..RunnerConfig::default()
    };
    let result = runner(model, vec![tool], CALLS + 5, config)
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "done");
    let kept = kept
        .lock()
        .expect("70 results of 2,000 tokens outgrow a 128k window");
    // a 32k window keeps about 13,000; here the limit of 20,000 decides
    // six results of 8,000 bytes: a seventh would pass the limit of 20,000, and a 32k window keeps fewer
    assert!(kept > 18_000 && kept <= 20_000, "{kept} tokens kept");
}

#[tokio::test]
async fn argument_aliases_from_the_model_are_accepted() {
    let tool = Arc::new(Probe::new("read", true, false));
    let log = tool.log.clone();
    let model = Scripted::new(|n, _| match n {
        0 => reply(None, vec![call("a", "read", json!({"file_path": "x.txt"}))]),
        _ => reply(Some("ok"), vec![]),
    });
    let result = runner(model, vec![tool], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "ok");
    assert_eq!(log.lock()[0], "start read:x.txt");
}

#[tokio::test]
async fn empty_reply_asks_once_then_ends_with_empty_final() {
    let model = Scripted::new(|n, _| match n {
        0 => reply(None, vec![]),
        _ => reply(Some(""), vec![]),
    });
    let result = runner(model.clone(), vec![], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::EmptyFinal);
    assert_eq!(model.count(), 2);
    for message in &result.history {
        if message.role == "assistant" {
            assert!(
                message.text_opt().is_some_and(|text| !text.is_empty()),
                "no empty assistant text is ever recorded"
            );
        }
    }
}

#[tokio::test]
async fn empty_then_answer_finishes_normally() {
    let model = Scripted::new(|n, _| match n {
        0 => reply(None, vec![]),
        _ => reply(Some("the answer"), vec![]),
    });
    let result = runner(model, vec![], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "the answer");
    assert_eq!(result.stop_reason, StopReason::EndTurn);
}

// ---------------------------------------------------------------- Turn cap

#[tokio::test]
async fn the_last_allowed_turn_asks_for_a_summary_and_runs_no_tool() {
    let tool = Arc::new(Probe::new("read", true, false));
    let log = tool.log.clone();
    let model = Scripted::new(|n, history| {
        let told = history.iter().any(|m| {
            m.text_opt()
                .is_some_and(|c| c.contains(crate::replies::TURN_CAP_PROMPT))
        });
        if told {
            reply(
                Some("summary of the work"),
                vec![call(&format!("z{n}"), "read", json!({"path": "p"}))],
            )
        } else {
            reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "read",
                    json!({"path": format!("p{n}")}),
                )],
            )
        }
    });
    let result = runner(model.clone(), vec![tool], 3, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::MaxTurns);
    assert_eq!(result.content, "summary of the work");
    assert_eq!(model.count(), 3);
    assert_eq!(
        log.lock().iter().filter(|l| l.starts_with("start")).count(),
        2
    );
}

#[tokio::test]
async fn coding_preset_has_no_turn_cap_and_a_sixty_turn_run_completes() {
    let tool = Arc::new(Probe::new("read", true, false));
    let config = RunnerConfig::from_json(r#"{"preset":"coding"}"#);
    assert_eq!(config.max_turns, usize::MAX);
    let model = Scripted::new(|n, _| {
        if n < 60 {
            reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "read",
                    json!({"path": format!("f{n}")}),
                )],
            )
        } else {
            reply(Some("finished"), vec![])
        }
    });
    let result = runner(model.clone(), vec![tool], config.max_turns, config)
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert_eq!(result.tool_calls_count, 60);
    assert_eq!(model.count(), 61);
}

#[tokio::test]
async fn a_caller_cap_of_thirty_stops_at_thirty_with_max_turns() {
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(|n, _| {
        reply(
            None,
            vec![call(
                &format!("c{n}"),
                "read",
                json!({"path": format!("f{n}")}),
            )],
        )
    });
    let result = runner(model.clone(), vec![tool], 30, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::MaxTurns);
    assert_eq!(model.count(), 30);
}

#[tokio::test]
async fn cancel_at_turn_forty_ends_with_cancelled_as_a_result() {
    let tool = Arc::new(Probe::new("read", true, false));
    let token = CancellationToken::new();
    let model = Scripted::new(|n, _| {
        reply(
            None,
            vec![call(
                &format!("c{n}"),
                "read",
                json!({"path": format!("f{n}")}),
            )],
        )
    });
    let cancel = token.clone();
    *model.on_request.lock() = Some(Box::new(move |n| {
        if n == 39 {
            cancel.cancel();
        }
    }));
    let runner = runner(
        model.clone(),
        vec![tool],
        usize::MAX,
        RunnerConfig::default(),
    );
    let run = runner.run_with_source_data_parented_cancellable(
        "t".into(),
        None,
        "go".into(),
        Default::default(),
        Some(token),
        None,
        None,
    );
    // Without a turn limit a run that ignored its token would never end.
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .expect("the cancelled run ends")
        .expect("cancel is a result");
    assert_eq!(result.stop_reason, StopReason::Cancelled);
}

/// Cancels the run when called and never returns, so the run is cancelled while it is in flight.
struct CancelsWhileRunning(CancellationToken);

#[async_trait]
impl ToolBackend for CancelsWhileRunning {
    fn name(&self) -> &str {
        "hang"
    }
    fn description(&self) -> &str {
        "cancels the run and never returns"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.0.cancel();
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn a_session_id_run_cancelled_in_a_tool_stores_a_history_the_next_run_sends() {
    let token = CancellationToken::new();
    let model = Scripted::new(|n, _| match n {
        0 => reply(None, vec![call("c0", "hang", json!({}))]),
        _ => reply(Some("done"), Vec::new()),
    });
    let config = RunnerConfig {
        wal_logger: Some(crate::SqliteWalLogger::in_memory().unwrap()),
        ..RunnerConfig::default()
    };
    let core = runner(
        model.clone(),
        vec![Arc::new(CancelsWhileRunning(token.clone()))],
        10,
        config,
    );
    let run = core.run_with_session_history_cancellable(
        "t1".into(),
        None,
        "go".into(),
        None,
        Some("s1".into()),
        Some(token),
    );
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .expect("the cancelled run ends")
        .expect("cancel is a result");
    assert_eq!(cancelled.stop_reason, StopReason::Cancelled);
    crate::history_shape::check_tool_pairing(&cancelled.history).unwrap();
    // The stored rows are loaded into the next run's first request; the model refuses a call
    // without its result, as every provider does.
    let next = core
        .run_with_session_history_cancellable(
            "t2".into(),
            None,
            "again".into(),
            None,
            Some("s1".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(next.content, "done");
    let sent = &model.requests.lock()[1].0;
    assert!(sent.iter().any(|message| {
        message.tool_call_id.as_deref() == Some("c0")
            && message.text() == crate::history_shape::UNFINISHED_CALL_RESULT
    }));
}

#[tokio::test]
async fn a_history_with_a_call_without_its_result_is_refused_before_any_request() {
    let model = Scripted::new(|_, _| reply(Some("never"), Vec::new()));
    let broken = vec![
        ChatMessage::user("go"),
        ChatMessage {
            role: "assistant".into(),
            content: Vec::new(),
            name: None,
            tool_calls: Some(vec![call("c9", "read", json!({}))]),
            tool_call_id: None,
        },
    ];
    let typed = runner(model.clone(), vec![], 5, RunnerConfig::default())
        .run_with_history_events_typed(
            "t".into(),
            None,
            "next".into(),
            Some(broken),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    let (code, details) = typed.abi_error_details();
    assert_eq!(code, Some("invalid_argument"));
    assert_eq!(details["kind"], "invalid_history");
    let error = typed.to_string();
    assert!(error.contains("InvalidHistoryError"), "{error}");
    assert!(error.contains("'c9'"), "{error}");
    assert_eq!(model.count(), 0);
}

// ---------------------------------------------------------------- Stuck guard and finish gate

#[tokio::test]
async fn stuck_guard_nudges_once_per_repeated_call_and_never_ends_the_run() {
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(|n, _| match n {
        0..=5 => reply(
            None,
            vec![call(&format!("c{n}"), "read", json!({"path": "same"}))],
        ),
        6..=8 => reply(
            None,
            vec![call(&format!("d{n}"), "read", json!({"path": "other"}))],
        ),
        _ => reply(Some("done"), vec![]),
    });
    let result = runner(model, vec![tool], 30, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "done");
    let nudged: Vec<usize> = result
        .history
        .iter()
        .filter(|m| m.role == "tool")
        .enumerate()
        .filter(|(_, m)| m.text().contains(&crate::stuck::stuck_nudge(3)))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        nudged,
        vec![2, 8],
        "one nudge for each repeated call, in the tool result"
    );
}

/// A `$` that is no handle keeps no call from running beside another.
#[tokio::test]
async fn a_dollar_in_an_argument_does_not_stop_calls_running_together() {
    let tool = Arc::new(Probe::new("read", true, false));
    let most = tool.max_in_flight.clone();
    let model = Scripted::new(|n, _| match n {
        0 => reply(
            None,
            vec![
                call("a", "read", json!({"path": "one$"})),
                call("b", "read", json!({"path": "cost [SECRET:x] $5"})),
            ],
        ),
        _ => reply(Some("done"), vec![]),
    });
    runner(model, vec![tool], 5, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(most.load(Ordering::SeqCst), 2);
}

/// A call of the archive reader in a run without archives is told and answered as that of any unknown tool.
#[tokio::test]
async fn the_archive_reader_without_archives_is_an_unknown_tool() {
    let name = crate::context_archive::CONTEXT_ARCHIVE_TOOL_NAME;
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(move |n, _| match n {
        0 => reply(None, vec![call("a", name, json!({"archive_id": "none"}))]),
        _ => reply(Some("done"), vec![]),
    });
    let mut kinds = Vec::new();
    let mut seen = |event: crate::types::StreamEvent| kinds.push(event.event_type);
    let result = runner(model, vec![tool], 5, RunnerConfig::default())
        .run_with_history_streaming("t".into(), None, "go".into(), None, &mut seen)
        .await
        .unwrap();
    let answer = result
        .history
        .iter()
        .find(|m| m.role == "tool")
        .unwrap()
        .text();
    assert!(answer.contains("read"), "names what there is: {answer}");
    for kind in ["tool_start", "tool_end"] {
        assert!(kinds.iter().any(|k| k == kind), "{kind}: {kinds:?}");
    }
}

/// The nudge comes for a repeated command whose output is over a cap, the tool's (which stores it under a new name
/// each time) or the run's.
#[tokio::test]
async fn a_repeated_call_with_a_long_output_gets_the_nudge() {
    for max_tool_result_chars in [0, 500] {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = ish_caps::LocalSandbox::new(dir.path().to_str().unwrap())
            .with_output_dir(dir.path().join("outputs"));
        let tools = sandbox.coding_tools(&Default::default()).tools;
        let model = Scripted::new(|n, _| match n {
            0..=2 => reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "bash",
                    json!({"command": "seq 1 5000"}),
                )],
            ),
            _ => reply(Some("done"), vec![]),
        });
        let config = RunnerConfig {
            max_tool_result_chars,
            ..RunnerConfig::default()
        };
        let result = runner(model, tools, 30, config)
            .run("t".into(), None, "go".into())
            .await
            .unwrap();
        let nudge = crate::stuck::stuck_nudge(3);
        let answers = result.history.iter().filter(|m| m.role == "tool");
        let nudged: Vec<bool> = answers.map(|m| m.text().contains(&nudge)).collect();
        assert_eq!(nudged, [false, false, true], "{max_tool_result_chars}");
    }
}

/// The tool results (or, for calls written as text, the user messages) of a run whose model sends
/// `calls` on each of its first four turns, with the guard's setting.
async fn answers_to_repeated(
    calls: impl Fn(usize) -> Vec<ToolCall> + Send + Sync + 'static,
    enable_circuit_breaker: bool,
) -> Vec<String> {
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(move |n, _| match n {
        0..=3 => reply(None, calls(n)),
        _ => reply(Some("done"), vec![]),
    });
    let config = RunnerConfig {
        enable_circuit_breaker,
        ..RunnerConfig::default()
    };
    let result = runner(model, vec![tool], 30, config)
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.content, "done");
    let tools = result.history.iter().filter(|m| m.role == "tool");
    tools.map(|m| m.text()).collect()
}

#[tokio::test]
async fn a_repeated_rejected_call_gets_the_nudge_like_one_that_ran() {
    let nudge = crate::stuck::stuck_nudge(3);
    for (name, arguments) in [
        ("read", json!("{not json")),
        ("no_such_tool", json!({})),
        ("read", json!({"path": 5})),
    ] {
        let sent = arguments.clone();
        let one = move |n: usize| vec![call(&format!("c{n}"), name, sent.clone())];
        let answers = answers_to_repeated(one.clone(), true).await;
        let nudged: Vec<bool> = answers.iter().map(|a| a.contains(&nudge)).collect();
        assert_eq!(nudged, [false, false, true, false], "{name} {arguments}");
        assert!(answers[2].starts_with(&answers[0]), "{}", answers[2]);
        // The guard's switch covers these calls too.
        let answers = answers_to_repeated(one, false).await;
        assert!(answers.iter().all(|a| !a.contains(&nudge)));
    }
}

#[tokio::test]
async fn a_rejected_call_repeated_within_one_reply_gets_the_nudge() {
    let three = |n: usize| {
        (0..3)
            .map(|i| call(&format!("c{n}_{i}"), "no_such_tool", json!({})))
            .collect()
    };
    let answers = answers_to_repeated(three, true).await;
    let nudge = crate::stuck::stuck_nudge(3);
    let nudged = answers.iter().filter(|a| a.contains(&nudge)).count();
    assert_eq!((answers.len(), nudged), (12, 1));
    assert!(answers[2].contains(&nudge));
}

#[tokio::test]
async fn the_same_call_with_a_different_result_each_time_gets_no_nudge() {
    let tool = Arc::new(Probe::new("edit", false, true));
    let model = Scripted::new(|n, _| {
        if n < 6 {
            reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "edit",
                    json!({"path": "f", "content": format!("v{n}")}),
                )],
            )
        } else {
            reply(Some("done"), vec![])
        }
    });
    let result = runner(model, vec![tool], 30, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert!(!result
        .history
        .iter()
        .any(|m| m.text().contains(&crate::stuck::stuck_nudge(3))));
}

#[tokio::test]
async fn finish_gate_is_off_by_default_and_asks_exactly_once_when_on() {
    let script = |n: usize, _: &[ChatMessage]| reply(Some(&format!("answer {n}")), vec![]);
    let off = Scripted::new(script);
    runner(off.clone(), vec![], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(off.count(), 1);

    let on = Scripted::new(script);
    let config = RunnerConfig {
        finish_gate: true,
        ..RunnerConfig::default()
    };
    let result = runner(on.clone(), vec![], 20, config)
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(on.count(), 2);
    assert_eq!(result.content, "answer 1");
    let gates = result
        .history
        .iter()
        .filter(|m| {
            Some(m.text()).filter(|t| !t.is_empty()).as_deref()
                == Some(crate::replies::FINISH_GATE_PROMPT)
        })
        .count();
    assert_eq!(gates, 1);
}

// ---------------------------------------------------------------- Concurrency

#[tokio::test]
async fn parallel_safe_reads_run_together_and_results_keep_call_order() {
    let read = Arc::new(Probe::new("read", true, false));
    let max = read.max_in_flight.clone();
    let model = Scripted::new(|n, _| match n {
        0 => reply(
            None,
            vec![
                call("a", "read", json!({"path": "one"})),
                call("b", "read", json!({"path": "two"})),
                call("c", "read", json!({"path": "three"})),
            ],
        ),
        _ => reply(Some("ok"), vec![]),
    });
    let result = runner(model, vec![read], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert!(
        max.load(Ordering::SeqCst) >= 2,
        "calls overlapped with the stuck guard on"
    );
    let ids: Vec<String> = result
        .history
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.tool_call_id.clone())
        .collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn an_apps_changing_tools_declared_parallel_safe_keep_the_order_of_one_path() {
    let mut write = Probe::new("save", false, true);
    let mut edit = write.sharing("amend", false, true);
    (write.parallel, edit.parallel) = (true, true);
    let log = write.log.clone();
    let max = write.max_in_flight.clone();
    let model = Scripted::new(|n, _| match n {
        0 => reply(
            None,
            vec![
                call("w", "save", json!({"path": "f", "content": "first"})),
                call("e", "amend", json!({"path": "f", "content": "second"})),
            ],
        ),
        _ => reply(Some("ok"), vec![]),
    });
    let tools: Vec<Arc<dyn ToolBackend>> = vec![Arc::new(write), Arc::new(edit)];
    runner(model, tools, 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(max.load(Ordering::SeqCst), 1);
    assert_eq!(
        *log.lock(),
        vec!["start save:f", "end save:f", "start amend:f", "end amend:f"]
    );
}

#[tokio::test]
async fn read_edit_read_run_in_order_and_the_second_read_sees_the_edit() {
    let read = Probe::new("read", true, false);
    let edit = read.sharing("edit", false, true);
    let model = Scripted::new(|n, _| match n {
        0 => reply(
            None,
            vec![
                call("r1", "read", json!({"path": "X"})),
                call("e", "edit", json!({"path": "X", "content": "changed"})),
                call("r2", "read", json!({"path": "X"})),
            ],
        ),
        _ => reply(Some("ok"), vec![]),
    });
    let tools: Vec<Arc<dyn ToolBackend>> = vec![Arc::new(read), Arc::new(edit)];
    let result = runner(model, tools, 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    let outputs: Vec<String> = result
        .history
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| m.text())
        .collect();
    assert_eq!(outputs[0], "saw v0");
    assert_eq!(outputs[2], "saw changed");
}

#[tokio::test]
async fn two_bash_calls_run_one_after_another() {
    let bash = Arc::new(Probe::new("bash", false, true));
    let max = bash.max_in_flight.clone();
    let model = Scripted::new(|n, _| match n {
        0 => reply(
            None,
            vec![
                call("a", "bash", json!({"command": "one"})),
                call("b", "bash", json!({"command": "two"})),
            ],
        ),
        _ => reply(Some("ok"), vec![]),
    });
    runner(model, vec![bash], 20, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(max.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------- Cache stability

#[tokio::test]
async fn every_request_extends_the_previous_one_without_changing_it() {
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(|n, _| {
        if n < 5 {
            reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "read",
                    json!({"path": format!("f{n}")}),
                )],
            )
        } else {
            reply(Some("done"), vec![])
        }
    });
    runner(model.clone(), vec![tool], 20, RunnerConfig::default())
        .run("t".into(), Some("system text".into()), "go".into())
        .await
        .unwrap();
    let requests = model.requests.lock();
    assert!(requests.len() >= 6);
    for pair in requests.windows(2) {
        let (before, tools_before) = &pair[0];
        let (after, tools_after) = &pair[1];
        assert_eq!(
            tools_before, tools_after,
            "tool definitions never change between requests"
        );
        assert!(
            extends(before, after),
            "earlier messages are byte-identical"
        );
    }
}

/// What is for long runs (compaction, its ceiling, the stuck guard) does not show in a short one.
#[tokio::test]
async fn a_short_run_sends_the_same_bytes_with_the_long_run_features_on_and_off() {
    let mut sent = Vec::new();
    for on in [true, false] {
        let model = Scripted::new(|n, _| match n {
            0..=2 => reply(
                Some("looking"),
                vec![call(
                    &format!("c{n}"),
                    "read",
                    json!({"path": format!("f{n}")}),
                )],
            ),
            _ => reply(Some("done"), vec![]),
        });
        let config = RunnerConfig {
            context_window_tokens: Some(131_072),
            compaction: on,
            compaction_ceiling: on.then_some(100_000),
            enable_circuit_breaker: on,
            ..RunnerConfig::default()
        };
        let tool = Arc::new(Probe::new("read", true, false));
        runner(model.clone(), vec![tool], 20, config)
            .run("t".into(), Some("system text".into()), "go".into())
            .await
            .unwrap();
        let requests: Vec<String> = model
            .requests
            .lock()
            .iter()
            .map(|request| serde_json::to_string(request).unwrap())
            .collect();
        assert_eq!(requests.len(), 4);
        sent.push(requests);
    }
    assert_eq!(sent[0], sent[1]);
}

/// Whether `after` is `before`, byte for byte, with messages added.
fn extends(before: &[ChatMessage], after: &[ChatMessage]) -> bool {
    let bytes = |messages: &[ChatMessage]| -> Vec<Value> {
        let messages = messages.iter();
        messages.map(|m| serde_json::to_value(m).unwrap()).collect()
    };
    let (a, b) = (bytes(before), bytes(after));
    b.len() > a.len() && b[..a.len()] == a[..]
}

/// A compaction is the one place the engine rewrites what it has sent: the check sees it.
#[tokio::test]
async fn the_prefix_check_rejects_a_changed_earlier_message() {
    let run = past_the_trigger().await;
    let requests = run.model.requests.lock();
    assert!(extends(&requests[3].0, &requests[4].0));
    let after = run.summarised_at + 1;
    assert!(!extends(
        &requests[run.summarised_at - 1].0,
        &requests[after].0
    ));
}

// ---------------------------------------------------------------- Compaction

fn big(n: usize) -> String {
    "word ".repeat(n)
}

struct PastTheTrigger {
    model: Arc<Scripted>,
    /// The number, from 0, of the model call that was the first summary call.
    summarised_at: usize,
    task: String,
    result: crate::AgentResult,
}

/// A run whose reported prompt counts climb past the trigger.
async fn past_the_trigger() -> PastTheTrigger {
    let tool = Arc::new(Probe::new("read", true, false));
    // A 32k window with a 1,024 reply limit: T = 27,648. The model reports a
    // prompt count that climbs past T.
    let summarised_at = Arc::new(AtomicUsize::new(usize::MAX));
    let seen = summarised_at.clone();
    let model = Scripted::new(move |n, history| {
        let summarising = history.last().is_some_and(|m| {
            Some(m.text())
                .filter(|t| !t.is_empty())
                .as_deref()
                .is_some_and(|c| {
                    c.contains("Summarise") || c.contains("summarise") || c.contains("summary")
                })
                && m.role == "user"
                && n > 0
        });
        if summarising {
            seen.fetch_min(n, Ordering::SeqCst);
            let mut r = reply(Some("## Summary\nthe work so far"), vec![]);
            r.prompt_tokens = 2_000;
            return r;
        }
        let mut r = if n < 6 {
            reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "read",
                    json!({"path": format!("f{n}")}),
                )],
            )
        } else {
            reply(Some("done"), vec![])
        };
        r.prompt_tokens = 6_000 * (n as u64 + 1);
        r
    });
    let config = RunnerConfig {
        context_window_tokens: Some(32_768),
        context_max_output_tokens: Some(1_024),
        ..RunnerConfig::default()
    };
    let task = format!("the task {}", big(50));
    let result = runner(model.clone(), vec![tool], 30, config)
        .run("t".into(), Some("sys".into()), task.clone())
        .await
        .unwrap();
    PastTheTrigger {
        model,
        summarised_at: summarised_at.load(Ordering::SeqCst),
        task,
        result,
    }
}

#[tokio::test]
async fn compaction_runs_at_the_trigger_and_keeps_the_task_verbatim() {
    let PastTheTrigger {
        model,
        summarised_at,
        task,
        result,
    } = past_the_trigger().await;
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    // Calls 0 to 4 report 6,000 to 30,000 prompt tokens: 24,000 is under the trigger, 30,000 is
    // past it, so the summary call comes right after the fifth.
    assert_eq!(summarised_at, 5);
    let requests = model.requests.lock();
    let after = requests
        .iter()
        .find(|(history, _)| {
            history
                .iter()
                .any(|m| m.text_opt().is_some_and(|c| c.contains("the work so far")))
        })
        .expect("a request carries the summary");
    assert_eq!(after.0[0].role, "system");
    assert_eq!(
        Some(after.0[1].text()).filter(|t| !t.is_empty()).as_deref(),
        Some(task.as_str()),
        "the task survives verbatim"
    );
}

#[tokio::test]
async fn compaction_off_never_summarises() {
    let tool = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(|n, _| {
        let mut r = if n < 6 {
            reply(
                None,
                vec![call(
                    &format!("c{n}"),
                    "read",
                    json!({"path": format!("f{n}")}),
                )],
            )
        } else {
            reply(Some("done"), vec![])
        };
        r.prompt_tokens = 30_000;
        r
    });
    let config = RunnerConfig {
        context_window_tokens: Some(32_768),
        compaction: false,
        ..RunnerConfig::default()
    };
    let result = runner(model.clone(), vec![tool], 30, config)
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert_eq!(model.count(), 7);
}

// ---------------------------------------------------------------- Same defaults

#[test]
fn the_generic_default_and_the_coding_preset_differ_and_follow_the_listed_values() {
    use crate::presets::{resolved_configuration, Preset};
    let generic = resolved_configuration(Preset::Generic, false, false, &Default::default());
    let coding = resolved_configuration(Preset::Coding, false, false, &Default::default());
    let read_only = resolved_configuration(Preset::Coding, true, false, &Default::default());
    assert_ne!(generic, coding);
    assert_ne!(coding, read_only);
    let names = |value: &Value| -> Vec<String> {
        value["tools"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(names(&read_only), vec!["read", "grep", "glob"]);
    for tool in ["bash", "read", "edit", "write"] {
        assert!(names(&coding).contains(&tool.to_string()), "{tool}");
    }
    assert!(coding["max_turns"].is_null());
    assert!(coding["compaction"].as_bool().unwrap());
    let isolated = resolved_configuration(Preset::Coding, false, true, &Default::default());
    assert_ne!(
        coding, isolated,
        "isolated is part of the resolved configuration"
    );
}

// ---------------------------------------------------------------- Subagents

#[tokio::test]
async fn a_subagents_events_and_history_reach_the_parent_loop_under_the_call() {
    let model = Scripted::new(|n, history| {
        let is_child = history
            .iter()
            .any(|m| m.role == "user" && m.text().contains("do the child work"));
        if is_child {
            return reply(Some("child result"), vec![]);
        }
        match n {
            0 => reply(
                None,
                vec![call(
                    "parent-call",
                    "task",
                    json!({"subagent_name": "worker", "prompt": "do the child work"}),
                )],
            ),
            _ => reply(Some("parent done"), vec![]),
        }
    });
    let backend: Arc<dyn ModelBackend> = model.clone();
    let dispatch = crate::subagents::build_dispatch_tool(
        &json!([{"name": "worker"}]),
        &backend,
        &[],
        &RunnerConfig::default(),
        0,
        Vec::new(),
        3,
        false,
        0,
    )
    .unwrap()
    .unwrap();
    let mut events: Vec<crate::types::StreamEvent> = Vec::new();
    let mut on_event = |event: crate::types::StreamEvent| events.push(event);
    let result = runner(model, vec![dispatch], 20, RunnerConfig::default())
        .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
        .await
        .unwrap();
    assert_eq!(result.content, "parent done");
    let record = events
        .iter()
        .find(|event| event.event_type == "subagent")
        .expect("a subagent event");
    assert_eq!(record.data["parent_call_id"], "parent-call");
    assert_eq!(record.data["name"], "worker");
    assert_eq!(record.data["content"], "child result");
    assert_eq!(record.data["stop_reason"], "end_turn");
    let history = record.data["history"].as_array().unwrap();
    assert!(history.len() >= 2);
    // The child's own events, numbered from 0 with no gap.
    let child_events = record.data["events"].as_array().unwrap();
    let numbers: Vec<u64> = child_events
        .iter()
        .map(|event| event["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, (0..numbers.len() as u64).collect::<Vec<_>>());
    assert!(child_events
        .iter()
        .any(|event| event["event_type"] == "done"));
    // The event comes before the call's result is recorded as a tool end.
    let end = events
        .iter()
        .position(|e| e.event_type == "tool_end")
        .unwrap();
    let sub = events
        .iter()
        .position(|e| e.event_type == "subagent")
        .unwrap();
    assert!(sub < end);
}

struct RefusalOnSecondTurnModel {
    calls: AtomicUsize,
}

#[async_trait]
impl ModelBackend for RefusalOnSecondTurnModel {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        unreachable!()
    }

    async fn call(
        &self,
        _messages: &[ChatMessage],
        _tools: &[Value],
        _structured_output: Option<&Value>,
        _options: &crate::models::ModelCallOptions,
        _on_event: &mut (dyn FnMut(crate::models::ModelEvent) + Send),
    ) -> Result<crate::models::ModelReply, crate::models::ModelError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let resp = ModelResponse {
            content: if n == 0 {
                None
            } else {
                Some("cannot comply".into())
            },
            tool_calls: if n == 0 {
                vec![call("c1", "probe", json!({}))]
            } else {
                vec![]
            },
            prompt_tokens: if n == 0 { 10 } else { 20 },
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: if n == 0 { 5 } else { 3 },
            reasoning_tokens: 0,
            total_tokens: if n == 0 { 15 } else { 23 },
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        };
        Ok(crate::models::ModelReply {
            response: resp,
            reasoning: Vec::new(),
            finish: if n == 0 {
                crate::models::FinishReason::ToolCalls
            } else {
                crate::models::FinishReason::Refusal
            },
            malformed_tool_calls: Vec::new(),
            text_call_error: None,
            failed_attempts: Vec::new(),
            warnings: Vec::new(),
            attempt: 0,
            reply_limit_sent: None,
        })
    }
}

#[tokio::test]
async fn final_turn_refusal_returns_refusal_stop_reason() {
    let model = Arc::new(RefusalOnSecondTurnModel {
        calls: AtomicUsize::new(0),
    });
    let tool: Arc<dyn ToolBackend> = Arc::new(Probe::new("probe", false, false));
    let cfg = RunnerConfig {
        max_turns: 2,
        ..Default::default()
    };
    let run = CoreRunner::with_config(model, vec![tool], 2, ArtifactBarrierConfig::default(), cfg);
    let result = run
        .run_with_history_streaming_cancellable(
            "refusal-final".into(),
            None,
            "go".into(),
            None,
            &mut |_| {},
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::Refusal);
    assert_eq!(result.content, "cannot comply");
}

struct BlockingSanitizer {
    entered: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl crate::permissions::AsyncDataPlaneAccessControl for BlockingSanitizer {
    async fn check_access(
        &self,
        _principal: &str,
        _tool_name: &str,
        _register: &str,
        _size: usize,
    ) -> Result<bool, String> {
        Ok(true)
    }

    async fn sanitize_payload(
        &self,
        _calling_agent: &str,
        _source_tool: &str,
        _target_tool: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        self.entered.notify_one();
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        Ok(Some(payload.to_string()))
    }
}

#[tokio::test]
async fn cancel_during_async_data_plane_returns_cancelled_result_with_usage() {
    let model = Scripted::new(|_, _| reply(None, vec![call("c1", "probe", json!({"x": "val"}))]));
    let tool: Arc<dyn ToolBackend> = Arc::new(Probe::new("probe", false, false));
    let entered = Arc::new(tokio::sync::Notify::new());
    let cfg = RunnerConfig {
        sanitize_literal_arguments: true,
        async_data_plane_access_control: Some(Arc::new(BlockingSanitizer {
            entered: entered.clone(),
        })),
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        entered.notified().await;
        cancel_trigger.cancel();
    });
    let result = runner(model, vec![tool], 5, cfg)
        .run_with_history_streaming_cancellable(
            "cancel-dp".into(),
            None,
            "go".into(),
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.prompt_tokens, 10);
    assert_eq!(result.completion_tokens, 5);
}

/// A 1x1 image as the loop sends it (already within every limit).
pub(crate) fn pixel() -> crate::types::MessagePart {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let policy = crate::models::images::ImagePolicy::new(true, None);
    let (media_type, data) =
        crate::models::images::prepare_image("image/png", png, &policy).unwrap();
    crate::types::MessagePart::Image { media_type, data }
}

async fn run_parts(
    model: Arc<Scripted>,
    config: RunnerConfig,
    prompt: Vec<crate::types::MessagePart>,
    history: Option<Vec<ChatMessage>>,
) -> Result<crate::types::AgentResult, crate::CoreRunnerError> {
    runner(model, vec![], 5, config)
        .run_with_parts_streaming_cancellable(
            "parts".into(),
            Some("sys".into()),
            prompt,
            history,
            &mut |_| {},
            CancellationToken::new(),
        )
        .await
}

#[tokio::test]
async fn a_prompt_with_text_and_an_image_reaches_the_model_with_both_parts() {
    let model = Scripted::new(|_, _| reply(Some("seen"), vec![]));
    let prompt = vec![crate::types::MessagePart::text("what is this?"), pixel()];
    run_parts(model.clone(), RunnerConfig::default(), prompt.clone(), None)
        .await
        .unwrap();
    let sent = model.requests.lock()[0].0.last().unwrap().clone();
    assert_eq!((sent.role.as_str(), sent.content), ("user", prompt));
}

#[tokio::test]
async fn an_image_only_prompt_is_sent_and_one_without_parts_adds_no_message() {
    let model = Scripted::new(|_, _| reply(Some("seen"), vec![]));
    let earlier = vec![ChatMessage::user("hi"), ChatMessage::assistant("hello")];
    // An empty text next to the image is dropped: a provider refuses an empty text part.
    let prompt = vec![crate::types::MessagePart::text(""), pixel()];
    for prompt in [prompt, Vec::new()] {
        let config = RunnerConfig::default();
        run_parts(model.clone(), config, prompt, Some(earlier.clone()))
            .await
            .unwrap();
    }
    let requests = model.requests.lock();
    let expected = [
        &earlier[..],
        &[ChatMessage::with_parts("user", vec![pixel()])],
    ]
    .concat();
    assert_eq!(requests[0].0[1..], expected);
    assert_eq!(requests[1].0[1..], earlier);
}

#[tokio::test]
async fn a_prompt_image_that_cannot_be_decoded_refuses_the_run() {
    use crate::types::MessagePart;
    let logger = crate::SqliteWalLogger::in_memory().unwrap();
    let config = RunnerConfig {
        wal_logger: Some(logger.clone()),
        ..RunnerConfig::default()
    };
    let model = Scripted::new(|_, _| reply(Some("seen"), vec![]));
    let core = runner(model.clone(), vec![], 5, config);
    let run = |trace: &str, prompt| {
        core.run_with_history_events_typed_parented(
            trace.into(),
            None,
            prompt,
            None,
            Some("s1".into()),
            None,
            None,
            None,
            None,
            None,
        )
    };
    // The index counts the caller's parts, also the empty text that is dropped.
    let text = MessagePart::text("");
    let bad_base64 = MessagePart::image("image/png", "not base64!");
    let not_an_image = MessagePart::image("image/png", "bm90IGFuIGltYWdl");
    for (prompt, reason) in [
        (
            vec![text.clone(), bad_base64, pixel()],
            "image could not be decoded: invalid base64",
        ),
        (vec![pixel(), not_an_image], "image could not be decoded"),
    ] {
        let error = run("refused", prompt).await.unwrap_err();
        let message = error.to_string();
        let expected = format!("Invalid image in prompt part 1: {reason}");
        assert!(message.starts_with(&expected), "{message}");
        let (code, details) = error.abi_error_details();
        assert_eq!(code, Some("invalid_argument"));
        assert_eq!(details["kind"], "invalid_image");
        assert_eq!(details["index"], 1);
        assert!(details["reason"].as_str().unwrap().starts_with(reason));
    }
    assert_eq!(model.count(), 0, "no request was made");
    assert!(logger.get_session_messages("s1").unwrap().is_empty());
    assert!(logger.list_traces(10).unwrap().is_empty());

    // The same session goes on with the next prompt.
    run("next", crate::prompt_parts("go")).await.unwrap();
    assert_eq!(model.requests.lock()[0].0, [ChatMessage::user("go")]);
}

#[test]
fn a_prompt_image_over_the_byte_limit_after_scaling_is_refused() {
    let limits = ish_models::limits::ImageLimits {
        max_edge_px: 100,
        max_bytes: 10,
        max_tokens_per_image: None,
        max_images_per_request: None,
        accepted_formats: &["png"],
    };
    let prompt = vec![crate::types::MessagePart::text("look"), pixel()];
    let error = crate::prepare_prompt(prompt, Some(limits)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Invalid image in prompt part 1: image could not be decoded: it stays over 10 bytes after scaling"
    );
}

#[tokio::test]
async fn a_stored_session_keeps_an_image_only_prompt_once() {
    let logger = crate::SqliteWalLogger::in_memory().unwrap();
    let model = Scripted::new(|n, _| reply(Some(&format!("answer {n}")), vec![]));
    for prompt in [vec![pixel()], crate::prompt_parts("and now?")] {
        let config = RunnerConfig {
            wal_logger: Some(logger.clone()),
            ..RunnerConfig::default()
        };
        runner(model.clone(), vec![], 5, config)
            .run_with_history_events(
                "trace".into(),
                None,
                prompt,
                None,
                Some("s1".into()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        model.requests.lock()[1].0,
        [
            ChatMessage::with_parts("user", vec![pixel()]),
            ChatMessage::assistant("answer 0"),
            ChatMessage::user("and now?"),
        ]
    );
}

#[test]
fn a_compacted_transcript_is_stored_with_its_image_only_prompt() {
    let old = vec![
        ChatMessage::user("old"),
        ChatMessage::assistant("old answer"),
    ];
    let prompt = vec![pixel()];
    let answer = ChatMessage::assistant("answer");
    // The prompt is gone from the compacted history: it is stored all the same.
    let stored = crate::turn_loop::messages_after_persisted_session_prefix(
        &[old[0].clone(), answer.clone()],
        &old,
        &[],
        &prompt,
    );
    assert_eq!(stored, [ChatMessage::with_parts("user", prompt), answer]);
}

/// Drops the result of every tool call from the history before each request.
struct DropsResults;

#[async_trait]
impl crate::interceptors::LifecycleObserver for DropsResults {
    async fn dispatch(
        &self,
        event: crate::interceptors::LifecycleEvent,
        context: &mut crate::interceptors::LifecycleContext,
        _chunk: Option<&str>,
    ) -> Result<(), String> {
        if event == crate::interceptors::LifecycleEvent::BeforeModel {
            if let Some(Value::Array(messages)) = context.input_payload.as_mut() {
                messages.retain(|message| message["role"] != "tool");
            }
        }
        Ok(())
    }

    fn dispatch_chunk(
        &self,
        _context: &crate::interceptors::LifecycleContext,
        _chunk: &str,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn a_hook_that_breaks_the_history_fails_the_run_before_the_request() {
    let tool: Arc<dyn ToolBackend> = Arc::new(Probe::new("read", true, false));
    let model = Scripted::new(|_, _| reply(None, vec![call("c1", "read", json!({"path": "a"}))]));
    let config = RunnerConfig {
        lifecycle_observer: Some(Arc::new(DropsResults)),
        ..RunnerConfig::default()
    };
    let error = runner(model.clone(), vec![tool], 5, config)
        .run("t".into(), None, "go".into())
        .await
        .unwrap_err();
    assert!(error.contains("InvalidHistoryError"), "{error}");
    assert_eq!(model.count(), 1, "the broken history was not sent");
}

#[test]
fn a_prompt_image_is_prepared_off_the_worker() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        // The one thread for blocking work is taken, so the image cannot be prepared yet.
        let (release, taken) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = taken.recv();
        });
        let model = Scripted::new(|_, _| reply(Some("seen"), vec![]));
        let run = run_parts(model.clone(), RunnerConfig::default(), vec![pixel()], None);
        tokio::pin!(run);
        assert!(
            futures::poll!(&mut run).is_pending(),
            "the image was prepared on the worker"
        );
        release.send(()).unwrap();
        let bound = std::time::Duration::from_secs(60);
        tokio::time::timeout(bound, run).await.unwrap().unwrap();
        blocker.await.unwrap();
    });
}

/// A session whose first call's result was never stored works in every later run, also after one
/// that called a tool itself.
#[tokio::test]
async fn a_session_with_an_unstored_result_works_in_every_later_run() {
    let logger = crate::SqliteWalLogger::in_memory().unwrap();
    let calls = serde_json::to_string(&[call("c1", "read", json!({"path": "a"}))]).unwrap();
    let question = [crate::types::MessagePart::text("first")];
    logger
        .save_session_message("s", "user", &question, None, None, None, 1.0)
        .unwrap();
    logger
        .save_session_message("s", "assistant", &[], Some(&calls), None, None, 2.0)
        .unwrap();
    let model = Scripted::new(|n, _| match n {
        0 => reply(None, vec![call("c2", "read", json!({"path": "b"}))]),
        _ => reply(Some("done"), vec![]),
    });
    for prompt in ["second", "third"] {
        let tool: Arc<dyn ToolBackend> = Arc::new(Probe::new("read", true, false));
        let config = RunnerConfig {
            wal_logger: Some(logger.clone()),
            ..RunnerConfig::default()
        };
        let result = runner(model.clone(), vec![tool], 5, config)
            .run_with_session_history_cancellable(
                "t".into(),
                None,
                prompt.into(),
                None,
                Some("s".into()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.content, "done", "{prompt}");
    }
}

/// A tool of the caller's with one large answer, whose middle no cut shows.
struct Large(ish_data_plane::tool_backend::ResultLimit, &'static str);

impl Large {
    fn text() -> String {
        (0..4_000).map(|n| format!("line é {n}\n")).collect()
    }
}

#[async_trait]
impl ToolBackend for Large {
    fn name(&self) -> &str {
        self.1
    }
    fn description(&self) -> &str {
        "a large result"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    fn read_only(&self) -> bool {
        true
    }
    fn result_limit(&self) -> ish_data_plane::tool_backend::ResultLimit {
        self.0
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        Ok(Self::text())
    }
}

fn last_result(history: &[ChatMessage]) -> String {
    let mut results = history.iter().filter(|m| m.role == "tool");
    results.next_back().map(|m| m.text()).unwrap_or_default()
}

fn archive_named_in(text: &str) -> String {
    let start = text.find("context_archive_").expect("the archive is named");
    text[start..start + "context_archive_".len() + 64].to_string()
}

/// A model that calls `large` and then reads the archive its cut result names to the end.
fn reads_it_all(collected: Arc<Mutex<String>>) -> Arc<Scripted> {
    let archive = Arc::new(Mutex::new(String::new()));
    Scripted::new(move |n, history| {
        if n == 0 {
            return reply(None, vec![call("c0", "large", json!({}))]);
        }
        let result = last_result(history);
        let mut arguments = json!({});
        if n == 1 {
            *archive.lock() = archive_named_in(&result);
        } else {
            let page: Value = serde_json::from_str(&result).expect("a page");
            assert!(result.chars().count() < 14_000, "a page is bounded");
            let part = page["messages"][0]["content"][0]["text"].as_str().unwrap();
            collected.lock().push_str(part);
            if page["next_offset"].is_null() {
                return reply(Some("done"), vec![]);
            }
            arguments["offset"] = page["next_offset"].clone();
            arguments["char_offset"] = page["next_char_offset"].clone();
        }
        arguments["archive_id"] = json!(archive.lock().clone());
        let id = format!("c{n}");
        reply(None, vec![call(&id, "ish_read_context_archive", arguments)])
    })
}

#[tokio::test]
async fn a_large_result_of_the_callers_tool_is_cut_and_readable_whole() {
    use ish_data_plane::tool_backend::ResultLimit;
    // One call, and two in one reply (the batch path): both are cut.
    for calls in [1, 2] {
        let model = Scripted::new(move |n, _| match n {
            0 => reply(
                None,
                (0..calls)
                    .map(|i| call(&format!("c{i}"), "large", json!({})))
                    .collect(),
            ),
            _ => reply(Some("done"), vec![]),
        });
        let tool = Arc::new(Large(ResultLimit::Run, "large"));
        let result = runner(model, vec![tool], 10, RunnerConfig::default())
            .run("t".into(), None, "go".into())
            .await
            .unwrap();
        let shown = last_result(&result.history);
        assert!(shown.chars().count() < 12_400, "{}", shown.len());
        assert!(shown.starts_with("line é 0\n") && shown.ends_with("line é 3999\n"));
        assert!(shown.contains("characters omitted"), "{shown}");
    }
    let collected = Arc::new(Mutex::new(String::new()));
    let tool = Arc::new(Large(ResultLimit::Run, "large"));
    let result = runner(
        reads_it_all(collected.clone()),
        vec![tool],
        30,
        RunnerConfig::default(),
    )
    .run("t".into(), None, "go".into())
    .await
    .unwrap();
    assert_eq!(result.content, "done");
    assert!(*collected.lock() == Large::text(), "nothing is lost");
}

#[tokio::test]
async fn the_tool_then_the_agent_says_how_much_of_a_result_is_shown() {
    use ish_data_plane::tool_backend::ResultLimit;
    let whole = Large::text().chars().count();
    for (tool, agent, whole_shown) in [
        (ResultLimit::Run, 12_000, false),
        (ResultLimit::Run, 0, true),
        (ResultLimit::Run, whole, true),
        (ResultLimit::Chars(0), 12_000, true),
        (ResultLimit::Chars(whole), 12_000, true),
        (ResultLimit::Chars(500), 0, false),
        (ResultLimit::Own, 12_000, true),
    ] {
        let model = Scripted::new(|n, _| match n {
            0 => reply(None, vec![call("c0", "large", json!({}))]),
            _ => reply(Some("done"), vec![]),
        });
        let config = RunnerConfig {
            max_tool_result_chars: agent,
            ..RunnerConfig::default()
        };
        let result = runner(model, vec![Arc::new(Large(tool, "large"))], 10, config)
            .run("t".into(), None, "go".into())
            .await
            .unwrap();
        let shown = last_result(&result.history);
        assert_eq!(shown == Large::text(), whole_shown, "{tool:?} {agent}");
    }
    // Without the reader (its name is a tool of the caller's) a cut would lose the rest.
    let model = Scripted::new(|n, _| match n {
        0 => reply(
            None,
            vec![call("c0", "ish_read_context_archive", json!({}))],
        ),
        _ => reply(Some("done"), vec![]),
    });
    let tool = Arc::new(Large(ResultLimit::Run, "ish_read_context_archive"));
    let result = runner(model, vec![tool], 10, RunnerConfig::default())
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
    assert!(last_result(&result.history) == Large::text());
}

#[tokio::test]
async fn a_cut_result_stays_readable_in_the_next_run_of_its_session_only() {
    use ish_data_plane::tool_backend::ResultLimit;
    let dir = tempfile::tempdir().unwrap();
    let logger = crate::persistence::SqliteWalLogger::new(dir.path().join("s.sqlite")).unwrap();
    let config = RunnerConfig {
        wal_logger: Some(logger),
        ..RunnerConfig::default()
    };
    let run = |session: &'static str, model: Arc<Scripted>, tool: Arc<dyn ToolBackend>| {
        let core = runner(model, vec![tool], 10, config.clone());
        async move {
            core.run_with_session_history("t".into(), None, "go".into(), None, Some(session.into()))
                .await
                .unwrap()
        }
    };
    let large = || Arc::new(Large(ResultLimit::Run, "large")) as Arc<dyn ToolBackend>;
    let first = Scripted::new(|n, _| match n {
        0 => reply(None, vec![call("c0", "large", json!({}))]),
        _ => reply(Some("done"), vec![]),
    });
    let result = run("one", first, large()).await;
    let named = archive_named_in(&last_result(&result.history));
    let reads = |named: String| {
        Scripted::new(move |n, _| match n {
            0 => reply(
                None,
                vec![call(
                    "r0",
                    "ish_read_context_archive",
                    json!({"archive_id": named}),
                )],
            ),
            _ => reply(Some("done"), vec![]),
        })
    };
    let result = run("one", reads(named.clone()), large()).await;
    let page = last_result(&result.history);
    assert!(page.contains("line é 500"), "{page}");
    // Another session whose tool prints the name gets nothing.
    struct Echo(String);
    #[async_trait]
    impl ToolBackend for Echo {
        fn name(&self) -> &str {
            "large"
        }
        fn description(&self) -> &str {
            "prints a name"
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok(self.0.clone())
        }
    }
    let echo = || Arc::new(Echo(named.clone())) as Arc<dyn ToolBackend>;
    let first = Scripted::new(|n, _| match n {
        0 => reply(None, vec![call("c0", "large", json!({}))]),
        _ => reply(Some("done"), vec![]),
    });
    run("two", first, echo()).await;
    let result = run("two", reads(named.clone()), echo()).await;
    let page = last_result(&result.history);
    assert!(!page.contains("line é"), "{page}");
}

//! The agent loop end to end against the scripted stub server: a real
//! provider model, real SSE bytes, real requests recorded.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[path = "../../ish-models/tests/common/mod.rs"]
mod common;

use async_trait::async_trait;
use common::{chat_chunks, model, sse_frame, with_clock, FakeClock, Reply, StubServer, PROVIDERS};
use ish_data_plane::barrier::ArtifactBarrierConfig;
use ish_data_plane::types::{ChatMessage, MessagePart, StopReason};
use ish_engine::{CoreRunner, RunnerConfig, ToolBackend, ToolCallContext, ToolCallError};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;

struct Reader {
    runs: Arc<Mutex<Vec<String>>>,
    with_image: bool,
}

#[async_trait]
impl ToolBackend for Reader {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "read a file"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }))
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let path = arguments["path"].as_str().unwrap_or("").to_string();
        self.runs.lock().push(path.clone());
        Ok(format!("contents of {path}"))
    }
    async fn call_parts(
        &self,
        arguments: Value,
        context: ToolCallContext<'_>,
    ) -> Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError> {
        let text = self.call_with_runtime_context(arguments, context).await?;
        let mut parts = vec![MessagePart::text(text)];
        if self.with_image {
            parts.push(MessagePart::image("image/png", TINY_PNG));
        }
        Ok(ish_data_plane::tool_backend::ToolOutput::from_parts(parts))
    }
}

/// A 1x1 PNG.
const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

// ----- per-provider replies (the provider's own wire format) -----

type Call<'a> = (&'a str, &'a str, &'a str);

fn is(provider: &str, name: &str) -> bool {
    provider == name
}

fn text(provider: &str, text: &str, prompt: u64) -> Reply {
    match provider {
        "openai_chat" => chat_chunks(
            vec![json!({"content": text})],
            "stop",
            Some(json!({"prompt_tokens": prompt, "completion_tokens": 3})),
        ),
        "anthropic" => Reply::sse(vec![
            sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":prompt,"output_tokens":1}}}).to_string()),
            sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}).to_string()),
            sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}).to_string()),
            sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":0}).to_string()),
            sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}).to_string()),
            sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
        ]),
        "openai_responses" => Reply::sse(vec![
            sse_frame(Some("response.output_text.delta"), &json!({"type":"response.output_text.delta","delta":text}).to_string()),
            sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":prompt,"output_tokens":4},"output":[]}}).to_string()),
        ]),
        _ => Reply::sse(vec![sse_frame(
            None,
            &json!({"candidates":[{"content":{"parts":[{"text":text}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":prompt,"candidatesTokenCount":3}}).to_string(),
        )]),
    }
}

/// A reply ending in tool calls; `text` is any text before them and `finish`
/// says how it ended: `None` for a normal tool-call end, `Some("length")` for
/// a reply cut at the limit.
fn calls_reply(provider: &str, text: &str, calls: &[Call<'_>], prompt: u64, cut: bool) -> Reply {
    match provider {
        "openai_chat" => {
            let mut deltas = Vec::new();
            if !text.is_empty() {
                deltas.push(json!({"content": text}));
            }
            for (index, (id, name, args)) in calls.iter().enumerate() {
                deltas.push(json!({"tool_calls":[{"index":index,"id":id,"function":{"name":name,"arguments":args}}]}));
            }
            chat_chunks(
                deltas,
                if cut { "length" } else { "tool_calls" },
                Some(json!({"prompt_tokens": prompt, "completion_tokens": 3})),
            )
        }
        "anthropic" => {
            let mut frames = vec![sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":prompt,"output_tokens":1}}}).to_string())];
            let mut index = 0;
            if !text.is_empty() {
                frames.push(sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}).to_string()));
                frames.push(sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}).to_string()));
                frames.push(sse_frame(
                    Some("content_block_stop"),
                    &json!({"type":"content_block_stop","index":index}).to_string(),
                ));
                index += 1;
            }
            for (id, name, args) in calls {
                frames.push(sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}).to_string()));
                frames.push(sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":args}}).to_string()));
                frames.push(sse_frame(
                    Some("content_block_stop"),
                    &json!({"type":"content_block_stop","index":index}).to_string(),
                ));
                index += 1;
            }
            frames.push(sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason": if cut {"max_tokens"} else {"tool_use"}},"usage":{"output_tokens":9}}).to_string()));
            frames.push(sse_frame(
                Some("message_stop"),
                &json!({"type":"message_stop"}).to_string(),
            ));
            Reply::sse(frames)
        }
        "openai_responses" => {
            let mut frames = Vec::new();
            if !text.is_empty() {
                frames.push(sse_frame(
                    Some("response.output_text.delta"),
                    &json!({"type":"response.output_text.delta","delta":text}).to_string(),
                ));
            }
            for (index, (id, name, args)) in calls.iter().enumerate() {
                let item_id = format!("fc_{index}");
                frames.push(sse_frame(Some("response.output_item.added"), &json!({"type":"response.output_item.added","item":{"type":"function_call","id":item_id,"call_id":id,"name":name}}).to_string()));
                frames.push(sse_frame(Some("response.function_call_arguments.delta"), &json!({"type":"response.function_call_arguments.delta","item_id":item_id,"delta":args}).to_string()));
                frames.push(sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","item":{"type":"function_call","id":item_id,"call_id":id,"name":name,"arguments":args}}).to_string()));
            }
            let (kind, extra) = if cut {
                ("response.incomplete", json!({"reason":"max_output_tokens"}))
            } else {
                ("response.completed", Value::Null)
            };
            let mut response =
                json!({"usage":{"input_tokens":prompt,"output_tokens":7},"output":[]});
            if cut {
                response["incomplete_details"] = extra;
            }
            frames.push(sse_frame(
                Some(kind),
                &json!({"type":kind,"response":response}).to_string(),
            ));
            Reply::sse(frames)
        }
        _ => {
            let mut parts = Vec::new();
            if !text.is_empty() {
                parts.push(json!({"text": text}));
            }
            for (_, name, args) in calls {
                let args: Value = serde_json::from_str(args).unwrap_or_else(|_| json!({}));
                parts.push(json!({"functionCall":{"name":name,"args":args}}));
            }
            Reply::sse(vec![sse_frame(
                None,
                &json!({"candidates":[{"content":{"parts":parts},"finishReason": if cut {"MAX_TOKENS"} else {"STOP"}}],"usageMetadata":{"promptTokenCount":prompt,"candidatesTokenCount":4}}).to_string(),
            )])
        }
    }
}

fn tool_call(provider: &str, id: &str, name: &str, args: &str, prompt: u64) -> Reply {
    calls_reply(provider, "", &[(id, name, args)], prompt, false)
}

fn refusal(provider: &str) -> Reply {
    match provider {
        "openai_chat" => chat_chunks(vec![json!({"content":"I cannot help with that."})], "content_filter", None),
        "openai_responses" => Reply::sse(vec![
            sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","item":{"type":"message","content":[{"type":"refusal","refusal":"I cannot help with that."}]}}).to_string()),
            sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1},"output":[]}}).to_string()),
        ]),
        "anthropic" => Reply::sse(vec![
            sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}).to_string()),
            sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}).to_string()),
            sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
        ]),
        _ => Reply::sse(vec![sse_frame(None, &json!({"candidates":[{"content":{"parts":[]},"finishReason":"SAFETY"}]}).to_string())]),
    }
}

/// Reasoning and no answer, ended normally.
fn thinking(provider: &str, reasoning: &str) -> Reply {
    match provider {
        "openai_chat" => chat_chunks(
            vec![json!({"reasoning_content": reasoning})],
            "stop",
            Some(json!({"prompt_tokens":10,"completion_tokens":3})),
        ),
        "anthropic" => Reply::sse(vec![
            sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}).to_string()),
            sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}).to_string()),
            sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":reasoning}}).to_string()),
            sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}).to_string()),
            sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":0}).to_string()),
            sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}).to_string()),
            sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
        ]),
        "openai_responses" => Reply::sse(vec![
            sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":reasoning}],"encrypted_content":"ENC"}}).to_string()),
            sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":7},"output":[]}}).to_string()),
        ]),
        _ => Reply::sse(vec![sse_frame(
            None,
            &json!({"candidates":[{"content":{"parts":[{"text":reasoning,"thought":true,"thoughtSignature":"S1"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4}}).to_string(),
        )]),
    }
}

fn broken_with_usage(provider: &str) -> Option<Reply> {
    match provider {
        "openai_chat" => Some(Reply::sse_broken(vec![
            sse_frame(None, &json!({"choices":[{"delta":{"content":"partial"}}]}).to_string()),
            sse_frame(None, &json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2}}).to_string()),
        ])),
        "anthropic" => Some(Reply::sse_broken(vec![
            sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}).to_string()),
            sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}).to_string()),
            sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}).to_string()),
        ])),
        "gemini" => Some(Reply::sse_broken(vec![sse_frame(
            None,
            &json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}}).to_string(),
        )])),
        _ => None,
    }
}

fn overflow() -> Reply {
    Reply::json(
        400,
        &json!({"error":{"message":"This model's maximum context length is 32768 tokens. However, you requested 40000 tokens"}}),
    )
}

/// The request's reply-limit field in each provider's own place.
fn limit_field(provider: &str, request: &Value) -> Value {
    match provider {
        "openai_chat" => request["max_completion_tokens"].clone(),
        "openai_responses" => request["max_output_tokens"].clone(),
        "anthropic" => request["max_tokens"].clone(),
        _ => request["generationConfig"]["maxOutputTokens"].clone(),
    }
}

fn runner(
    provider: &str,
    name: &str,
    server: &StubServer,
    runs: &Arc<Mutex<Vec<String>>>,
    config: RunnerConfig,
    max_turns: usize,
    with_image: bool,
) -> CoreRunner {
    let provider = with_clock(
        model(provider, name, server).with_images(Some(with_image)),
        &FakeClock::new(0.0),
    );
    CoreRunner::with_config(
        Arc::new(provider),
        vec![Arc::new(Reader {
            runs: runs.clone(),
            with_image,
        })],
        max_turns,
        ArtifactBarrierConfig::default(),
        config,
    )
}

fn runs() -> Arc<Mutex<Vec<String>>> {
    Arc::new(Mutex::new(Vec::new()))
}

fn body(server: &StubServer, index: usize) -> String {
    String::from_utf8(server.requests()[index].body.clone()).unwrap()
}

fn window(window: usize, limit: usize) -> RunnerConfig {
    RunnerConfig {
        context_window_tokens: Some(window),
        context_max_output_tokens: Some(limit),
        ..RunnerConfig::default()
    }
}

fn collect(
    events: &mut Vec<(String, Value)>,
) -> impl FnMut(ish_data_plane::types::StreamEvent) + Send + '_ {
    move |event| events.push((event.event_type, event.data))
}

// ----- the cases, each through every provider's wire format -----

#[tokio::test]
async fn a_reply_cut_at_the_length_limit_runs_no_tool_and_the_run_continues() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![
            calls_reply(
                provider,
                "partial answer",
                &[("c1", "read", "{\"path\":\"a\"}")],
                10,
                true,
            ),
            text(provider, "the real answer", 10),
        ])
        .await;
        let seen = runs();
        let result = runner(
            provider,
            name,
            &server,
            &seen,
            RunnerConfig::default(),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(result.content, "the real answer", "{provider}");
        assert_eq!(result.stop_reason, StopReason::EndTurn, "{provider}");
        assert!(
            seen.lock().is_empty(),
            "{provider}: no call of a cut-off reply runs"
        );
        let second = body(&server, 1);
        assert!(second.contains("cut off"), "{provider}: {second}");
        assert!(second.contains("partial answer"), "{provider}");
    }
}

#[tokio::test]
async fn a_refusal_ends_the_run_with_the_refusal_stop_reason() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![refusal(provider)]).await;
        let result = runner(
            provider,
            name,
            &server,
            &runs(),
            RunnerConfig::default(),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(result.stop_reason, StopReason::Refusal, "{provider}");
        assert_eq!(server.request_count(), 1, "{provider}");
    }
}

#[tokio::test]
async fn a_reasoning_only_reply_is_kept_without_an_empty_text_and_asked_again() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![
            thinking(provider, "thinking it over"),
            text(provider, "now the answer", 10),
        ])
        .await;
        let result = runner(
            provider,
            name,
            &server,
            &runs(),
            RunnerConfig::default(),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(result.content, "now the answer", "{provider}");
        let second = body(&server, 1);
        assert!(
            second.contains("thinking it over"),
            "{provider}: reasoning goes back: {second}"
        );
        assert!(
            !second.contains("\"text\":\"\""),
            "{provider}: no empty text block: {second}"
        );
        assert!(
            second.contains("reasoning"),
            "{provider}: the nudge is there"
        );
        let stored = &result.history[1];
        assert!(
            stored
                .content
                .iter()
                .any(|part| matches!(part, MessagePart::Reasoning { .. })),
            "{provider}"
        );
        assert!(
            stored
                .content
                .iter()
                .all(|part| !matches!(part, MessagePart::Text { text } if text.is_empty())),
            "{provider}"
        );
    }
}

/// Plan A.1: the reasoning of an answer the run asks more about goes back with it, after the
/// finish gate as after a missing artifact.
#[tokio::test]
async fn an_answer_that_is_followed_up_keeps_its_reasoning() {
    let folder = tempfile::tempdir().unwrap();
    let missing = folder
        .path()
        .join("report.md")
        .to_string_lossy()
        .into_owned();
    let gated = RunnerConfig {
        finish_gate: true,
        ..RunnerConfig::default()
    };
    for (config, barrier) in [
        (gated, ArtifactBarrierConfig::default()),
        (
            RunnerConfig::default(),
            ArtifactBarrierConfig::new(vec![missing], 1),
        ),
    ] {
        let answer = |reasoning: &str| {
            chat_chunks(
                vec![
                    json!({"reasoning_content": reasoning}),
                    json!({"content": "done"}),
                ],
                "stop",
                Some(json!({"prompt_tokens": 10, "completion_tokens": 3})),
            )
        };
        let server = StubServer::start(vec![answer("first thought"), answer("second")]).await;
        let provider = with_clock(
            model("openai_chat", "gpt-4o", &server),
            &FakeClock::new(0.0),
        );
        let runner = CoreRunner::with_config(Arc::new(provider), Vec::new(), 20, barrier, config);
        let result = runner.run("t".into(), None, "go".into()).await.unwrap();
        assert!(
            body(&server, 1).contains("first thought"),
            "{}",
            body(&server, 1)
        );
        assert!(result.history[1]
            .content
            .iter()
            .any(|part| matches!(part, MessagePart::Reasoning { .. })));
    }
}

/// A place that cannot be asked about its files.
struct Unreachable;

#[async_trait]
impl ish_data_plane::barrier::ArtifactPlace for Unreachable {
    async fn missing(&self, _paths: &[String]) -> Result<Vec<String>, String> {
        Err("the app is away".into())
    }
}

/// Artifacts that could not be looked for are reported as not checked: the model is not told to write them.
#[tokio::test]
async fn artifacts_that_could_not_be_checked_are_not_called_missing() {
    let mut barrier = ArtifactBarrierConfig::new(vec!["report.md".into()], 1);
    barrier.files = ish_data_plane::barrier::ArtifactFiles::Elsewhere(Arc::new(Unreachable));
    let server = StubServer::start(vec![text("openai_chat", "done", 10)]).await;
    let provider = with_clock(
        model("openai_chat", "gpt-4o", &server),
        &FakeClock::new(0.0),
    );
    let runner = CoreRunner::with_config(
        Arc::new(provider),
        Vec::new(),
        20,
        barrier,
        RunnerConfig::default(),
    );
    let result = runner.run("t".into(), None, "go".into()).await.unwrap();
    assert_eq!(result.content, "done");
    assert_eq!(result.verification.status, "incomplete");
    assert!(result.verification.missing_artifacts.is_empty());
    let told: Vec<_> = result
        .warnings
        .iter()
        .map(|w| (w.code.as_str(), w.message.as_str()))
        .collect();
    assert_eq!(
        told,
        [(
            "artifacts_not_checked",
            "the expected artifacts could not be checked: the app is away"
        )]
    );
}

#[tokio::test]
async fn malformed_arguments_are_answered_with_a_resend_message_and_the_run_goes_on() {
    // Gemini and Responses calls carry structured arguments; Chat and
    // Anthropic carry JSON text that can be cut.
    for (provider, name) in PROVIDERS {
        if is(provider, "gemini") {
            continue;
        }
        let server = StubServer::start(vec![
            tool_call(provider, "m1", "read", "{\"path\": \"a", 10),
            tool_call(provider, "m2", "read", "not json at all", 10),
            tool_call(provider, "ok", "read", "{\"path\":\"a.txt\"}", 10),
            text(provider, "done", 10),
        ])
        .await;
        let seen = runs();
        let result = runner(
            provider,
            name,
            &server,
            &seen,
            RunnerConfig::default(),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(result.content, "done", "{provider}");
        assert_eq!(*seen.lock(), vec!["a.txt".to_string()], "{provider}");
        let answers: Vec<String> = result
            .history
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.text())
            .collect();
        assert!(
            answers[0].contains("not valid JSON"),
            "{provider}: {}",
            answers[0]
        );
        assert!(answers[1].contains("not valid JSON"), "{provider}");
    }
}

#[tokio::test]
async fn a_text_format_tool_call_runs_and_a_broken_one_is_nudged_not_final() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![
            text(
                provider,
                r#"<tool_call>{"name":"read","arguments":{"path":"t.txt"}}</tool_call>"#,
                10,
            ),
            text(
                provider,
                r#"<tool_call>{"name":"read","arguments":{"path":"#,
                10,
            ),
            text(provider, "finished", 10),
        ])
        .await;
        let seen = runs();
        let result = runner(
            provider,
            name,
            &server,
            &seen,
            RunnerConfig::default(),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(*seen.lock(), vec!["t.txt".to_string()], "{provider}");
        assert_eq!(result.content, "finished", "{provider}");
        assert_eq!(result.stop_reason, StopReason::EndTurn, "{provider}");
        assert_eq!(server.request_count(), 3, "{provider}");
    }
}

/// A reply that names its finish reason twice runs each of its calls once, and the loop goes on to
/// the model's answer.
#[tokio::test]
async fn a_run_goes_on_after_a_reply_with_repeated_finish_reasons() {
    let call = |index: u64, id: &str, path: &str| {
        let arguments = json!({ "path": path }).to_string();
        json!({"index": index, "id": id, "function": {"name": "read", "arguments": arguments}})
    };
    let chunk = |delta: Value, finish: Option<&str>| {
        let choice = json!({"delta": delta, "finish_reason": finish});
        sse_frame(None, &json!({ "choices": [choice] }).to_string())
    };
    let repeated = Reply::sse(vec![
        chunk(
            json!({"tool_calls": [call(0, "a", "one"), call(1, "b", "two")]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        chunk(json!({}), Some("tool_calls")),
        sse_frame(None, "[DONE]"),
    ]);
    let (provider, name) = PROVIDERS
        .into_iter()
        .find(|(provider, _)| *provider == "openai_chat")
        .unwrap();
    let server = StubServer::start(vec![repeated, text(provider, "finished", 10)]).await;
    let seen = runs();
    let result = runner(
        provider,
        name,
        &server,
        &seen,
        RunnerConfig::default(),
        20,
        false,
    )
    .run("t".into(), None, "go".into())
    .await
    .unwrap();
    let mut ran = seen.lock().clone();
    ran.sort();
    assert_eq!(ran, ["one", "two"]);
    assert_eq!(result.content, "finished");
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn the_reply_limit_follows_the_window_and_the_callers_limit() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![text(provider, "ok", 10)]).await;
        runner(
            provider,
            name,
            &server,
            &runs(),
            window(32_768, 1_024),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(
            limit_field(provider, &server.requests()[0].json()),
            json!(1_024),
            "{provider}"
        );

        // A tiny window: min(L, W/4) on the first request, and a warning.
        let server = StubServer::start(vec![text(provider, "ok", 10)]).await;
        let result = runner(
            provider,
            name,
            &server,
            &runs(),
            window(8_192, 4_096),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(
            limit_field(provider, &server.requests()[0].json()),
            json!(2_048),
            "{provider}"
        );
        assert!(
            result.warnings.iter().any(|w| w.code == "small_window"),
            "{provider}"
        );
    }
}

#[tokio::test]
async fn a_retried_stream_emits_stream_retry_and_the_failed_attempt_is_counted() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![
            Reply::text(503, "unavailable"),
            text(provider, "fine", 10),
        ])
        .await;
        let mut events = Vec::new();
        let result = {
            let mut on_event = collect(&mut events);
            runner(
                provider,
                name,
                &server,
                &runs(),
                RunnerConfig::default(),
                20,
                false,
            )
            .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap()
        };
        assert_eq!(result.content, "fine", "{provider}");
        let retry = events
            .iter()
            .find(|(kind, _)| kind == "stream_retry")
            .unwrap_or_else(|| panic!("{provider}: a stream_retry event"));
        assert_eq!(retry.1["status"], json!(503), "{provider}");
        // the reply is of the second attempt: the failed one is counted as the first
        assert_eq!(retry.1["attempt"], json!(2), "{provider}");
        let retries = events.iter().filter(|(kind, _)| kind == "stream_retry");
        assert_eq!(retries.count(), 1, "{provider}");
        assert_eq!(server.requests().len(), 2, "{provider}");
        assert!(events.iter().any(|(kind, _)| kind == "token"), "{provider}");
    }
}

/// A clock whose waits never end; each cancels the run once it has begun.
#[derive(Debug)]
struct CancelsTheWait(tokio_util::sync::CancellationToken);

impl ish_models::RetryClock for CancelsTheWait {
    fn now(&self) -> std::time::SystemTime {
        std::time::SystemTime::now()
    }
    fn sleep(
        &self,
        _: std::time::Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.0.cancel();
        Box::pin(std::future::pending())
    }
    fn jitter(&self) -> f64 {
        0.0
    }
}

/// The wait a provider asks for is told before it begins, and a cancel ends it at once.
#[tokio::test]
async fn a_cancel_ends_the_wait_a_provider_asked_for() {
    let refused = Reply::text(429, "slow").with_header("retry-after", "120");
    let server = StubServer::start(vec![refused]).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let clock = Arc::new(CancelsTheWait(cancel.clone()));
    let transport = ish_models::TransportOptions::default().with_clock(clock);
    let model = model("openai_chat", "gpt-x", &server).with_transport_options(transport);
    let runner = CoreRunner::with_config(
        Arc::new(model),
        Vec::new(),
        20,
        ArtifactBarrierConfig::default(),
        RunnerConfig::default(),
    );
    let mut events = Vec::new();
    let result = {
        let mut on_event = collect(&mut events);
        let run = runner.run_with_history_streaming_cancellable(
            "t".into(),
            None,
            "go".into(),
            None,
            &mut on_event,
            cancel,
        );
        tokio::time::timeout(std::time::Duration::from_secs(60), run)
            .await
            .expect("the cancel ended the wait")
            .unwrap()
    };
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(server.request_count(), 1);
    let (_, told) = events
        .iter()
        .find(|(kind, _)| kind == "stream_retry")
        .expect("the wait was told");
    assert_eq!(told["delay_ms"], 120_000);
    assert_eq!(told["reason"], "HTTP 429: the provider asked to wait 120 s");
}

#[tokio::test]
async fn a_billed_failed_attempt_counts_in_tokens_and_cost() {
    for (provider, name) in PROVIDERS {
        // The first stream breaks after the provider reported its usage
        // (Responses reports usage only in its terminal event).
        let Some(broken) = broken_with_usage(provider) else {
            continue;
        };
        let server = StubServer::start(vec![broken, text(provider, "whole", 10)]).await;
        let config = RunnerConfig {
            prompt_cost_per_million_tokens: 1_000_000.0,
            completion_cost_per_million_tokens: 1_000_000.0,
            ..RunnerConfig::default()
        };
        let result = runner(provider, name, &server, &runs(), config, 20, false)
            .run("t".into(), None, "go".into())
            .await
            .unwrap();
        assert_eq!(result.content, "whole", "{provider}");
        let turn_tokens: u64 = result
            .model_usages
            .iter()
            .map(|u| u.prompt_tokens + u.completion_tokens)
            .sum();
        assert!(
            result.prompt_tokens + result.completion_tokens > turn_tokens,
            "{provider}: the failed attempt's tokens are in the totals"
        );
        // At 1 USD per token the total cost is the token total.
        let total = (result.prompt_tokens + result.completion_tokens) as f64;
        assert!(
            (result.total_cost_usd - total).abs() < 1e-6,
            "{provider}: cost {} vs tokens {}",
            result.total_cost_usd,
            total
        );
    }
}

#[tokio::test]
async fn reasoning_is_streamed_as_events() {
    for (provider, name) in [("openai_chat", "gpt-x"), ("anthropic", "claude-sonnet-4-5")] {
        let reply = if provider == "openai_chat" {
            chat_chunks(
                vec![
                    json!({"reasoning_content":"hmm"}),
                    json!({"content":"answer"}),
                ],
                "stop",
                Some(json!({"prompt_tokens":10,"completion_tokens":3})),
            )
        } else {
            Reply::sse(vec![
                sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}).to_string()),
                sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}).to_string()),
                sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}).to_string()),
                sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}).to_string()),
                sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":0}).to_string()),
                sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}).to_string()),
                sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}).to_string()),
                sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":1}).to_string()),
                sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}).to_string()),
                sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
            ])
        };
        let server = StubServer::start(vec![reply]).await;
        let mut events = Vec::new();
        {
            let mut on_event = collect(&mut events);
            runner(
                provider,
                name,
                &server,
                &runs(),
                RunnerConfig::default(),
                20,
                false,
            )
            .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap();
        }
        assert!(
            events
                .iter()
                .any(|(kind, data)| kind == "reasoning" && data == "hmm"),
            "{provider}"
        );
    }
}

#[tokio::test]
async fn a_context_overflow_compacts_and_retries_with_a_summary() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![
            tool_call(provider, "c1", "read", "{\"path\":\"a\"}", 20_000),
            tool_call(provider, "c2", "read", "{\"path\":\"b\"}", 20_100),
            overflow(),
            overflow(),
            text(provider, "## Summary\nread a and b", 5_000),
            text(provider, "all done", 6_000),
        ])
        .await;
        let mut events = Vec::new();
        let result = {
            let mut on_event = collect(&mut events);
            runner(
                provider,
                name,
                &server,
                &runs(),
                window(32_768, 1_024),
                20,
                false,
            )
            .run_with_history_streaming(
                "t".into(),
                Some("sys".into()),
                "the task".into(),
                None,
                &mut on_event,
            )
            .await
            .unwrap()
        };
        assert_eq!(result.content, "all done", "{provider}");
        assert!(
            events.iter().any(|(kind, _)| kind == "compaction"),
            "{provider}"
        );
        let last = body(&server, server.request_count() - 1);
        assert!(last.contains("read a and b"), "{provider}: {last}");
        assert!(last.contains("the task"), "{provider}");
    }
}

#[tokio::test]
async fn an_overflow_that_compaction_cannot_fix_ends_with_context_overflow() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start((0..12).map(|_| overflow()).collect()).await;
        let error = runner(
            provider,
            name,
            &server,
            &runs(),
            window(32_768, 1_024),
            20,
            false,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap_err();
        assert!(error.contains("context_overflow"), "{provider}: {error}");
    }
}

/// After a second overflow the history is compacted with no summary call and the request is sent once
/// more: the run goes on if that one fits, and ends `context_overflow` if it does not.
#[tokio::test]
async fn a_second_overflow_compacts_without_a_summary_call_and_retries_once() {
    for (provider, name) in PROVIDERS {
        for fits in [true, false] {
            // (each request the loop makes is refused twice: once, then with the reply limit cut)
            let mut replies = vec![
                tool_call(provider, "c1", "read", "{\"path\":\"a\"}", 20_000),
                tool_call(provider, "c2", "read", "{\"path\":\"b\"}", 20_100),
                overflow(),
                overflow(),
                text(provider, "## Summary\nread a and b", 5_000),
                overflow(),
                overflow(),
            ];
            replies.extend(if fits {
                vec![text(provider, "all done", 6_000)]
            } else {
                vec![overflow(), overflow()]
            });
            let requests = replies.len();
            let server = StubServer::start(replies).await;
            let mut events = Vec::new();
            let result = {
                let mut on_event = collect(&mut events);
                runner(
                    provider,
                    name,
                    &server,
                    &runs(),
                    window(32_768, 1_024),
                    20,
                    false,
                )
                .run_with_history_streaming(
                    "t".into(),
                    Some("sys".into()),
                    "the task".into(),
                    None,
                    &mut on_event,
                )
                .await
            };
            let kinds: Vec<&str> = events
                .iter()
                .filter(|(kind, _)| kind == "compaction")
                .filter_map(|(_, data)| data["kind"].as_str())
                .collect();
            assert_eq!(kinds, ["summary", "deterministic"], "{provider} {fits}");
            assert_eq!(server.request_count(), requests, "{provider} {fits}");
            match result {
                Ok(result) => {
                    assert!(fits, "{provider}: {}", result.content);
                    assert_eq!(result.content, "all done", "{provider}");
                }
                Err(error) => {
                    assert!(!fits, "{provider}: {error}");
                    assert!(error.contains("context_overflow"), "{provider}: {error}");
                }
            }
        }
    }
}

#[tokio::test]
async fn an_image_from_a_tool_is_stored_as_a_part_and_sent_back() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![
            tool_call(provider, "c1", "read", "{\"path\":\"pic.png\"}", 10),
            text(provider, "saw it", 10),
        ])
        .await;
        let result = runner(
            provider,
            name,
            &server,
            &runs(),
            RunnerConfig::default(),
            20,
            true,
        )
        .run("t".into(), None, "go".into())
        .await
        .unwrap();
        let tool = result.history.iter().find(|m| m.role == "tool").unwrap();
        assert!(
            tool.content
                .iter()
                .any(|part| matches!(part, MessagePart::Image { .. })),
            "{provider}"
        );
        assert!(body(&server, 1).contains(TINY_PNG), "{provider}");
    }
}

/// Plan B.6: a text-only model gets a note with the file and size, and so does the history, on
/// the path of one call and on that of several.
#[tokio::test]
async fn an_image_from_a_tool_is_a_note_for_a_text_only_model() {
    for (provider, name) in PROVIDERS {
        for calls in [
            &[("c1", "read", "{\"path\":\"a.png\"}")][..],
            &[
                ("c1", "read", "{\"path\":\"a.png\"}"),
                ("c2", "read", "{\"path\":\"b.png\"}"),
            ][..],
        ] {
            let server = StubServer::start(vec![
                calls_reply(provider, "", calls, 10, false),
                text(provider, "read them", 10),
            ])
            .await;
            let text_only = with_clock(
                model(provider, name, &server).with_images(Some(false)),
                &FakeClock::new(0.0),
            );
            let result = CoreRunner::with_config(
                Arc::new(text_only),
                vec![Arc::new(Reader {
                    runs: runs(),
                    with_image: true,
                })],
                20,
                ArtifactBarrierConfig::default(),
                RunnerConfig::default(),
            )
            .run("t".into(), None, "go".into())
            .await
            .unwrap();
            let images = result.history.iter().flat_map(|m| m.content.iter());
            let images = images.filter(|p| matches!(p, MessagePart::Image { .. }));
            assert_eq!(images.count(), 0, "{provider}");
            let tools: Vec<String> = result
                .history
                .iter()
                .filter(|m| m.role == "tool")
                .map(|m| format!("{:?}", m.content))
                .collect();
            assert_eq!(tools.len(), calls.len(), "{provider}");
            for (tool, file) in tools.iter().zip(["a.png", "b.png"]) {
                assert!(
                    tool.contains("image not shown: this model takes no images (image/png")
                        && tool.contains(&format!("file {file})")),
                    "{provider}: {tool}"
                );
            }
            assert!(!body(&server, 1).contains(TINY_PNG), "{provider}");
        }
    }
}

#[tokio::test]
async fn more_than_twenty_images_in_a_run_trigger_a_compaction() {
    for (provider, name) in PROVIDERS {
        let mut replies: Vec<Reply> = (0..21)
            .map(|i| {
                tool_call(
                    provider,
                    &format!("c{i}"),
                    "read",
                    &format!("{{\"path\":\"p{i}.png\"}}"),
                    10,
                )
            })
            .collect();
        replies.push(text(provider, "## Summary\nlooked at 21 images", 500));
        replies.push(text(provider, "done", 600));
        let server = StubServer::start(replies).await;
        let mut events = Vec::new();
        let result = {
            let mut on_event = collect(&mut events);
            runner(
                provider,
                name,
                &server,
                &runs(),
                window(32_768, 1_024),
                40,
                true,
            )
            .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap()
        };
        assert_eq!(result.content, "done", "{provider}");
        assert!(
            events.iter().any(|(kind, _)| kind == "compaction"),
            "{provider}"
        );
        // Twenty-one image results, then the summary call, then the answer.
        assert_eq!(server.request_count(), 23, "{provider}");
        let last = body(&server, 22);
        assert!(last.contains("looked at 21 images"), "{provider}");
        assert_eq!(
            last.matches(TINY_PNG).count(),
            10,
            "{provider}: the new prefix keeps the latest 10 images"
        );
        assert!(last.contains("image removed by compaction"), "{provider}");
    }
}

#[test]
fn history_images_past_twenty_or_twenty_megabytes_trigger_compaction() {
    use ish_engine::window_runtime::{images_over_limit, MAX_HISTORY_IMAGES};
    let image = |bytes: usize| {
        ChatMessage::with_parts(
            "tool",
            vec![MessagePart::image("image/png", "A".repeat(bytes))],
        )
    };
    let few: Vec<ChatMessage> = (0..MAX_HISTORY_IMAGES).map(|_| image(8)).collect();
    assert!(!images_over_limit(&few));
    let many: Vec<ChatMessage> = (0..=MAX_HISTORY_IMAGES).map(|_| image(8)).collect();
    assert!(images_over_limit(&many));
    assert!(images_over_limit(&[image(28 * 1024 * 1024)]));
    assert!(!images_over_limit(&[image(26 * 1024 * 1024)]));
}

/// `look` reads in the folder it works in; `save` writes what it is named, and takes a while.
struct InFolder {
    name: &'static str,
    did: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ToolBackend for InFolder {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "a file tool"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }))
    }
    fn read_only(&self) -> bool {
        self.name == "look"
    }
    fn declared_read_only(&self) -> bool {
        self.read_only()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn workspace(&self) -> Option<std::path::PathBuf> {
        (self.name == "look").then(|| std::env::temp_dir().join("work"))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        if self.name == "save" {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        self.did.lock().push(self.name.to_string());
        Ok("done".into())
    }
}

#[tokio::test]
async fn calls_that_name_one_file_in_two_ways_keep_their_order() {
    let absolute = std::env::temp_dir().join("work").join("a.txt");
    let save = json!({"path": absolute}).to_string();
    let (provider, name) = PROVIDERS[0];
    let calls = [
        ("c1", "save", save.as_str()),
        ("c2", "look", "{\"path\":\"./a.txt\"}"),
    ];
    let server = StubServer::start(vec![
        calls_reply(provider, "", &calls, 10, false),
        text(provider, "done", 10),
    ])
    .await;
    let did = runs();
    let tools = ["save", "look"].map(|name| {
        Arc::new(InFolder {
            name,
            did: did.clone(),
        }) as Arc<dyn ToolBackend>
    });
    CoreRunner::with_config(
        Arc::new(with_clock(
            model(provider, name, &server),
            &FakeClock::new(0.0),
        )),
        tools.to_vec(),
        20,
        ArtifactBarrierConfig::default(),
        RunnerConfig::default(),
    )
    .run("t".into(), None, "go".into())
    .await
    .unwrap();
    assert_eq!(*did.lock(), ["save", "look"]);
}

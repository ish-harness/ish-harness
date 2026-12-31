//! Streamed replies at their edges: events and characters split across network chunks, servers
//! that hold the connection open or leave out ids and indexes, error events in the middle of a
//! stream, and usage that arrives after the final content. All four protocols, through the stub
//! server.

mod common;
use common::*;
use ish_models::{ModelCallOptions, ModelError, ModelEvent, ModelReply};
use serde_json::{json, Value};
use std::time::Duration;

fn opts() -> ModelCallOptions {
    ModelCallOptions::default()
}

fn frame(event: Option<&str>, data: &Value) -> Vec<u8> {
    sse_frame(event, &data.to_string())
}

fn chat(delta: Value) -> Vec<u8> {
    frame(None, &json!({"choices":[{"delta":delta}]}))
}

fn chat_finish(reason: &str) -> Vec<u8> {
    frame(
        None,
        &json!({"choices":[{"delta":{},"finish_reason":reason}]}),
    )
}

fn chat_usage() -> Vec<u8> {
    frame(
        None,
        &json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3}}),
    )
}

fn done() -> Vec<u8> {
    sse_frame(None, "[DONE]")
}

/// A complete text reply of the provider's family, as frames.
fn complete_frames(provider: &str, text: &str) -> Vec<Vec<u8>> {
    match provider {
        "openai_chat" => vec![
            chat(json!({"content":text})),
            chat_finish("stop"),
            chat_usage(),
            done(),
        ],
        "anthropic" => vec![
            frame(
                Some("message_start"),
                &json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
            ),
            frame(
                Some("content_block_start"),
                &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            frame(
                Some("content_block_delta"),
                &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            ),
            frame(
                Some("content_block_stop"),
                &json!({"type":"content_block_stop","index":0}),
            ),
            frame(
                Some("message_delta"),
                &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
            ),
            frame(Some("message_stop"), &json!({"type":"message_stop"})),
        ],
        "openai_responses" => vec![
            frame(
                Some("response.output_text.delta"),
                &json!({"type":"response.output_text.delta","delta":text}),
            ),
            frame(
                Some("response.completed"),
                &json!({"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":4},"output":[]}}),
            ),
        ],
        _ => vec![frame(
            None,
            &json!({"candidates":[{"content":{"parts":[{"text":text}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":3}}),
        )],
    }
}

/// The first part of a reply: some text, no terminal event.
fn partial_text(provider: &str, text: &str) -> Vec<u8> {
    match provider {
        "openai_chat" => chat(json!({"content":text})),
        "anthropic" => [
            frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
            frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}})),
        ]
        .concat(),
        "openai_responses" => frame(Some("response.output_text.delta"), &json!({"type":"response.output_text.delta","delta":text})),
        _ => frame(None, &json!({"candidates":[{"content":{"parts":[{"text":text}]}}]})),
    }
}

/// An error event of the provider's family whose kind (type, code or status) is `kind`.
fn error_frame(provider: &str, kind: &str) -> Vec<u8> {
    match provider {
        "openai_chat" => frame(None, &json!({"error":{"message":"busy","code":kind}})),
        "anthropic" => frame(
            Some("error"),
            &json!({"type":"error","error":{"type":kind,"message":"busy"}}),
        ),
        "openai_responses" => frame(
            Some("error"),
            &json!({"type":"error","code":kind,"message":"busy"}),
        ),
        _ => frame(None, &json!({"error":{"message":"busy","status":kind}})),
    }
}

fn retries(events: &[ModelEvent]) -> Vec<u32> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Retry { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect()
}

fn texts(events: &[ModelEvent]) -> Vec<(u32, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Text { attempt, text } => Some((*attempt, text.clone())),
            _ => None,
        })
        .collect()
}

fn calls(reply: &ModelReply) -> Vec<(String, String, Value)> {
    reply
        .response
        .tool_calls
        .iter()
        .map(|call| (call.id.clone(), call.name.clone(), call.arguments.clone()))
        .collect()
}

fn is_generated_id(id: &str) -> bool {
    id.strip_prefix("call_")
        .is_some_and(|rest| rest.len() == 24 && rest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// The idle limit of the tests whose server holds the connection open after a complete reply.
const IDLE_LIMIT: f64 = 3.0;
/// How long such a server holds the connection before it sends more: far past the limit (the
/// client is gone by then).
const HELD: Duration = Duration::from_secs(60);

fn idle_model(
    provider: &str,
    name: &str,
    server: &StubServer,
    idle: f64,
) -> ish_models::ProviderModel {
    let transport = ish_models::TransportOptions {
        idle_timeout: Some(idle),
        ..Default::default()
    }
    .with_clock(FakeClock::new(0.0));
    model(provider, name, server).with_transport_options(transport)
}

// ----- the reply is complete once its terminal event arrived -----

#[tokio::test]
async fn a_complete_reply_is_kept_when_the_server_then_holds_the_connection_open() {
    for (provider, name) in PROVIDERS {
        // the whole reply in one write, so the only gap the idle limit can see is the one after
        // it (the limit is far above any scheduling delay between the head and that write); then
        // the connection is held open: a keep-alive comment long after the limit
        let chunks = vec![
            (complete_frames(provider, "whole").concat(), Duration::ZERO),
            (b": still here\n\n".to_vec(), HELD),
        ];
        let server = StubServer::start(vec![Reply::sse_slow(chunks)]).await;
        let m = idle_model(provider, name, &server, IDLE_LIMIT);
        let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
        let reply = result.unwrap_or_else(|error| panic!("{provider}: {error}"));
        assert_eq!(
            reply.response.content.as_deref(),
            Some("whole"),
            "{provider}"
        );
        assert_eq!(server.request_count(), 1, "{provider}: asked again");
        assert!(retries(&events).is_empty(), "{provider}");
    }
}

#[tokio::test]
async fn a_chat_reply_with_its_finish_reason_survives_an_idle_gap_before_done() {
    // the reply and its finish reason in one write; `[DONE]` only long after the idle limit
    let server = StubServer::start(vec![Reply::sse_slow(vec![
        (
            [chat(json!({"content":"whole"})), chat_finish("stop")].concat(),
            Duration::ZERO,
        ),
        (done(), HELD),
    ])])
    .await;
    let m = idle_model("openai_chat", "gpt-4.1", &server, IDLE_LIMIT);
    let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
    assert_eq!(result.unwrap().response.content.as_deref(), Some("whole"));
    assert_eq!(server.request_count(), 1);
    assert!(retries(&events).is_empty());
}

#[tokio::test]
async fn an_empty_chat_finish_reason_is_not_a_terminal_event() {
    let server = StubServer::start(vec![
        Reply::sse(vec![chat(json!({"content":"cut"})), chat_finish("")]),
        Reply::sse(complete_frames("openai_chat", "whole")),
    ])
    .await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
    assert_eq!(result.unwrap().response.content.as_deref(), Some("whole"));
    assert_eq!(server.request_count(), 2);
    assert_eq!(retries(&events), vec![1]);
}

#[tokio::test]
async fn a_stream_that_ends_without_its_terminal_event_is_never_a_complete_reply() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(
            (0..6)
                .map(|_| Reply::sse(vec![partial_text(provider, "cut")]))
                .collect(),
        )
        .await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
        assert!(
            matches!(result, Err(ModelError::BrokenStream(_))),
            "{provider}: {result:?}"
        );
        assert_eq!(server.request_count(), 6, "{provider}");
    }
}

// ----- usage after the final content -----

#[tokio::test]
async fn usage_sent_after_the_final_content_is_counted() {
    // Chat: the usage chunk follows the finish reason.
    let server = StubServer::start(vec![Reply::sse(complete_frames("openai_chat", "x"))]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(
        (
            reply.response.prompt_tokens,
            reply.response.completion_tokens
        ),
        (10, 3)
    );

    // Gemini: the finish reason first, the usage in a later chunk.
    let server = StubServer::start(vec![Reply::sse_slow(vec![
        (
            frame(
                None,
                &json!({"candidates":[{"content":{"parts":[{"text":"x"}]},"finishReason":"STOP"}]}),
            ),
            Duration::ZERO,
        ),
        (
            frame(
                None,
                &json!({"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}}),
            ),
            Duration::from_millis(50),
        ),
    ])])
    .await;
    let m = model("gemini", "gemini-2.5-flash", &server);
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(
        (
            reply.response.prompt_tokens,
            reply.response.completion_tokens
        ),
        (7, 2)
    );
}

// ----- the usage of failed attempts leaves with the error -----

/// Usage the provider reports before it fails (prompt 11, completion 4), in its own format,
/// followed by `error` frames.
fn usage_then(provider: &str, error: Vec<u8>) -> Reply {
    let usage = match provider {
        "openai_chat" => frame(
            None,
            &json!({"choices":[{"delta":{"content":"so far"}}],"usage":{"prompt_tokens":11,"completion_tokens":4}}),
        ),
        "anthropic" => frame(
            Some("message_start"),
            &json!({"type":"message_start","message":{"usage":{"input_tokens":11,"output_tokens":4}}}),
        ),
        // Responses reports usage only at the end: on the failed response itself
        "openai_responses" => Vec::new(),
        _ => frame(
            None,
            &json!({"candidates":[{"content":{"parts":[{"text":"so far"}]}}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":4}}),
        ),
    };
    Reply::sse(vec![usage, error])
}

fn failed_response(code: &str) -> Vec<u8> {
    frame(
        Some("response.failed"),
        &json!({"type":"response.failed","response":{"error":{"code":code,"message":"busy"},"usage":{"input_tokens":11,"output_tokens":4}}}),
    )
}

fn billed(error: &ModelError) -> Vec<(u32, u64, u64)> {
    error
        .failed_attempts()
        .iter()
        .map(|attempt| {
            (
                attempt.attempt,
                attempt.prompt_tokens,
                attempt.completion_tokens,
            )
        })
        .collect()
}

#[tokio::test]
async fn a_call_whose_attempts_all_fail_returns_the_usage_they_were_billed_for() {
    for (provider, name) in PROVIDERS {
        let error = || match provider {
            "openai_responses" => failed_response("server_error"),
            _ => error_frame(provider, "overloaded_error"),
        };
        let server =
            StubServer::start((0..6).map(|_| usage_then(provider, error())).collect()).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
        let error = result.expect_err(provider);
        assert!(
            matches!(
                error.cause(),
                ModelError::ProviderResponse { status: None, .. }
            ),
            "{provider}: {error:?}"
        );
        // every attempt, the last one included
        assert_eq!(
            billed(&error),
            (0..6).map(|attempt| (attempt, 11, 4)).collect::<Vec<_>>(),
            "{provider}"
        );
        assert_eq!(server.request_count(), 6, "{provider}");
    }
}

#[tokio::test]
async fn a_fatal_error_or_a_broken_stream_after_usage_carries_that_usage() {
    for (provider, name) in PROVIDERS {
        // one attempt that ends the call at once
        let fatal = match provider {
            "openai_responses" => failed_response("invalid_request_error"),
            _ => error_frame(provider, "invalid_request_error"),
        };
        let server = StubServer::start(vec![usage_then(provider, fatal)]).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let error = run(&m, &[user("hi")], &[], &opts())
            .await
            .0
            .expect_err(provider);
        assert_eq!(billed(&error), vec![(0, 11, 4)], "{provider}");
    }
    // a stream cut after its usage, on every attempt
    let cut = || {
        Reply::sse_broken(vec![frame(
            None,
            &json!({"choices":[{"delta":{"content":"so far"}}],"usage":{"prompt_tokens":11,"completion_tokens":4}}),
        )])
    };
    let server = StubServer::start((0..6).map(|_| cut()).collect()).await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert!(
        matches!(error.cause(), ModelError::BrokenStream(_)),
        "{error:?}"
    );
    assert_eq!(billed(&error).len(), 6);
    // the message is the failure's own
    assert!(
        error.to_string().starts_with("Model stream error:"),
        "{error}"
    );
}

#[tokio::test]
async fn a_cascade_carries_the_usage_its_failed_members_were_billed_for() {
    use ish_models::{ModelBackend, ModelCascade};
    use std::sync::Arc;
    let failing = StubServer::start(
        (0..6)
            .map(|_| {
                usage_then(
                    "openai_chat",
                    error_frame("openai_chat", "overloaded_error"),
                )
            })
            .collect(),
    )
    .await;
    let working = StubServer::start(vec![Reply::sse(complete_frames("openai_chat", "ok"))]).await;
    let cascade = ModelCascade {
        providers: vec![
            Arc::new(with_clock(
                model("openai_chat", "gpt-4.1", &failing),
                &FakeClock::new(0.0),
            )),
            Arc::new(with_clock(
                model("openai_chat", "gpt-4.1", &working),
                &FakeClock::new(0.0),
            )),
        ],
    };
    let mut announced = Vec::new();
    let reply = cascade
        .call(&[user("hi")], &[], None, &opts(), &mut |event| {
            if let ModelEvent::Retry { usage, .. } = event {
                announced.extend(usage);
            }
        })
        .await
        .unwrap();
    assert_eq!(reply.response.content.as_deref(), Some("ok"));
    assert_eq!(reply.failed_attempts.len(), 6);
    // A caller that drops the call has them from the events, each once.
    assert_eq!(announced, reply.failed_attempts);
    assert!(reply.failed_attempts.iter().all(|a| a.prompt_tokens == 11));
}

#[tokio::test]
async fn falling_over_to_the_next_cascade_member_is_a_new_attempt() {
    use ish_models::{ModelBackend, ModelCascade};
    use std::sync::Arc;
    // member 1: a fragment and an overload (retried by the member itself), then a fragment and
    // a request error that ends the member; member 2 answers
    let first = StubServer::start(vec![
        Reply::sse(vec![
            chat(json!({"content":"Hello wor"})),
            error_frame("openai_chat", "overloaded_error"),
        ]),
        Reply::sse(vec![
            chat(json!({"content":"Hello again wor"})),
            error_frame("openai_chat", "invalid_request_error"),
        ]),
    ])
    .await;
    let second =
        StubServer::start(vec![Reply::sse(complete_frames("openai_chat", "Hi there"))]).await;
    let cascade = ModelCascade {
        providers: vec![
            Arc::new(with_clock(
                model("openai_chat", "gpt-4.1", &first),
                &FakeClock::new(0.0),
            )),
            Arc::new(with_clock(
                model("openai_chat", "gpt-4.1", &second),
                &FakeClock::new(0.0),
            )),
        ],
    };
    let mut events = Vec::new();
    let reply = cascade
        .call(&[user("hi")], &[], None, &opts(), &mut |event| {
            events.push(event)
        })
        .await
        .unwrap();
    assert_eq!(reply.response.content.as_deref(), Some("Hi there"));
    assert_eq!(reply.attempt, 2);
    let seen: Vec<(String, u32)> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Text { attempt, text } => Some((text.clone(), *attempt)),
            ModelEvent::Retry { attempt, .. } => Some(("retry".to_string(), *attempt)),
            _ => None,
        })
        .collect();
    let expected: Vec<(String, u32)> = [
        ("Hello wor", 0),
        ("retry", 1),
        ("Hello again wor", 1),
        ("retry", 2),
        ("Hi there", 2),
    ]
    .into_iter()
    .map(|(text, attempt)| (text.to_string(), attempt))
    .collect();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn gemini_usage_in_a_chunk_after_the_finish_reason_is_counted_even_when_the_stream_then_idles(
) {
    // the finish reason alone, the usage in a separate later chunk, then the connection is held
    let server = StubServer::start(vec![Reply::sse_slow(vec![
        (
            frame(None, &json!({"candidates":[{"content":{"parts":[{"text":"x"}]},"finishReason":"STOP"}]})),
            Duration::ZERO,
        ),
        (
            frame(None, &json!({"candidates":[{"content":{"parts":[]}}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}})),
            Duration::from_millis(200),
        ),
        // held far past the idle limit, which is far past the wait for the usage
        (b": still here\n\n".to_vec(), Duration::from_secs(30)),
    ])])
    .await;
    let m = idle_model("gemini", "gemini-2.5-flash", &server, 3.0);
    let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
    let reply = result.unwrap();
    assert_eq!(
        (
            reply.response.prompt_tokens,
            reply.response.completion_tokens
        ),
        (7, 2)
    );
    assert_eq!(reply.response.content.as_deref(), Some("x"));
    assert_eq!(server.request_count(), 1);
    assert!(retries(&events).is_empty());
}

// ----- SSE framing -----

#[tokio::test]
async fn a_bare_carriage_return_ends_an_sse_line() {
    let body: Vec<u8> = complete_frames("openai_chat", "cr")
        .concat()
        .into_iter()
        .map(|byte| if byte == b'\n' { b'\r' } else { byte })
        .collect();
    let server = StubServer::start(vec![Reply::sse(vec![body])]).await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
    assert_eq!(result.unwrap().response.content.as_deref(), Some("cr"));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn a_crlf_split_between_chunks_is_one_line_end() {
    // Responses events named only by `event:`: a `\r` | `\n` split read as two line ends would
    // dispatch the name alone and lose it.
    let delta = json!({"delta":"named"}).to_string();
    let completed = json!({"response":{"output":[]}}).to_string();
    let parts: Vec<&[u8]> = vec![
        b"event: response.output_text.delta\r",
        b"\ndata: ",
        delta.as_bytes(),
        b"\r\n\r",
        b"\nevent: response.completed\r",
        b"\ndata: ",
        completed.as_bytes(),
        b"\r\n\r\n",
    ];
    let chunks = parts
        .into_iter()
        .map(|part| (part.to_vec(), Duration::from_millis(30)))
        .collect();
    let server = StubServer::start(vec![Reply::sse_slow(chunks)]).await;
    let m = with_clock(
        model("openai_responses", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
    assert_eq!(result.unwrap().response.content.as_deref(), Some("named"));
}

#[tokio::test]
async fn events_and_characters_split_across_chunks_arrive_whole() {
    for (provider, name) in PROVIDERS {
        let body = complete_frames(provider, "café ✓").concat();
        // cut inside every multi-byte character and inside the events
        let cuts: Vec<usize> = body
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte >= 0x80 && **byte < 0xC0)
            .map(|(index, _)| index)
            .chain([5, body.len() / 2])
            .collect();
        let mut cuts = cuts;
        cuts.sort_unstable();
        cuts.dedup();
        let mut chunks = Vec::new();
        let mut start = 0;
        for cut in cuts.into_iter().chain([body.len()]) {
            if cut > start {
                chunks.push((body[start..cut].to_vec(), Duration::from_millis(15)));
                start = cut;
            }
        }
        let server = StubServer::start(vec![Reply::sse_slow(chunks)]).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
        let reply = result.unwrap_or_else(|error| panic!("{provider}: {error}"));
        assert_eq!(
            reply.response.content.as_deref(),
            Some("café ✓"),
            "{provider}"
        );
    }
}

// ----- tool calls: split arguments, missing or repeated ids and indexes -----

#[tokio::test]
async fn tool_call_arguments_split_across_chunks_are_joined() {
    let split = |bytes: Vec<u8>| -> Vec<(Vec<u8>, Duration)> {
        let middle = bytes.len() / 2;
        vec![
            (bytes[..middle].to_vec(), Duration::ZERO),
            (bytes[middle..].to_vec(), Duration::from_millis(20)),
        ]
    };
    let cases: Vec<(&str, &str, Vec<Vec<u8>>)> = vec![
        (
            "openai_chat",
            "gpt-4.1",
            vec![
                chat(
                    json!({"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"f","arguments":"{\"x\":"}}]}),
                ),
                chat(json!({"tool_calls":[{"index":0,"function":{"arguments":"\"ab\"}"}}]})),
                chat_finish("tool_calls"),
                done(),
            ],
        ),
        (
            "anthropic",
            "claude-sonnet-4-5",
            vec![
                frame(
                    Some("content_block_start"),
                    &json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"f"}}),
                ),
                frame(
                    Some("content_block_delta"),
                    &json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}),
                ),
                frame(
                    Some("content_block_delta"),
                    &json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"ab\"}"}}),
                ),
                frame(
                    Some("content_block_stop"),
                    &json!({"type":"content_block_stop","index":0}),
                ),
                frame(
                    Some("message_delta"),
                    &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                ),
                frame(Some("message_stop"), &json!({"type":"message_stop"})),
            ],
        ),
        (
            "openai_responses",
            "gpt-4.1",
            vec![
                frame(
                    None,
                    &json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc1","call_id":"c1","name":"f"}}),
                ),
                frame(
                    None,
                    &json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"{\"x\":"}),
                ),
                frame(
                    None,
                    &json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"\"ab\"}"}),
                ),
                frame(
                    None,
                    &json!({"type":"response.completed","response":{"output":[]}}),
                ),
            ],
        ),
        (
            "gemini",
            "gemini-2.5-flash",
            vec![frame(
                None,
                &json!({"candidates":[{"content":{"parts":[{"functionCall":{"id":"c1","name":"f","args":{"x":"ab"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1}}),
            )],
        ),
    ];
    for (provider, name, frames) in cases {
        let chunks: Vec<_> = frames.into_iter().flat_map(split).collect();
        let server = StubServer::start(vec![Reply::sse_slow(chunks)]).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let (result, _) = run(&m, &[user("hi")], &[tool_def("f")], &opts()).await;
        let reply = result.unwrap_or_else(|error| panic!("{provider}: {error}"));
        assert_eq!(
            calls(&reply),
            vec![("c1".to_string(), "f".to_string(), json!({"x":"ab"}))],
            "{provider}"
        );
    }
}

#[tokio::test]
async fn chat_tool_call_fragments_without_index_in_separate_chunks_stay_separate_calls() {
    let server = StubServer::start(vec![Reply::sse(vec![
        chat(json!({"tool_calls":[{"id":"a","type":"function","function":{"name":"f","arguments":"{\"x\":"}}]})),
        chat(json!({"tool_calls":[{"function":{"arguments":"\"1\"}"}}]})),
        chat(json!({"tool_calls":[{"id":"b","type":"function","function":{"name":"g","arguments":""}}]})),
        chat(json!({"tool_calls":[{"function":{"arguments":"{\"x\":\"2\"}"}}]})),
        // no index and no id: a fragment that names a function starts a call
        chat(json!({"tool_calls":[{"type":"function","function":{"name":"h","arguments":"{}"}}]})),
        chat_finish("tool_calls"),
        done(),
    ])])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let tools = [tool_def("f"), tool_def("g"), tool_def("h")];
    let reply = run(&m, &[user("hi")], &tools, &opts()).await.0.unwrap();
    assert!(
        reply.malformed_tool_calls.is_empty(),
        "{:?}",
        reply.malformed_tool_calls
    );
    let found = calls(&reply);
    assert_eq!(
        found[..2],
        [
            ("a".to_string(), "f".to_string(), json!({"x":"1"})),
            ("b".to_string(), "g".to_string(), json!({"x":"2"})),
        ]
    );
    assert_eq!(found.len(), 3);
    assert_eq!((found[2].1.as_str(), &found[2].2), ("h", &json!({})));
    assert!(is_generated_id(&found[2].0), "{}", found[2].0);
}

#[tokio::test]
async fn chat_parallel_calls_with_a_reused_index_or_in_one_chunk_without_index_stay_separate() {
    let server = StubServer::start(vec![Reply::sse(vec![
        // a server that sends index 0 for every call
        chat(json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"f","arguments":"{\"x\":\"1\"}"}}]})),
        chat(json!({"tool_calls":[{"index":0,"id":"b","function":{"name":"f","arguments":"{\"x\":\"2\"}"}}]})),
        // two calls in one chunk, neither with an index
        chat(json!({"tool_calls":[
            {"id":"c","function":{"name":"g","arguments":"{}"}},
            {"id":"d","function":{"name":"g","arguments":"{}"}}
        ]})),
        chat_finish("tool_calls"),
        done(),
    ])])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[tool_def("f"), tool_def("g")], &opts())
        .await
        .0
        .unwrap();
    let ids: Vec<String> = calls(&reply).into_iter().map(|call| call.0).collect();
    assert_eq!(ids, ["a", "b", "c", "d"]);
    assert_eq!(reply.response.tool_calls[1].arguments, json!({"x":"2"}));
}

#[tokio::test]
async fn a_responses_call_item_without_an_id_is_one_call() {
    let item =
        json!({"type":"function_call","call_id":"c1","name":"f","arguments":"{\"x\":\"1\"}"});
    let server = StubServer::start(vec![Reply::sse(vec![
        frame(None, &json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"f","arguments":""}})),
        frame(None, &json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":\"1\"}"})),
        frame(None, &json!({"type":"response.output_item.done","output_index":0,"item":item})),
        frame(None, &json!({"type":"response.completed","response":{"output":[item]}})),
    ])])
    .await;
    let m = model("openai_responses", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[tool_def("f")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(
        calls(&reply),
        vec![("c1".to_string(), "f".to_string(), json!({"x":"1"}))]
    );
    assert!(reply.malformed_tool_calls.is_empty());
}

#[tokio::test]
async fn responses_parallel_calls_without_item_ids_keep_their_own_arguments() {
    let server = StubServer::start(vec![Reply::sse(vec![
        frame(None, &json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"f"}})),
        frame(None, &json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c2","name":"f"}})),
        frame(None, &json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":\"1\"}"})),
        frame(None, &json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"x\":\"2\"}"})),
        frame(None, &json!({"type":"response.completed","response":{"output":[]}})),
    ])])
    .await;
    let m = model("openai_responses", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[tool_def("f")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(
        calls(&reply),
        vec![
            ("c1".to_string(), "f".to_string(), json!({"x":"1"})),
            ("c2".to_string(), "f".to_string(), json!({"x":"2"})),
        ]
    );
}

/// A server may send a reply's text in its message item only, and it is then read from there, once.
#[tokio::test]
async fn responses_text_that_came_in_no_delta_is_read_from_the_message_item() {
    let message = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]});
    let delta = json!({"type":"response.output_text.delta","delta":"Hello"});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":message});
    let completed = json!({"type":"response.completed","response":{"output":[message]}});
    let bare = json!({"type":"response.completed","response":{"output":[]}});
    for events in [
        vec![&completed],
        vec![&done, &completed],
        vec![&done, &bare],
        vec![&delta, &done, &completed],
    ] {
        let server = StubServer::start(vec![Reply::sse(
            events.iter().map(|event| frame(None, event)).collect(),
        )])
        .await;
        let m = model("openai_responses", "gpt-4.1", &server);
        let (reply, emitted) = run(&m, &[user("hi")], &[], &opts()).await;
        let content = reply.unwrap().response.content;
        assert_eq!(content.as_deref(), Some("Hello"), "{events:?}");
        assert_eq!(texts(&emitted), [(0, "Hello".to_string())], "{events:?}");
    }
}

#[tokio::test]
async fn generated_tool_call_ids_never_repeat_across_turns() {
    let chat_reply = || {
        Reply::sse(vec![
            chat(json!({"tool_calls":[
                {"index":0,"function":{"name":"f","arguments":"{}"}},
                {"index":1,"function":{"name":"f","arguments":"{}"}}
            ]})),
            chat_finish("tool_calls"),
            done(),
        ])
    };
    let gemini_reply = || {
        Reply::sse(vec![frame(
            None,
            &json!({"candidates":[{"content":{"parts":[
                {"functionCall":{"name":"f","args":{}}},
                {"functionCall":{"name":"f","args":{}}}
            ]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1}}),
        )])
    };
    let anthropic_reply = || {
        Reply::sse(vec![
            frame(
                Some("content_block_start"),
                &json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"f"}}),
            ),
            frame(
                Some("content_block_stop"),
                &json!({"type":"content_block_stop","index":0}),
            ),
            frame(
                Some("content_block_start"),
                &json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"f"}}),
            ),
            frame(
                Some("content_block_stop"),
                &json!({"type":"content_block_stop","index":1}),
            ),
            frame(Some("message_stop"), &json!({"type":"message_stop"})),
        ])
    };
    let responses_reply = || {
        Reply::sse(vec![frame(
            None,
            &json!({"type":"response.completed","response":{"output":[
                {"type":"function_call","name":"f","arguments":"{}"},
                {"type":"function_call","name":"f","arguments":"{}"}
            ]}}),
        )])
    };
    type MakeReply = Box<dyn Fn() -> Reply>;
    let cases: Vec<(&str, &str, MakeReply)> = vec![
        ("openai_chat", "gpt-4.1", Box::new(chat_reply)),
        ("gemini", "gemini-2.5-flash", Box::new(gemini_reply)),
        ("anthropic", "claude-sonnet-4-5", Box::new(anthropic_reply)),
        ("openai_responses", "gpt-4.1", Box::new(responses_reply)),
    ];
    for (provider, name, reply) in cases {
        let server = StubServer::start(vec![reply(), reply()]).await;
        let m = model(provider, name, &server);
        let mut ids = Vec::new();
        for _turn in 0..2 {
            let found = run(&m, &[user("hi")], &[tool_def("f")], &opts())
                .await
                .0
                .unwrap();
            assert_eq!(found.response.tool_calls.len(), 2, "{provider}");
            ids.extend(found.response.tool_calls.into_iter().map(|call| call.id));
        }
        assert!(
            ids.iter().all(|id| is_generated_id(id)),
            "{provider}: {ids:?}"
        );
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 4, "{provider}: {ids:?}");
    }
}

#[tokio::test]
async fn tool_calls_written_as_text_get_ids_that_never_repeat_across_turns() {
    let text = r#"<tool_call>{"name":"f","arguments":{"x":"1"}}</tool_call>"#;
    let server = StubServer::start(vec![chat_stop(text), chat_stop(text)]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let mut ids = Vec::new();
    for _turn in 0..2 {
        let reply = run(&m, &[user("hi")], &[tool_def("f")], &opts())
            .await
            .0
            .unwrap();
        assert_eq!(reply.response.tool_calls.len(), 1);
        ids.push(reply.response.tool_calls[0].id.clone());
    }
    assert!(ids.iter().all(|id| is_generated_id(id)), "{ids:?}");
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn a_tool_call_id_repeated_within_one_reply_is_replaced() {
    let server = StubServer::start(vec![Reply::sse(vec![
        chat(json!({"tool_calls":[
            {"index":0,"id":"same","function":{"name":"f","arguments":"{\"x\":\"1\"}"}},
            {"index":1,"id":"same","function":{"name":"f","arguments":"{\"x\":\"2\"}"}}
        ]})),
        chat_finish("tool_calls"),
        done(),
    ])])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[tool_def("f")], &opts())
        .await
        .0
        .unwrap();
    let found = calls(&reply);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].0, "same");
    assert!(is_generated_id(&found[1].0), "{}", found[1].0);
    assert_eq!(found[1].2, json!({"x":"2"}));
}

// ----- error events in the middle of a stream -----

#[tokio::test]
async fn a_mid_stream_overload_is_retried_the_same_way_by_every_protocol() {
    for (provider, name) in PROVIDERS {
        for kind in [
            "overloaded_error",
            "server_error",
            "rate_limit_exceeded",
            "UNAVAILABLE",
            "503",
        ] {
            let first = Reply::sse(vec![
                partial_text(provider, "partial"),
                error_frame(provider, kind),
            ]);
            let server =
                StubServer::start(vec![first, Reply::sse(complete_frames(provider, "whole"))])
                    .await;
            let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
            let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
            let reply = result.unwrap_or_else(|error| panic!("{provider} {kind}: {error}"));
            // the reply holds only the retried attempt's text; the delivered chunk is marked as
            // the failed attempt's and a retry event separates the two
            assert_eq!(
                reply.response.content.as_deref(),
                Some("whole"),
                "{provider} {kind}"
            );
            assert_eq!(reply.attempt, 1, "{provider} {kind}");
            assert_eq!(
                texts(&events),
                vec![(0, "partial".to_string()), (1, "whole".to_string())],
                "{provider} {kind}"
            );
            assert_eq!(retries(&events), vec![1], "{provider} {kind}");
            let retry_at = events
                .iter()
                .position(|event| matches!(event, ModelEvent::Retry { .. }))
                .unwrap();
            let whole_at = events
                .iter()
                .position(|event| matches!(event, ModelEvent::Text { attempt: 1, .. }))
                .unwrap();
            assert!(retry_at < whole_at, "{provider} {kind}");
        }
    }
}

#[tokio::test]
async fn a_mid_stream_request_error_ends_the_call_in_every_protocol() {
    for (provider, name) in PROVIDERS {
        for kind in ["invalid_request_error", "INVALID_ARGUMENT", "400"] {
            let first = Reply::sse(vec![
                partial_text(provider, "partial"),
                error_frame(provider, kind),
            ]);
            let server =
                StubServer::start(vec![first, Reply::sse(complete_frames(provider, "whole"))])
                    .await;
            let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
            let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
            assert!(
                matches!(
                    result,
                    Err(ModelError::ProviderResponse { status: None, .. })
                ),
                "{provider} {kind}: {result:?}"
            );
            assert_eq!(server.request_count(), 1, "{provider} {kind}");
        }
    }
}

#[tokio::test]
async fn a_tool_call_from_a_failed_attempt_is_not_in_the_retried_reply() {
    let server = StubServer::start(vec![
        Reply::sse(vec![
            chat(json!({"tool_calls":[{"index":0,"id":"early","function":{"name":"f","arguments":"{}"}}]})),
            frame(None, &json!({"error":{"type":"overloaded_error","message":"busy"}})),
        ]),
        Reply::sse(vec![
            chat(json!({"tool_calls":[{"index":0,"id":"late","function":{"name":"f","arguments":"{\"x\":\"2\"}"}}]})),
            chat_finish("tool_calls"),
            done(),
        ]),
    ])
    .await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let reply = run(&m, &[user("hi")], &[tool_def("f")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(
        calls(&reply),
        vec![("late".to_string(), "f".to_string(), json!({"x":"2"}))]
    );
}

#[tokio::test]
async fn done_without_a_finish_reason_ends_a_whole_reply_but_not_a_cut_tool_call() {
    // text: the reply stands
    let server = StubServer::start(vec![Reply::sse(vec![
        chat(json!({"content":"hello"})),
        done(),
    ])])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(reply.response.content.as_deref(), Some("hello"));
    // a whole tool call: the reply stands
    let server = StubServer::start(vec![Reply::sse(vec![
        chat(
            json!({"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]}),
        ),
        done(),
    ])])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(
        calls(&reply),
        vec![(
            "call_1".to_string(),
            "read".to_string(),
            json!({"path":"a"})
        )]
    );
    assert_eq!(server.request_count(), 1);
    // a tool call cut by `[DONE]`: a broken stream, retried, never run
    let cut = Reply::sse(vec![
        chat(
            json!({"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"pa"}}]}),
        ),
        done(),
    ]);
    let server = StubServer::start(vec![cut, chat_stop("fine")]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let (result, events) = run(&m, &[user("hi")], &[tool_def("read")], &opts()).await;
    let reply = result.unwrap();
    assert!(reply.response.tool_calls.is_empty());
    assert_eq!(reply.response.content.as_deref(), Some("fine"));
    assert_eq!(server.request_count(), 2);
    assert!(events
        .iter()
        .any(|event| matches!(event, ModelEvent::Retry { .. })));
}

#[tokio::test]
async fn a_later_cascade_members_billed_attempt_is_announced_at_the_switch() {
    use ish_models::{ModelBackend, ModelCascade};
    use std::sync::Arc;
    let refused = StubServer::start(vec![Reply::status_only(401)]).await;
    let billed_failure = StubServer::start(vec![usage_then(
        "openai_chat",
        error_frame("openai_chat", "invalid_request_error"),
    )])
    .await;
    let working = StubServer::start(vec![Reply::sse(complete_frames("openai_chat", "ok"))]).await;
    let member = |server: &StubServer| -> Arc<dyn ModelBackend> {
        Arc::new(with_clock(
            model("openai_chat", "gpt-4.1", server),
            &FakeClock::new(0.0),
        ))
    };
    let cascade = ModelCascade {
        providers: vec![member(&refused), member(&billed_failure), member(&working)],
    };
    let mut announced = Vec::new();
    let reply = cascade
        .call(&[user("hi")], &[], None, &opts(), &mut |event| {
            if let ModelEvent::Retry { usage, .. } = event {
                announced.extend(usage);
            }
        })
        .await
        .unwrap();
    assert_eq!(reply.failed_attempts.len(), 1);
    assert_eq!(reply.failed_attempts[0].attempt, 1);
    assert_eq!(announced, reply.failed_attempts);
}

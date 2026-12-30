//! Reasoning replay, effort mapping, thinking budgets, caching and image placement on the wire.

mod common;
use common::*;
use ish_data_plane::types::{ChatMessage, MessagePart};
use ish_models::{CallKind, ModelCallOptions, ModelError, ModelEvent, ModelReply, PromptCount};
use serde_json::{json, Value};

fn opts() -> ModelCallOptions {
    ModelCallOptions::default()
}

/// The assistant message a loop would store for a reply.
fn assistant_of(reply: &ModelReply) -> ChatMessage {
    let mut message = ChatMessage::with_parts("assistant", reply.assistant_parts());
    if !reply.response.tool_calls.is_empty() {
        message.tool_calls = Some(reply.response.tool_calls.clone());
    }
    message
}

fn history_after(reply: &ModelReply) -> Vec<ChatMessage> {
    let mut history = vec![user("go"), assistant_of(reply)];
    for call in &reply.response.tool_calls {
        history.push(ChatMessage::tool(
            "result",
            call.id.clone(),
            Some(call.name.clone()),
        ));
    }
    history.push(user("next"));
    history
}

#[tokio::test]
async fn chat_reasoning_and_reasoning_content_come_back_in_the_field_they_came_in() {
    for field in ["reasoning", "reasoning_content"] {
        let server = StubServer::start(vec![
            chat_chunks(
                vec![
                    json!({field:"think "}),
                    json!({field:"more"}),
                    json!({"content":"answer"}),
                ],
                "stop",
                None,
            ),
            chat_stop("again"),
        ])
        .await;
        let m = model("openai_chat", "any-model", &server);
        let reply = run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        assert!(reply.has_reasoning());
        run(&m, &history_after(&reply), &[], &opts())
            .await
            .0
            .unwrap();
        let second = server.requests()[1].json();
        let assistant = &second["messages"][1];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant[field], json!("think more"), "{field}");
        let other = if field == "reasoning" {
            "reasoning_content"
        } else {
            "reasoning"
        };
        assert!(assistant.get(other).is_none());
    }
}

#[tokio::test]
async fn chat_reasoning_details_fragments_are_assembled_by_index_and_sent_back_in_the_same_shape() {
    let server = StubServer::start(vec![
        chat_chunks(
            vec![
                json!({"reasoning_details":[{"index":0,"type":"reasoning.text","text":"alpha "}]}),
                json!({"reasoning_details":[{"index":1,"type":"reasoning.encrypted","data":"abc"}]}),
                json!({"reasoning_details":[{"index":0,"text":"beta","signature":"sig"}]}),
                json!({"tool_calls":[
                    {"index":0,"id":"a","function":{"name":"read","arguments":"{}"}},
                    {"index":1,"id":"b","function":{"name":"read","arguments":"{}"}}]}),
            ],
            "tool_calls",
            None,
        ),
        chat_stop("done"),
    ])
    .await;
    let m = model("openai_chat", "any-model", &server);
    let reply = run(&m, &[user("go")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(reply.response.tool_calls.len(), 2);
    run(&m, &history_after(&reply), &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let details = &server.requests()[1].json()["messages"][1]["reasoning_details"];
    assert_eq!(
        details,
        &json!([
            {"index":0,"type":"reasoning.text","text":"alpha beta","signature":"sig"},
            {"index":1,"type":"reasoning.encrypted","data":"abc"}
        ])
    );
    assert_eq!(
        server.requests()[1].json()["messages"][1]["tool_calls"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn preserve_thinking_on_and_off_give_the_two_request_shapes() {
    for on in [false, true] {
        let server = StubServer::start(vec![chat_stop("x")]).await;
        let m = model("openai_chat", "qwen", &server).with_preserve_thinking(on);
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        if on {
            assert_eq!(
                body["chat_template_kwargs"],
                json!({"preserve_thinking": true})
            );
        } else {
            assert!(body.get("chat_template_kwargs").is_none());
        }
    }
}

#[tokio::test]
async fn responses_encrypted_reasoning_items_go_back_in_order_with_the_function_calls() {
    let item = json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"why"}],"encrypted_content":"ENC"});
    let reply = Reply::sse(vec![
        sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","item":item}).to_string()),
        sse_frame(Some("response.output_item.added"), &json!({"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read"}}).to_string()),
        sse_frame(Some("response.function_call_arguments.delta"), &json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"x\":\"1\"}"}).to_string()),
        sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":"{\"x\":\"1\"}"}}).to_string()),
        sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":7,"output_tokens_details":{"reasoning_tokens":3}},"output":[]}}).to_string()),
    ]);
    let server = StubServer::start(vec![reply, responses_stop("fin")]).await;
    let m = model("openai_responses", "gpt-5", &server);
    let r = run(&m, &[user("go")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(r.response.reasoning_tokens, 3);
    assert_eq!(r.response.tool_calls[0].id, "call_1");
    run(&m, &history_after(&r), &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let requests = server.requests();
    assert_eq!(
        requests[0].json()["include"],
        json!(["reasoning.encrypted_content"])
    );
    let input = requests[1].json()["input"].clone();
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1], item);
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[3]["type"], "function_call_output");
}

#[tokio::test]
async fn anthropic_thinking_blocks_with_signatures_go_back_first_and_thinking_is_requested() {
    let reply = Reply::sse(vec![
        sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}).to_string()),
        sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}).to_string()),
        sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}).to_string()),
        sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}).to_string()),
        sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":0}).to_string()),
        sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"RED"}}).to_string()),
        sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":1}).to_string()),
        sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu_1","name":"read","input":{}}}).to_string()),
        sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"x\":\"1\"}"}}).to_string()),
        sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":2}).to_string()),
        sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}).to_string()),
        sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
    ]);
    let server = StubServer::start(vec![reply, anthropic_stop("fin")]).await;
    let m =
        model("anthropic", "claude-sonnet-5-5", &server).with_reasoning_effort(Some("high".into()));
    let r = run(&m, &[user("go")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(r.response.reasoning_tokens, 0);
    assert_eq!(r.reasoning.len(), 2);
    run(&m, &history_after(&r), &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let requests = server.requests();
    let first = requests[0].json();
    assert_eq!(
        first["thinking"],
        json!({"type":"adaptive","display":"summarized"})
    );
    assert_eq!(first["output_config"], json!({"effort":"high"}));
    // the tool-use turn's thinking is sent again on the follow-up request
    assert_eq!(
        requests[1].json()["thinking"],
        json!({"type":"adaptive","display":"summarized"})
    );
    let assistant = &requests[1].json()["messages"][1];
    assert_eq!(
        assistant["content"][0],
        json!({"type":"thinking","thinking":"hmm","signature":"SIG"})
    );
    assert_eq!(
        assistant["content"][1],
        json!({"type":"redacted_thinking","data":"RED"})
    );
    assert_eq!(assistant["content"][2]["type"], "tool_use");
}

#[tokio::test]
async fn gemini_thought_parts_and_signatures_are_sent_back_unchanged_and_thought_tokens_counted_twice(
) {
    let reply = Reply::sse(vec![
        sse_frame(None, &json!({"candidates":[{"content":{"parts":[{"text":"let me ","thought":true}]}}]}).to_string()),
        sse_frame(None, &json!({"candidates":[{"content":{"parts":[{"text":"think","thought":true,"thoughtSignature":"S1"}]}}]}).to_string()),
        sse_frame(None, &json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"x":"1"}},"thoughtSignature":"S2"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":6}}).to_string()),
    ]);
    let server = StubServer::start(vec![reply, gemini_stop("fin")]).await;
    let m = model("gemini", "gemini-2.5-flash", &server);
    let r = run(&m, &[user("go")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(r.response.completion_tokens, 10);
    assert_eq!(r.response.reasoning_tokens, 6);
    run(&m, &history_after(&r), &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let model_turn = server.requests()[1].json()["contents"][1].clone();
    assert_eq!(model_turn["role"], "model");
    assert_eq!(
        model_turn["parts"][0],
        json!({"text":"let me think","thought":true,"thoughtSignature":"S1"})
    );
    assert_eq!(model_turn["parts"][1]["functionCall"]["name"], "read");
    assert_eq!(model_turn["parts"][1]["thoughtSignature"], "S2");
}

#[tokio::test]
async fn reasoning_tokens_are_reported_for_chat() {
    let server = StubServer::start(vec![chat_chunks(
        vec![json!({"content":"x"})],
        "stop",
        Some(json!({"prompt_tokens":10,"completion_tokens":20,"completion_tokens_details":{"reasoning_tokens":12},"prompt_tokens_details":{"cached_tokens":4}})),
    )])
    .await;
    let m = model("openai_chat", "m", &server);
    let r = run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
    assert_eq!(r.response.reasoning_tokens, 12);
    assert_eq!(r.response.cached_prompt_tokens, 4);
}

#[tokio::test]
async fn effort_maps_per_provider_and_is_present_on_retry_and_summary_calls() {
    // Chat and Responses pass every string through; default sends none
    for (provider, field) in [
        ("openai_chat", "reasoning_effort"),
        ("openai_responses", "reasoning"),
    ] {
        for effort in ["minimal", "xhigh", "extreme", "none"] {
            let server = StubServer::start(vec![ok_for(provider, "x")]).await;
            let m = model(provider, "gpt-5", &server).with_reasoning_effort(Some(effort.into()));
            run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
            let body = server.requests()[0].json();
            let sent = if provider == "openai_chat" {
                body[field].clone()
            } else {
                body[field]["effort"].clone()
            };
            assert_eq!(sent, json!(effort));
        }
        let server = StubServer::start(vec![ok_for(provider, "x")]).await;
        let m = model(provider, "gpt-5", &server).with_reasoning_effort(Some("default".into()));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        assert!(server.requests()[0].json().get(field).is_none());
    }
    // Anthropic with adaptive thinking: the effort level, minimal -> low, and nothing for default
    // (and for none/off on a model that thinks only when asked)
    for (effort, level) in [
        ("minimal", Some("low")),
        ("low", Some("low")),
        ("medium", Some("medium")),
        ("high", Some("high")),
        ("xhigh", Some("xhigh")),
        ("max", Some("max")),
        ("default", None),
        ("none", None),
        ("off", None),
    ] {
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", "claude-opus-4-7", &server)
            .with_reasoning_effort(Some(effort.into()))
            .with_max_output_tokens(Some(64_000));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        match level {
            Some(level) => {
                assert_eq!(
                    body["thinking"],
                    json!({"type":"adaptive","display":"summarized"}),
                    "{effort}"
                );
                assert_eq!(body["output_config"], json!({"effort":level}), "{effort}");
            }
            None => {
                assert!(body.get("thinking").is_none(), "{effort}");
                assert!(body.get("output_config").is_none(), "{effort}");
            }
        }
    }
    // Anthropic with budgets: minimal -> low budget, xhigh/max -> high budget, default none
    for (effort, budget) in [
        ("minimal", Some(4096)),
        ("low", Some(4096)),
        ("medium", Some(16_384)),
        ("high", Some(32_768)),
        ("xhigh", Some(32_768)),
        ("max", Some(32_768)),
        ("default", None),
        ("none", None),
        ("off", None),
    ] {
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", "claude-haiku-4-5", &server)
            .with_reasoning_effort(Some(effort.into()))
            .with_max_output_tokens(Some(64_000));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        assert!(body.get("output_config").is_none(), "{effort}");
        match budget {
            Some(b) => assert_eq!(
                body["thinking"],
                json!({"type":"enabled","budget_tokens":b,"display":"summarized"}),
                "{effort}"
            ),
            None => assert!(body.get("thinking").is_none(), "{effort}"),
        }
    }
    // Gemini: level on 3-family, budget on 2.x
    let server = StubServer::start(vec![gemini_stop("x")]).await;
    let m = model("gemini", "gemini-3-flash-preview", &server)
        .with_reasoning_effort(Some("xhigh".into()));
    run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
    assert_eq!(
        server.requests()[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "high"
    );
    for (effort, level) in [("minimal", "low"), ("medium", "medium"), ("max", "high")] {
        let server = StubServer::start(vec![gemini_stop("x")]).await;
        let m = model("gemini", "gemini-3-flash-preview", &server)
            .with_reasoning_effort(Some(effort.into()));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        assert_eq!(
            server.requests()[0].json()["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            level
        );
    }
    // effort off turns thinking off where the model allows it (2.5 Flash and Flash-Lite), sends
    // nothing where it cannot (2.5 Pro), and asks a level model, which always thinks, for its
    // lowest level
    for (name, expected) in [
        ("gemini-2.5-flash", Some(json!({"thinkingBudget": 0}))),
        ("gemini-2.5-flash-lite", Some(json!({"thinkingBudget": 0}))),
        ("gemini-2.5-pro", None),
        (
            "gemini-3-flash-preview",
            Some(json!({"thinkingLevel": "minimal"})),
        ),
        (
            "gemini-3.6-flash",
            Some(json!({"thinkingLevel": "minimal"})),
        ),
        ("gemini-3.8-flash", Some(json!({"thinkingLevel": "low"}))),
        (
            "gemini-3.1-pro-preview",
            Some(json!({"thinkingLevel": "low"})),
        ),
    ] {
        for effort in ["none", "off"] {
            let server = StubServer::start(vec![gemini_stop("x")]).await;
            let m = model("gemini", name, &server).with_reasoning_effort(Some(effort.into()));
            run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
            let config = server.requests()[0].json()["generationConfig"]["thinkingConfig"].clone();
            match &expected {
                Some(expected) => assert_eq!(&config, expected, "{name} {effort}"),
                None => assert!(config.is_null(), "{name} {effort}: {config}"),
            }
        }
    }
    // default: no thinking configuration, on a level model and on a budget model
    for name in [
        "gemini-3-flash-preview",
        "gemini-3.1-pro-preview",
        "gemini-2.5-flash",
        "gemini-2.5-flash-lite",
        "gemini-2.5-pro",
    ] {
        let server = StubServer::start(vec![gemini_stop("x")]).await;
        let m = model("gemini", name, &server).with_reasoning_effort(Some("default".into()));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        let config = &body["generationConfig"]["thinkingConfig"];
        assert!(config.is_null(), "{name}: {config}");
    }
    // a 4,096 reply limit at high gives thinkingBudget 3,072
    let server = StubServer::start(vec![gemini_stop("x")]).await;
    let m = model("gemini", "gemini-2.5-flash", &server)
        .with_reasoning_effort(Some("high".into()))
        .with_max_output_tokens(Some(4096));
    run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
    assert_eq!(
        server.requests()[0].json()["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        json!(3072)
    );
    // a reply limit below 2,048: no thinking and a warning
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m = model("anthropic", "claude-sonnet-5-5", &server)
        .with_reasoning_effort(Some("high".into()))
        .with_max_output_tokens(Some(1500));
    let (result, events) = run(&m, &[user("go")], &[], &opts()).await;
    result.unwrap();
    assert!(server.requests()[0].json().get("thinking").is_none());
    assert!(events
        .iter()
        .any(|event| matches!(event, ModelEvent::Warning(w) if w.code == "thinking_skipped")));
    // effort stays on every attempt of a retried call
    let server = StubServer::start(vec![Reply::text(503, "x"), anthropic_stop("x")]).await;
    let m = with_clock(
        model("anthropic", "claude-sonnet-5-5", &server)
            .with_reasoning_effort(Some("medium".into()))
            .with_max_output_tokens(Some(20_000)),
        &FakeClock::new(0.0),
    );
    run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
    for request in server.requests() {
        assert_eq!(
            request.json()["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(request.json()["output_config"], json!({"effort":"medium"}));
    }
}

#[tokio::test]
async fn summary_calls_cap_the_budget_skip_the_clamp_and_send_limit_s_plus_budget() {
    for s in [512_u32, 4096] {
        let options = ModelCallOptions {
            kind: CallKind::Summary,
            summary_text_tokens: s,
            ..Default::default()
        };
        // Anthropic with adaptive thinking: effort low, limit S + 4,096 (thinking shares it)
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", "claude-sonnet-5-5", &server)
            .with_reasoning_effort(Some("high".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(
            body["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(body["output_config"], json!({"effort":"low"}));
        assert_eq!(body["max_tokens"], json!(s + 4096));
        // Anthropic with budgets
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", "claude-haiku-4-5", &server)
            .with_reasoning_effort(Some("high".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(
            body["thinking"],
            json!({"type":"enabled","budget_tokens":4096,"display":"summarized"})
        );
        assert_eq!(body["max_tokens"], json!(s + 4096));
        // Gemini with a numeric budget
        let server = StubServer::start(vec![gemini_stop("x")]).await;
        let m = model("gemini", "gemini-2.5-flash", &server)
            .with_reasoning_effort(Some("medium".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(4096)
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], json!(s + 4096));
        // Gemini level model: low, limit S + 0
        let server = StubServer::start(vec![gemini_stop("x")]).await;
        let m = model("gemini", "gemini-3-flash-preview", &server)
            .with_reasoning_effort(Some("high".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "low"
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], json!(s));
        // Chat: 4,096 added when an effort other than none is sent
        let server = StubServer::start(vec![chat_stop("x")]).await;
        let m = model("openai_chat", "gpt-5", &server).with_reasoning_effort(Some("low".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        assert_eq!(
            server.requests()[0].json()["max_completion_tokens"],
            json!(s + 4096)
        );
        let server = StubServer::start(vec![chat_stop("x")]).await;
        let m = model("openai_chat", "gpt-5", &server).with_reasoning_effort(Some("none".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        assert_eq!(
            server.requests()[0].json()["max_completion_tokens"],
            json!(s)
        );
    }
    // bounded by W - C of that call
    let options = ModelCallOptions {
        kind: CallKind::Summary,
        summary_text_tokens: 4096,
        context_window: Some(32_768),
        prompt: Some(PromptCount {
            tokens: 26_000,
            reported: true,
        }),
        ..Default::default()
    };
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m =
        model("anthropic", "claude-haiku-4-5", &server).with_reasoning_effort(Some("high".into()));
    run(&m, &[user("sum")], &[], &options).await.0.unwrap();
    let body = server.requests()[0].json();
    assert_eq!(body["max_tokens"], json!(6768));
    assert_eq!(body["thinking"]["budget_tokens"], json!(4096));
    // a room between S and S + b: the budget stays below the max_tokens actually sent
    let options = ModelCallOptions {
        kind: CallKind::Summary,
        summary_text_tokens: 512,
        context_window: Some(32_768),
        prompt: Some(PromptCount {
            tokens: 29_768,
            reported: true,
        }),
        ..Default::default()
    };
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m =
        model("anthropic", "claude-haiku-4-5", &server).with_reasoning_effort(Some("high".into()));
    run(&m, &[user("sum")], &[], &options).await.0.unwrap();
    let body = server.requests()[0].json();
    assert_eq!(body["max_tokens"], json!(3000));
    assert_eq!(body["thinking"]["budget_tokens"], json!(2488));
}

/// One request per Anthropic model family, compared whole: which `thinking` shape and fields each
/// model takes comes from the model table.
#[tokio::test]
async fn anthropic_request_bodies_per_model_family() {
    let messages = json!([{"role":"user","content":[
        {"type":"text","text":"go","cache_control":{"type":"ephemeral"}}
    ]}]);
    for (name, effort, thinking, output_config, max_tokens) in [
        // Claude 4.7 and later: adaptive, every level
        (
            "claude-opus-5-5",
            "xhigh",
            json!({"type":"adaptive","display":"summarized"}),
            Some(json!({"effort":"xhigh"})),
            64_000,
        ),
        (
            "claude-fable-5-2",
            "max",
            json!({"type":"adaptive","display":"summarized"}),
            Some(json!({"effort":"max"})),
            64_000,
        ),
        (
            "claude-opus-4-7",
            "minimal",
            json!({"type":"adaptive","display":"summarized"}),
            Some(json!({"effort":"low"})),
            64_000,
        ),
        // Claude 4.6: adaptive without xhigh
        (
            "claude-sonnet-4-6",
            "xhigh",
            json!({"type":"adaptive","display":"summarized"}),
            Some(json!({"effort":"high"})),
            64_000,
        ),
        // Claude Mythos Preview: adaptive without xhigh
        (
            "claude-mythos-preview",
            "xhigh",
            json!({"type":"adaptive","display":"summarized"}),
            Some(json!({"effort":"high"})),
            64_000,
        ),
        // a name the table does not know: adaptive
        (
            "claude-unknown-9",
            "medium",
            json!({"type":"adaptive","display":"summarized"}),
            Some(json!({"effort":"medium"})),
            64_000,
        ),
        // no adaptive thinking: a budget below max_tokens (the first request of a 200K window
        // sends at most a quarter of it)
        (
            "claude-haiku-4-5-20251001",
            "high",
            json!({"type":"enabled","budget_tokens":32_768,"display":"summarized"}),
            None,
            50_000,
        ),
        (
            "claude-opus-4-5",
            "low",
            json!({"type":"enabled","budget_tokens":4_096,"display":"summarized"}),
            None,
            50_000,
        ),
    ] {
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", name, &server)
            .with_reasoning_effort(Some(effort.into()))
            .with_max_output_tokens(Some(64_000));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let mut expected = json!({
            "model": name,
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": true,
            "thinking": thinking,
        });
        if let Some(output_config) = output_config {
            expected["output_config"] = output_config;
        }
        assert_eq!(server.requests()[0].json(), expected, "{name}");
    }
}

/// A reply whose thinking blocks sit between its text and its tool calls goes back with every
/// block where it came: the API refuses a tool-use turn whose thinking blocks were moved.
#[tokio::test]
async fn anthropic_thinking_blocks_go_back_where_they_came_in_the_reply() {
    let frame = |name: &str, data: Value| sse_frame(Some(name), &data.to_string());
    let start = |index: u64, block: Value| {
        frame(
            "content_block_start",
            json!({"type":"content_block_start","index":index,"content_block":block}),
        )
    };
    let delta = |index: u64, delta: Value| {
        frame(
            "content_block_delta",
            json!({"type":"content_block_delta","index":index,"delta":delta}),
        )
    };
    let stop = |index: u64| {
        frame(
            "content_block_stop",
            json!({"type":"content_block_stop","index":index}),
        )
    };
    let reply = Reply::sse(vec![
        frame(
            "message_start",
            json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
        ),
        start(0, json!({"type":"text","text":""})),
        delta(0, json!({"type":"text_delta","text":"Let me l\u{f6}ok."})),
        stop(0),
        start(1, json!({"type":"thinking","thinking":""})),
        delta(1, json!({"type":"thinking_delta","thinking":"first"})),
        delta(1, json!({"type":"signature_delta","signature":"SIG1"})),
        stop(1),
        start(
            2,
            json!({"type":"tool_use","id":"tu_a","name":"read","input":{}}),
        ),
        delta(
            2,
            json!({"type":"input_json_delta","partial_json":"{\"x\":\"1\"}"}),
        ),
        stop(2),
        start(3, json!({"type":"redacted_thinking","data":"RED"})),
        stop(3),
        start(4, json!({"type":"text","text":""})),
        delta(4, json!({"type":"text_delta","text":" And this."})),
        stop(4),
        start(
            5,
            json!({"type":"tool_use","id":"tu_b","name":"read","input":{}}),
        ),
        delta(
            5,
            json!({"type":"input_json_delta","partial_json":"{\"x\":\"2\"}"}),
        ),
        stop(5),
        frame(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
        ),
        frame("message_stop", json!({"type":"message_stop"})),
    ]);
    let server = StubServer::start(vec![reply, anthropic_stop("fin")]).await;
    let m =
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()));
    let r = run(&m, &[user("go")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(
        r.response.content.as_deref(),
        Some("Let me l\u{f6}ok. And this.")
    );
    run(&m, &history_after(&r), &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let assistant = server.requests()[1].json()["messages"][1].clone();
    assert_eq!(
        assistant["content"],
        json!([
            {"type":"text","text":"Let me l\u{f6}ok."},
            {"type":"thinking","thinking":"first","signature":"SIG1"},
            {"type":"tool_use","id":"tu_a","name":"read","input":{"x":"1"}},
            {"type":"redacted_thinking","data":"RED"},
            {"type":"text","text":" And this."},
            {"type":"tool_use","id":"tu_b","name":"read","input":{"x":"2"}},
        ])
    );
    // a stored message whose text no longer fits the positions: a block that was not at the start
    // of its reply cannot go back where it was, and anywhere else the API refuses it
    let mut history = history_after(&r);
    history[1] = {
        let mut edited = ChatMessage::with_parts(
            "assistant",
            r.assistant_parts()
                .into_iter()
                .map(|part| match part {
                    MessagePart::Text { .. } => MessagePart::text("short"),
                    other => other,
                })
                .collect(),
        );
        edited.tool_calls = Some(r.response.tool_calls.clone());
        edited
    };
    let server = StubServer::start(vec![anthropic_stop("fin")]).await;
    let m = model("anthropic", "claude-opus-5-5", &server);
    run(&m, &history, &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let kinds: Vec<String> = server.requests()[0].json()["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["text", "tool_use", "tool_use"]);
    // the blocks that did lead their reply stay
    let mut edited = history;
    let parts = &mut edited[1].content;
    let first = parts
        .iter_mut()
        .find_map(|part| match part {
            MessagePart::Reasoning { provider_data, .. } => provider_data.as_mut(),
            _ => None,
        })
        .expect("a thinking block");
    first.as_object_mut().unwrap().remove("after");

    let server = StubServer::start(vec![anthropic_stop("fin")]).await;
    let m = model("anthropic", "claude-opus-5-5", &server);
    run(&m, &edited, &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(
        block_kinds(&server.requests()[0].json()["messages"][1]),
        ["SIG1", "text", "tool_use", "tool_use"]
    );
}

fn thinking_part(text: &str, signature: &str) -> MessagePart {
    MessagePart::Reasoning {
        text: Some(text.into()),
        signature: Some(signature.into()),
        encrypted: None,
        provider_data: Some(json!({
            "field": "anthropic_thinking_block",
            "value": {"type":"thinking","thinking":text,"signature":signature},
        })),
    }
}

fn unbound_error(position: &str) -> Reply {
    Reply::json(
        400,
        &json!({"type":"error","error":{"type":"invalid_request_error","message": format!(
            "{position}Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\"."
        )}}),
    )
}

fn block_kinds(message: &Value) -> Vec<String> {
    message["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| {
            block["signature"]
                .as_str()
                .or(block["type"].as_str())
                .unwrap()
                .to_string()
        })
        .collect()
}

/// An Anthropic reply with one thinking block, text and one `read` tool call.
fn thinking_tool_reply(signature: &str, call_id: &str) -> Reply {
    let frame = |name: &str, data: Value| sse_frame(Some(name), &data.to_string());
    Reply::sse(vec![
        frame(
            "message_start",
            json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
        ),
        frame(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        ),
        frame(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":signature}}),
        ),
        frame(
            "content_block_stop",
            json!({"type":"content_block_stop","index":0}),
        ),
        frame(
            "content_block_start",
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":call_id,"name":"read","input":{}}}),
        ),
        frame(
            "content_block_delta",
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"x\":\"1\"}"}}),
        ),
        frame(
            "content_block_stop",
            json!({"type":"content_block_stop","index":1}),
        ),
        frame(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
        ),
        frame("message_stop", json!({"type":"message_stop"})),
    ])
}

/// The signatures of the thinking blocks of every message of a request.
fn signatures(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "thinking")
        .map(|block| block["signature"].as_str().unwrap().to_string())
        .collect()
}

/// A thinking block is valid only after the history it was produced after. When that history is
/// rewritten under a kept turn (compaction puts a summary in place of the earlier turns), the
/// kept turn's thinking blocks are left out before the request goes, on the models that check it
/// (and a name the table does not have): no request is refused, and
/// on the models that take a stale block without an error none is sent and billed. Blocks the
/// model produces after the rewrite stay, and a block left out stays out.
#[tokio::test]
async fn anthropic_thinking_is_left_out_once_the_history_before_it_is_rewritten() {
    for name in [
        "claude-opus-5-6",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-unknown-9",
    ] {
        let server = StubServer::start(vec![
            thinking_tool_reply("SIG1", "tu_1"),
            anthropic_stop("a"),
            thinking_tool_reply("SIG2", "tu_2"),
            anthropic_stop("b"),
            anthropic_stop("c"),
        ])
        .await;
        let tools = [tool_def("read")];
        let m = model("anthropic", name, &server).with_reasoning_effort(Some("high".into()));
        let first = run(&m, &[user("go")], &tools, &opts()).await.0.unwrap();
        let kept_turn = |reply: &ModelReply| {
            vec![
                assistant_of(reply),
                ChatMessage::tool("result", reply.response.tool_calls[0].id.clone(), None),
                user("next"),
            ]
        };
        // the history as it grew: the block goes back
        let grown = [vec![user("go")], kept_turn(&first)].concat();
        run(&m, &grown, &tools, &opts()).await.0.unwrap();
        assert_eq!(signatures(&server.requests()[1].json()), ["SIG1"], "{name}");
        // compaction: a summary in place of what came before the kept turn
        let compacted = [
            vec![user("summary of the earlier turns")],
            kept_turn(&first),
        ]
        .concat();
        let third = run(&m, &compacted, &tools, &opts()).await.0.unwrap();
        let request = server.requests()[2].json();
        assert!(signatures(&request).is_empty(), "{name}: {request}");
        // the kept turn's text and tool call are still there
        assert_eq!(
            request["messages"][1]["content"],
            json!([{"type":"tool_use","id":"tu_1","name":"read","input":{"x":"1"}}]),
            "{name}"
        );
        // a block produced after the rewrite is bound to the new history and goes back
        let after = [compacted.clone(), kept_turn(&third)].concat();
        run(&m, &after, &tools, &opts()).await.0.unwrap();
        assert_eq!(signatures(&server.requests()[3].json()), ["SIG2"], "{name}");
        // the model object serves other histories too: the one the block was produced in (a fork,
        // or a second session) still carries it
        run(&m, &grown, &tools, &opts()).await.0.unwrap();
        assert_eq!(signatures(&server.requests()[4].json()), ["SIG1"], "{name}");
        // no request was refused on the way
        assert_eq!(server.request_count(), 5, "{name}");
    }
}

/// The models that do not check the history before a thinking block read it after a rewrite too. It
/// stays there: without it the model loses its reasoning in the middle of a tool loop, and one that
/// thinks to a budget is served with thinking off.
#[tokio::test]
async fn anthropic_thinking_stays_after_a_rewrite_on_a_model_that_does_not_check_it() {
    for name in [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
        "claude-haiku-4-5",
    ] {
        let server = StubServer::start(vec![
            thinking_tool_reply("SIG1", "tu_1"),
            anthropic_stop("a"),
        ])
        .await;
        let tools = [tool_def("read")];
        let m = model("anthropic", name, &server).with_reasoning_effort(Some("high".into()));
        let first = run(&m, &[user("go")], &tools, &opts()).await.0.unwrap();
        // compacted while the tool loop runs: the call and its result come last
        let compacted = vec![
            user("summary of the earlier turns"),
            assistant_of(&first),
            ChatMessage::tool("result", "tu_1".to_string(), None),
        ];
        run(&m, &compacted, &tools, &opts()).await.0.unwrap();
        let request = server.requests()[1].json();
        assert_eq!(signatures(&request), ["SIG1"], "{name}");
        let last = request["messages"][1]["content"].as_array().unwrap();
        assert_eq!(last[0]["type"], "thinking", "{name}: {request}");
    }
}

/// Compaction can come straight after a reply, before its thinking block was sent back once: the
/// block is bound to the request that produced it.
#[tokio::test]
async fn anthropic_thinking_is_left_out_when_compaction_follows_its_reply_at_once() {
    let server = StubServer::start(vec![
        thinking_tool_reply("SIG1", "tu_1"),
        anthropic_stop("a"),
    ])
    .await;
    let tools = [tool_def("read")];
    let m =
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()));
    let first = run(&m, &[user("go")], &tools, &opts()).await.0.unwrap();
    let compacted = vec![
        user("summary of the earlier turns"),
        assistant_of(&first),
        ChatMessage::tool("result", "tu_1".to_string(), None),
        user("next"),
    ];
    run(&m, &compacted, &tools, &opts()).await.0.unwrap();
    let request = server.requests()[1].json();
    assert!(signatures(&request).is_empty(), "{request}");
    assert_eq!(server.request_count(), 2);
}

/// A summary request is another conversation than the one its messages come from (its own
/// instructions, no tools): it carries no thinking block, and the run keeps the blocks.
#[tokio::test]
async fn an_anthropic_summary_request_carries_no_thinking_block() {
    let server = StubServer::start(vec![
        thinking_tool_reply("SIG1", "tu_1"),
        anthropic_stop("the summary"),
        anthropic_stop("a"),
    ])
    .await;
    let tools = [tool_def("read")];
    let m =
        model("anthropic", "claude-opus-5-6", &server).with_reasoning_effort(Some("high".into()));
    let first = run(&m, &[user("go")], &tools, &opts()).await.0.unwrap();
    let history = vec![
        user("go"),
        assistant_of(&first),
        ChatMessage::tool("result", "tu_1".to_string(), None),
        user("next"),
    ];
    let summary = ModelCallOptions {
        kind: CallKind::Summary,
        summary_text_tokens: 2_000,
        ..Default::default()
    };
    run(&m, &history, &[], &summary).await.0.unwrap();
    let request = server.requests()[1].json();
    assert!(signatures(&request).is_empty(), "{request}");
    assert_eq!(
        request["messages"][1]["content"],
        json!([{"type":"tool_use","id":"tu_1","name":"read","input":{"x":"1"}}])
    );
    // the run's own next request still carries the block
    run(&m, &history, &tools, &opts()).await.0.unwrap();
    assert_eq!(signatures(&server.requests()[2].json()), ["SIG1"]);
}

/// A summary request that repeats the run's own prefix (its tools and messages, with the
/// instruction after them) keeps the thinking blocks bound to that prefix, so that the provider's
/// cache of the run is read and not written again.
#[tokio::test]
async fn an_anthropic_summary_of_the_runs_own_prefix_keeps_its_thinking() {
    let server = StubServer::start(vec![
        thinking_tool_reply("SIG1", "tu_1"),
        anthropic_stop("a"),
        anthropic_stop("the summary"),
    ])
    .await;
    let tools = [tool_def("read")];
    let m =
        model("anthropic", "claude-opus-5-6", &server).with_reasoning_effort(Some("high".into()));
    let first = run(&m, &[user("go")], &tools, &opts()).await.0.unwrap();
    let mut history = vec![
        user("go"),
        assistant_of(&first),
        ChatMessage::tool("result", "tu_1".to_string(), None),
    ];
    run(&m, &history, &tools, &opts()).await.0.unwrap();
    history.push(user("summarize the conversation"));
    let summary = ModelCallOptions {
        kind: CallKind::Summary,
        summary_text_tokens: 2_000,
        ..Default::default()
    };
    run(&m, &history, &tools, &summary).await.0.unwrap();
    let request = server.requests()[2].json();
    assert_eq!(signatures(&request), ["SIG1"], "{request}");
}

/// A history rewritten under its kept turns (compaction) leaves their thinking blocks bound to
/// the conversation as it was: the API refuses them, and the call goes on without the block the
/// error names and every thinking block after it, on this request and on every later one.
#[tokio::test]
async fn anthropic_thinking_bound_to_an_earlier_conversation_is_left_out_and_stays_out() {
    let history = vec![
        user("summary of the earlier turns"),
        ChatMessage::with_parts(
            "assistant",
            vec![thinking_part("one", "SIG1"), MessagePart::text("first")],
        ),
        user("more"),
        ChatMessage::with_parts(
            "assistant",
            vec![
                thinking_part("two", "SIG2"),
                thinking_part("three", "SIG3"),
                MessagePart::text("second"),
            ],
        ),
        user("and more"),
        ChatMessage::with_parts(
            "assistant",
            vec![thinking_part("four", "SIG4"), MessagePart::text("third")],
        ),
        user("go on"),
    ];
    let server = StubServer::start(vec![
        unbound_error("messages.3.content.1: "),
        anthropic_stop("x"),
        anthropic_stop("y"),
    ])
    .await;
    let m =
        model("anthropic", "claude-opus-5-6", &server).with_reasoning_effort(Some("high".into()));
    let (result, events) = run(&m, &history, &[], &opts()).await;
    result.unwrap();
    assert!(
        events.iter().any(|event| matches!(
            event,
            ModelEvent::Retry { reason, status: Some(400), .. }
                if reason == "thinking blocks bound to an earlier conversation were refused: retrying without them"
        )),
        "{events:?}"
    );
    // the same history again: nothing is refused a second time
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let kinds = |request: usize, message: usize| {
        block_kinds(&requests[request].json()["messages"][message])
    };
    assert_eq!(kinds(0, 3), ["SIG2", "SIG3", "text"]);
    for request in [1, 2] {
        assert_eq!(kinds(request, 1), ["SIG1", "text"], "request {request}");
        assert_eq!(kinds(request, 3), ["SIG2", "text"], "request {request}");
        assert_eq!(kinds(request, 5), ["text"], "request {request}");
        // thinking is still asked for
        assert_eq!(
            requests[request].json()["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
    }

    // an error that names no block: every thinking block goes; a second refusal ends the call
    let server = StubServer::start(vec![
        unbound_error(""),
        anthropic_stop("x"),
        unbound_error("messages.1.content.0: "),
    ])
    .await;
    let m = model("anthropic", "claude-opus-5-6", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    for message in [1, 3, 5] {
        assert_eq!(
            block_kinds(&server.requests()[1].json()["messages"][message]),
            ["text"]
        );
    }
    let error = run(&m, &history, &[], &opts()).await.0.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("bound to a different conversation"),
        "{error}"
    );
    assert_eq!(server.requests().len(), 3);
}

/// Effort `none` / `off` per Anthropic model family, compared whole: nothing for a model that
/// thinks only when asked (and for an unknown name), `disabled` or `between_tools` where the model
/// thinks unless told not to, and the lowest effort where it always thinks.
#[tokio::test]
async fn anthropic_effort_off_is_sent_per_model_family() {
    let messages = json!([{"role":"user","content":[
        {"type":"text","text":"go","cache_control":{"type":"ephemeral"}}
    ]}]);
    let adaptive_low = (
        Some(json!({"type":"adaptive","display":"summarized"})),
        Some(json!({"effort":"low"})),
    );
    let disabled = (Some(json!({"type":"disabled"})), None);
    let nothing = (None, None);
    for (name, (thinking, output_config)) in [
        ("claude-fable-5-2", adaptive_low.clone()),
        ("claude-mythos-5-1", adaptive_low.clone()),
        ("claude-fable-5", adaptive_low.clone()),
        ("claude-opus-5-6", adaptive_low.clone()),
        ("claude-opus-5-5", adaptive_low.clone()),
        ("claude-mythos-preview", adaptive_low.clone()),
        ("claude-sonnet-5-6", adaptive_low),
        (
            "claude-sonnet-5-5",
            (Some(json!({"type":"between_tools"})), None),
        ),
        ("claude-opus-5", disabled.clone()),
        ("claude-sonnet-5", disabled.clone()),
        ("claude-haiku-5-5", disabled),
        ("claude-opus-4-8", nothing.clone()),
        ("claude-opus-4-7", nothing.clone()),
        ("claude-sonnet-4-6", nothing.clone()),
        ("claude-haiku-4-5", nothing.clone()),
        ("claude-unknown-9", nothing),
    ] {
        for effort in ["none", "off"] {
            let server = StubServer::start(vec![anthropic_stop("x")]).await;
            let m = model("anthropic", name, &server)
                .with_reasoning_effort(Some(effort.into()))
                .with_max_output_tokens(Some(8_000));
            run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
            let mut expected = json!({
                "model": name,
                "max_tokens": 8_000,
                "messages": messages,
                "stream": true,
            });
            if let Some(thinking) = &thinking {
                expected["thinking"] = thinking.clone();
            }
            if let Some(output_config) = &output_config {
                expected["output_config"] = output_config.clone();
            }
            assert_eq!(server.requests()[0].json(), expected, "{name} {effort}");
        }
    }
}

/// Anthropic takes thinking only with temperature 1. With another temperature and an effort set,
/// both are sent as asked, and the caller gets the provider's error.
#[tokio::test]
async fn an_anthropic_temperature_and_effort_are_both_sent_and_the_refusal_is_returned() {
    for name in ["claude-haiku-4-5", "claude-opus-4-5", "claude-sonnet-4-6"] {
        let refusal = Reply::json(
            400,
            &json!({"type":"error","error":{"type":"invalid_request_error",
                "message":"`temperature` may only be set to 1 when thinking is enabled."}}),
        );
        let server = StubServer::start(vec![refusal, anthropic_stop("y")]).await;
        let m = model("anthropic", name, &server)
            .with_reasoning_effort(Some("high".into()))
            .with_max_output_tokens(Some(40_000))
            .with_temperature(Some(0.3));
        let (result, events) = run(&m, &[user("go")], &[], &opts()).await;
        let error = result.expect_err("the provider refused");
        assert!(
            matches!(
                error.cause(),
                ModelError::ProviderResponse {
                    status: Some(400),
                    ..
                }
            ),
            "{name}: {error}"
        );
        assert_eq!(server.requests().len(), 1, "{name}");
        let body = server.requests()[0].json();
        assert_eq!(body["temperature"], json!(0.3), "{name}");
        assert!(body.get("thinking").is_some(), "{name}: {body}");
        let warned = events.iter().any(|event| {
            matches!(event, ModelEvent::Warning(warning)
                if warning.code == "thinking_skipped" || warning.code == "temperature_dropped")
        });
        assert!(!warned, "{name}: {events:?}");
        // temperature 1 is the one thinking takes
        let m = m.with_temperature(Some(1.0));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[1].json();
        assert_eq!(body["temperature"], json!(1.0), "{name}");
        assert!(body.get("thinking").is_some(), "{name}: {body}");
    }
}

/// The models from Claude Opus 4.7 on accept no temperature but 1, with or without thinking: another
/// value is left out of the request and a warning says so. A model that takes a free temperature
/// without thinking, and a name that is not a Claude model's, get the temperature as set.
#[tokio::test]
async fn an_anthropic_temperature_the_model_does_not_take_is_left_out_with_a_warning() {
    let dropped = |events: &[ModelEvent]| {
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::Warning(warning) if warning.code == "temperature_dropped" => {
                    Some(warning.message.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    for name in [
        "claude-fable-5-2",
        "claude-opus-5-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
        "claude-opus-4-7",
        "claude-mythos-preview",
        "claude-unknown-9",
        "us.anthropic.claude-next-v1:0",
    ] {
        for effort in [None, Some("high")] {
            let server = StubServer::start(vec![anthropic_stop("x"), anthropic_stop("x")]).await;
            let m = model("anthropic", name, &server)
                .with_reasoning_effort(effort.map(str::to_string))
                .with_max_output_tokens(Some(40_000))
                .with_temperature(Some(0.3));
            let (result, events) = run(&m, &[user("go")], &[], &opts()).await;
            let reply = result.unwrap();
            let body = server.requests()[0].json();
            assert!(body.get("temperature").is_none(), "{name}: {body}");
            assert_eq!(body.get("thinking").is_some(), effort.is_some(), "{name}");
            let expected =
                format!("temperature 0.3 was not sent: {name} accepts only temperature 1");
            assert_eq!(dropped(&events), vec![expected.clone()], "{name}");
            assert!(
                reply
                    .warnings
                    .iter()
                    .any(|warning| warning.code == "temperature_dropped"
                        && warning.message == expected),
                "{name}: {:?}",
                reply.warnings
            );
            // temperature 1 is the one these models take
            let m = m.with_temperature(Some(1.0));
            let (result, events) = run(&m, &[user("go")], &[], &opts()).await;
            assert!(result.unwrap().warnings.is_empty(), "{name}");
            assert_eq!(server.requests()[1].json()["temperature"], json!(1.0));
            assert!(dropped(&events).is_empty(), "{name}");
        }
    }
    for name in ["claude-sonnet-4-6", "claude-haiku-4-5", "glm-4.6"] {
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", name, &server).with_temperature(Some(0.3));
        let (result, events) = run(&m, &[user("go")], &[], &opts()).await;
        assert!(result.unwrap().warnings.is_empty(), "{name}");
        assert_eq!(server.requests()[0].json()["temperature"], json!(0.3));
        assert!(dropped(&events).is_empty(), "{name}");
    }
}

/// A summary call with no effort set: a model that thinks when no `thinking` field is sent gets
/// 4,096 above S in `max_tokens` (its thinking comes out of it); one that does not gets S.
#[tokio::test]
async fn a_summary_without_an_effort_leaves_room_for_thinking_the_model_does_unasked() {
    let options = ModelCallOptions {
        kind: CallKind::Summary,
        summary_text_tokens: 2_000,
        ..Default::default()
    };
    for (name, max_tokens) in [
        ("claude-opus-5-5", 6_096),
        ("claude-sonnet-5", 6_096),
        ("claude-opus-4-7", 2_000),
        ("claude-haiku-4-5", 2_000),
        ("claude-unknown-9", 2_000),
    ] {
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", name, &server);
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(body["max_tokens"], json!(max_tokens), "{name}");
        assert!(body.get("thinking").is_none(), "{name}: {body}");
    }
}

#[tokio::test]
async fn anthropic_never_gets_an_empty_text_block_and_cache_breakpoints_sit_in_two_places() {
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m = model("anthropic", "claude-sonnet-5-5", &server);
    let history = vec![
        ChatMessage::system("sys"),
        user("go"),
        ChatMessage::with_parts("assistant", vec![MessagePart::text("")]),
        ChatMessage::with_parts(
            "assistant",
            vec![MessagePart::Reasoning {
                text: Some("t".into()),
                signature: None,
                encrypted: None,
                provider_data: None,
            }],
        ),
        user("again"),
    ];
    run(&m, &history, &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    let body = server.requests()[0].json();
    let text = body.to_string();
    assert!(!text.contains("\"text\":\"\""), "{text}");
    // roles alternate: the empty assistant messages vanish and the two user turns merge
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    // breakpoints: system and the last block of the last message
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert!(body["tools"][0].get("cache_control").is_none());
    let last = messages.last().unwrap()["content"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["cache_control"]["type"], "ephemeral");
    assert_eq!(text.matches("cache_control").count(), 2);
    // with no system prompt and tools: the last tool carries the fixed breakpoint
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m = model("anthropic", "claude-sonnet-5-5", &server);
    run(&m, &[user("go")], &[tool_def("a"), tool_def("b")], &opts())
        .await
        .0
        .unwrap();
    let body = server.requests()[0].json();
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
    // other providers carry no cache fields
    for (provider, name) in [
        ("openai_chat", "gpt-4.1"),
        ("openai_responses", "gpt-4.1"),
        ("gemini", "gemini-2.5-flash"),
    ] {
        let server = StubServer::start(vec![ok_for(provider, "x")]).await;
        run(
            &model(provider, name, &server),
            &[ChatMessage::system("s"), user("go")],
            &[tool_def("a")],
            &opts(),
        )
        .await
        .0
        .unwrap();
        assert!(!String::from_utf8(server.requests()[0].body.clone())
            .unwrap()
            .contains("cache_control"));
    }
}

#[tokio::test]
async fn consecutive_requests_keep_the_prefix_byte_identical_between_compactions() {
    let server = StubServer::start(vec![anthropic_stop("one"), anthropic_stop("two")]).await;
    let m = model("anthropic", "claude-sonnet-5-5", &server);
    let tools = [tool_def("a")];
    let h1 = vec![ChatMessage::system("sys"), user("go")];
    let r1 = run(&m, &h1, &tools, &opts()).await.0.unwrap();
    let mut h2 = h1.clone();
    h2.push(assistant_of(&r1));
    h2.push(user("more"));
    run(&m, &h2, &tools, &opts()).await.0.unwrap();
    let strip = |value: &mut Value| {
        fn walk(value: &mut Value) {
            match value {
                Value::Object(map) => {
                    map.remove("cache_control");
                    map.values_mut().for_each(walk);
                }
                Value::Array(items) => items.iter_mut().for_each(walk),
                _ => {}
            }
        }
        walk(value);
    };
    let (mut a, mut b) = (server.requests()[0].json(), server.requests()[1].json());
    strip(&mut a);
    strip(&mut b);
    assert_eq!(a["system"], b["system"]);
    assert_eq!(a["tools"], b["tools"]);
    let (am, bm) = (
        a["messages"].as_array().unwrap(),
        b["messages"].as_array().unwrap(),
    );
    for (index, message) in am.iter().enumerate() {
        assert_eq!(message, &bm[index]);
    }
}

/// Each reply's reasoning is in every later request of the run, in its own place; and when a summary takes the place
/// of the first turns, the turns kept word for word keep theirs.
#[tokio::test]
async fn the_reasoning_of_every_earlier_call_of_a_run_is_in_the_later_requests() {
    let thought = |n: usize| {
        chat_chunks(
            vec![
                json!({"reasoning_content": format!("thought {n}")}),
                json!({"tool_calls":[{"index":0,"id":format!("c{n}"),
                    "function":{"name":"read","arguments":"{}"}}]}),
            ],
            "tool_calls",
            None,
        )
    };
    let mut replies: Vec<Reply> = (0..4).map(thought).collect();
    replies.push(chat_stop("after the compaction"));
    let server = StubServer::start(replies).await;
    let m = model("openai_chat", "any-model", &server);
    let tools = [tool_def("read")];
    let mut history = vec![user("go")];
    for n in 0..4 {
        let reply = run(&m, &history, &tools, &opts()).await.0.unwrap();
        history.push(assistant_of(&reply));
        history.push(ChatMessage::tool("result", format!("c{n}"), None));
    }
    // The task, a summary of the first two calls, and the last two calls as they were.
    history.splice(1..5, [user("a summary of the first two calls")]);
    run(&m, &history, &tools, &opts()).await.0.unwrap();

    let reasoning = |request: usize| -> Vec<String> {
        server.requests()[request].json()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
            .map(|message| message["reasoning_content"].as_str().unwrap().to_string())
            .collect()
    };
    for n in 0..4 {
        let earlier: Vec<String> = (0..n).map(|n| format!("thought {n}")).collect();
        assert_eq!(reasoning(n), earlier, "request {n}");
    }
    assert_eq!(reasoning(4), ["thought 2", "thought 3"]);
}

fn png_b64() -> String {
    use base64::Engine as _;
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(4, 4, image::Rgb([1, 2, 3])))
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(out)
}

#[tokio::test]
async fn images_in_tool_results_are_placed_per_provider() {
    let data = png_b64();
    let history = vec![
        user("look"),
        {
            let mut m = ChatMessage::with_parts("assistant", vec![]);
            m.tool_calls = Some(vec![ish_data_plane::types::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({}),
            }]);
            m
        },
        ChatMessage::tool_parts(
            vec![
                MessagePart::text("a.png 4x4"),
                MessagePart::image("image/png", data.clone()),
            ],
            "c1",
            Some("read".into()),
        ),
    ];
    // Chat: the tool message gets text and a note, the image follows in one user message
    let server = StubServer::start(vec![chat_stop("x")]).await;
    let m = model("openai_chat", "gpt-4o", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let messages = server.requests()[0].json()["messages"].clone();
    assert_eq!(messages[2]["role"], "tool");
    assert!(messages[2]["content"]
        .as_str()
        .unwrap()
        .contains("a.png 4x4"));
    assert!(messages[2]["content"].as_str().unwrap().contains("image"));
    assert_eq!(messages[3]["role"], "user");
    assert_eq!(messages[3]["content"][1]["type"], "image_url");
    assert!(messages[3]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    // Anthropic: inside the tool result
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m = model("anthropic", "claude-sonnet-5-5", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let result = server.requests()[0].json()["messages"][2]["content"][0]["content"].clone();
    assert_eq!(result[0]["type"], "text");
    assert_eq!(result[1]["type"], "image");
    assert_eq!(result[1]["source"]["media_type"], "image/png");
    // Responses: inside the function_call_output
    let server = StubServer::start(vec![responses_stop("x")]).await;
    let m = model("openai_responses", "gpt-4o", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let output = server.requests()[0].json()["input"][2]["output"].clone();
    assert_eq!(output[1]["type"], "input_image");
    // Gemini: in the function response's parts
    let server = StubServer::start(vec![gemini_stop("x")]).await;
    let m = model("gemini", "gemini-3-flash-preview", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let response =
        server.requests()[0].json()["contents"][2]["parts"][0]["functionResponse"].clone();
    assert_eq!(response["parts"][0]["inlineData"]["mimeType"], "image/png");
    // Gemini 2.x refuses multimodal function responses: the image follows as its own part
    let server = StubServer::start(vec![gemini_stop("x")]).await;
    let m = model("gemini", "gemini-2.5-flash-lite", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let parts = server.requests()[0].json()["contents"][2]["parts"].clone();
    assert!(
        parts[0]["functionResponse"].get("parts").is_none(),
        "{parts}"
    );
    assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png", "{parts}");
    // images off: a text note, never base64
    let server = StubServer::start(vec![chat_stop("x")]).await;
    let m = model("openai_chat", "gpt-4o", &server).with_images(Some(false));
    run(&m, &history, &[], &opts()).await.0.unwrap();
    let text = String::from_utf8(server.requests()[0].body.clone()).unwrap();
    assert!(!text.contains(&data));
    assert!(text.contains("image not shown"));
    // an unknown model (text only) gets the note too
    let server = StubServer::start(vec![chat_stop("x")]).await;
    let m = model("openai_chat", "mystery", &server);
    run(&m, &history, &[], &opts()).await.0.unwrap();
    assert!(!String::from_utf8(server.requests()[0].body.clone())
        .unwrap()
        .contains(&data));
}

#[tokio::test]
async fn chat_reasoning_carried_in_two_fields_of_one_delta_is_streamed_once() {
    let server = StubServer::start(vec![
        chat_chunks(
            vec![
                json!({"reasoning":"think ","reasoning_details":[{"index":0,"type":"reasoning.text","text":"think "}]}),
                json!({"reasoning":"more","reasoning_details":[{"index":0,"text":"more"}]}),
                json!({"content":"answer"}),
            ],
            "stop",
            None,
        ),
        chat_stop("again"),
    ])
    .await;
    let m = model("openai_chat", "any-model", &server);
    let (result, events) = run(&m, &[user("go")], &[], &opts()).await;
    let reply = result.unwrap();
    let streamed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Reasoning { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, ["think ", "more"]);
    let texts: Vec<_> = reply
        .reasoning
        .iter()
        .filter_map(|part| part.text.as_deref())
        .collect();
    assert_eq!(texts, ["think more"]);
    // each field still goes back in its own place
    run(&m, &history_after(&reply), &[], &opts())
        .await
        .0
        .unwrap();
    let assistant = &server.requests()[1].json()["messages"][1];
    assert_eq!(assistant["reasoning"], json!("think more"));
    assert_eq!(
        assistant["reasoning_details"],
        json!([{"index":0,"type":"reasoning.text","text":"think more"}])
    );
}

#[tokio::test]
async fn a_responses_reasoning_item_without_an_id_goes_back_once() {
    let item = json!({"type":"reasoning","summary":[{"type":"summary_text","text":"why"}],"encrypted_content":"ENC"});
    let reply = Reply::sse(vec![
        sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","output_index":0,"item":item}).to_string()),
        sse_frame(Some("response.output_text.delta"), &json!({"type":"response.output_text.delta","delta":"hi"}).to_string()),
        sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":7},"output":[item, {"type":"message","content":[{"type":"output_text","text":"hi"}]}]}}).to_string()),
    ]);
    let server = StubServer::start(vec![reply, responses_stop("fin")]).await;
    let m = model("openai_responses", "gpt-5", &server);
    let r = run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
    assert_eq!(r.reasoning.len(), 1);
    run(&m, &history_after(&r), &[], &opts()).await.0.unwrap();
    let input = server.requests()[1].json()["input"].clone();
    let reasoning: Vec<_> = input
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["type"] == "reasoning")
        .collect();
    assert_eq!(reasoning, [&item]);
}

#[tokio::test]
async fn gemini_tools_go_as_json_schema_with_every_keyword_kept() {
    let schema = json!({"type":"object","properties":{"path":{"type":"string"},"opts":{"type":"object","additionalProperties":{"type":"string"}}},"required":["path"],"additionalProperties":false});
    let tool = json!({"type":"function","function":{"name":"read","description":"Read a file","parameters":schema}});
    let server = StubServer::start(vec![gemini_stop("x")]).await;
    let m = model("gemini", "gemini-3-flash-preview", &server);
    run(&m, &[user("go")], &[tool], &opts()).await.0.unwrap();
    let declaration = server.requests()[0].json()["tools"][0]["functionDeclarations"][0].clone();
    assert!(declaration.get("parameters").is_none(), "{declaration}");
    assert_eq!(declaration["parametersJsonSchema"], schema);
}

#[tokio::test]
async fn anthropic_thinking_tokens_are_reported_as_reasoning_tokens() {
    let frame = |name: &str, data: Value| sse_frame(Some(name), &data.to_string());
    let server = StubServer::start(vec![Reply::sse(vec![
        frame("message_start", json!({"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}})),
        frame("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":30,"output_tokens_details":{"thinking_tokens":21}}})),
        frame("message_stop", json!({"type":"message_stop"})),
    ])])
    .await;
    let m = model("anthropic", "claude-opus-5-5", &server);
    let reply = run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
    assert_eq!(reply.response.completion_tokens, 30);
    assert_eq!(reply.response.reasoning_tokens, 21);
}

/// A reply of these blocks, each `("thinking", signature)`, `("text", text)` or `("tool_use", id)`.
fn blocks_reply(blocks: &[(&str, &str)]) -> Reply {
    let frame = |name: &str, data: Value| sse_frame(Some(name), &data.to_string());
    let mut frames = vec![frame(
        "message_start",
        json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
    )];
    for (index, (kind, value)) in blocks.iter().enumerate() {
        let (block, delta) = match *kind {
            "thinking" => (
                json!({"type":"thinking","thinking":""}),
                Some(json!({"type":"signature_delta","signature":value})),
            ),
            "text" => (
                json!({"type":"text","text":""}),
                Some(json!({"type":"text_delta","text":value})),
            ),
            _ => (
                json!({"type":"tool_use","id":value,"name":"read","input":{}}),
                None,
            ),
        };
        frames.push(frame(
            "content_block_start",
            json!({"type":"content_block_start","index":index,"content_block":block}),
        ));
        if let Some(delta) = delta {
            frames.push(frame(
                "content_block_delta",
                json!({"type":"content_block_delta","index":index,"delta":delta}),
            ));
        }
        frames.push(frame(
            "content_block_stop",
            json!({"type":"content_block_stop","index":index}),
        ));
    }
    frames.push(frame(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
    ));
    frames.push(frame("message_stop", json!({"type":"message_stop"})));
    Reply::sse(frames)
}

/// Text before a thinking block is part of what that block was produced after: two text blocks go
/// back as two.
#[tokio::test]
async fn anthropic_text_blocks_keep_their_boundaries() {
    let server = StubServer::start(vec![
        blocks_reply(&[
            ("thinking", "SIG1"),
            ("text", "first"),
            ("text", "second"),
            ("thinking", "SIG2"),
            ("tool_use", "tu_1"),
        ]),
        anthropic_stop("a"),
    ])
    .await;
    let tools = [tool_def("read")];
    let m =
        model("anthropic", "claude-opus-4-8", &server).with_reasoning_effort(Some("high".into()));
    let first = run(&m, &[user("go")], &tools, &opts()).await.0.unwrap();
    let result = ChatMessage::tool("result", "tu_1".to_string(), None);
    let history = vec![
        user("go"),
        assistant_of(&first),
        result.clone(),
        user("next"),
    ];
    run(&m, &history, &tools, &opts()).await.0.unwrap();
    let thinking = |signature: &str| json!({"type":"thinking","thinking":"","signature":signature});
    let call = json!({"type":"tool_use","id":"tu_1","name":"read","input":{}});
    assert_eq!(
        server.requests()[1].json()["messages"][1]["content"],
        json!([thinking("SIG1"), {"type":"text","text":"first"}, {"type":"text","text":"second"}, thinking("SIG2"), call])
    );
}

/// A session resumed in another process has a new model object: what a thinking block was bound
/// to travels with the stored block, so a rewritten history is still recognised.
#[tokio::test]
async fn another_model_object_leaves_out_thinking_bound_to_the_history_before_a_rewrite() {
    let server = StubServer::start(vec![
        thinking_tool_reply("SIG1", "tu_1"),
        anthropic_stop("a"),
        anthropic_stop("b"),
    ])
    .await;
    let tools = [tool_def("read")];
    let fresh = || {
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()))
    };
    let first = run(&fresh(), &[user("go")], &tools, &opts())
        .await
        .0
        .unwrap();
    let kept = vec![
        assistant_of(&first),
        ChatMessage::tool("result", "tu_1".to_string(), None),
        user("next"),
    ];
    // the history as it grew: the block goes back
    let grown = [vec![user("go")], kept.clone()].concat();
    run(&fresh(), &grown, &tools, &opts()).await.0.unwrap();
    assert_eq!(signatures(&server.requests()[1].json()), ["SIG1"]);
    let compacted = [vec![user("summary of the earlier turns")], kept].concat();
    run(&fresh(), &compacted, &tools, &opts()).await.0.unwrap();
    let request = server.requests()[2].json();
    assert!(signatures(&request).is_empty(), "{request}");
    assert_eq!(server.request_count(), 3);
}

/// Leaving thinking out and dropping a temperature are said once on every call they happen on.
#[tokio::test]
async fn left_out_thinking_and_a_dropped_temperature_are_reported_on_every_call() {
    let server = StubServer::start(vec![
        thinking_tool_reply("SIG1", "tu_1"),
        anthropic_stop("a"),
    ])
    .await;
    let m = model("anthropic", "claude-opus-5-5", &server)
        .with_reasoning_effort(Some("high".into()))
        .with_temperature(Some(0.5));
    let (first, events) = run(&m, &[user("go")], &[tool_def("read")], &opts()).await;
    assert_eq!(warning_codes(&events), ["temperature_dropped"]);
    let compacted = [
        user("summary of the earlier turns"),
        assistant_of(&first.unwrap()),
        ChatMessage::tool("result", "tu_1".to_string(), None),
    ];
    let (second, events) = run(&m, &compacted, &[tool_def("read")], &opts()).await;
    assert_eq!(
        warning_codes(&events),
        ["temperature_dropped", "thinking_dropped"]
    );
    let warnings = &second.unwrap().warnings;
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[1].message.starts_with("1 thinking block "),
        "{warnings:?}"
    );
}

fn warning_codes(events: &[ModelEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Warning(warning) => Some(warning.code.clone()),
            _ => None,
        })
        .collect()
}

/// `reasoning_display` is sent with adaptive and budget thinking only; unset asks for summaries.
#[tokio::test]
async fn reasoning_display_is_sent_where_thinking_is_on() {
    for (name, effort, display, thinking) in [
        (
            "claude-opus-5-5",
            "high",
            None,
            json!({"type":"adaptive","display":"summarized"}),
        ),
        (
            "claude-opus-5-5",
            "high",
            Some("omitted"),
            json!({"type":"adaptive","display":"omitted"}),
        ),
        (
            "claude-haiku-4-5",
            "low",
            Some("summarized"),
            json!({"type":"enabled","budget_tokens":4096,"display":"summarized"}),
        ),
        (
            "claude-opus-5",
            "none",
            Some("summarized"),
            json!({"type":"disabled"}),
        ),
        (
            "claude-sonnet-5-5",
            "none",
            Some("omitted"),
            json!({"type":"between_tools"}),
        ),
    ] {
        let server = StubServer::start(vec![anthropic_stop("ok")]).await;
        let config = json!({"provider":"anthropic","model":name,"base_url":server.url(),"api_key":"k",
            "reasoning_effort":effort,"reasoning_display":display});
        let m = ish_models::config::model_backend_from_config(&config, None).unwrap();
        ish_models::ModelBackend::call(&*m, &[user("go")], &[], None, &opts(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(server.requests()[0].json()["thinking"], thinking, "{name}");
    }
    for (display, include) in [(None, true), (Some("omitted"), false)] {
        let server = StubServer::start(vec![ok_for("gemini", "ok")]).await;
        let config = json!({"provider":"gemini","model":"gemini-3.6-flash","base_url":server.url(),
            "api_key":"k","reasoning_effort":"high","reasoning_display":display});
        let m = ish_models::config::model_backend_from_config(&config, None).unwrap();
        ish_models::ModelBackend::call(&*m, &[user("go")], &[], None, &opts(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(
            server.requests()[0].json()["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel":"high","includeThoughts":include})
        );
    }
    let refused = ish_models::config::model_backend_from_config(
        &json!({"provider":"anthropic","model":"claude-opus-5-5","api_key":"k","reasoning_display":"full"}),
        None,
    );
    assert_eq!(
        refused.err().map(|error| error.to_string()).as_deref(),
        Some("ModelConfigurationError: reasoning_display must be \"summarized\" or \"omitted\"")
    );
}

/// A stored message that holds only thinking is removed whole when its block is stale, so it is
/// no part of what later blocks are bound to.
#[tokio::test]
async fn a_stale_message_of_only_thinking_does_not_make_later_thinking_stale() {
    let server = StubServer::start(vec![
        thinking_tool_reply("SIG2", "tu_2"),
        anthropic_stop("fin"),
    ])
    .await;
    let m =
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()));
    let mut lone = thinking_part("", "SIG0");
    if let MessagePart::Reasoning {
        provider_data: Some(data),
        ..
    } = &mut lone
    {
        data["bound"] = json!("0000000000000001");
    }
    let mut history = vec![
        user("summary"),
        ChatMessage::with_parts("assistant", vec![lone]),
        user("continue"),
    ];
    let tools = [tool_def("read")];
    let first = run(&m, &history, &tools, &opts()).await.0.unwrap();
    history.push(assistant_of(&first));
    history.push(ChatMessage::tool("result", "tu_2".to_string(), None));
    let (second, _) = run(&m, &history, &tools, &opts()).await;
    second.unwrap();
    let request = server.requests()[1].json();
    assert_eq!(signatures(&request), ["SIG2"], "{request}");
}

/// Blocks with the same content are told apart by where they stand: a server with unsigned
/// thinking can give two replies the same block, and both go back.
#[tokio::test]
async fn two_thinking_blocks_of_the_same_content_both_go_back() {
    let server = StubServer::start(vec![anthropic_stop("fin")]).await;
    let m =
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()));
    let reply = |text: &str| {
        ChatMessage::with_parts(
            "assistant",
            vec![thinking_part("hm", ""), MessagePart::text(text)],
        )
    };
    let history = [user("a"), reply("one"), user("b"), reply("two"), user("c")];
    run(&m, &history, &[], &opts()).await.0.unwrap();
    assert_eq!(signatures(&server.requests()[0].json()).len(), 2);
}

/// A compatible server that does not know `thinking.display` is asked once more without it, and
/// for the rest of the run.
#[tokio::test]
async fn a_refused_thinking_display_is_left_out() {
    let refused = Reply::json(
        400,
        &json!({"type":"error","error":{"type":"invalid_request_error",
            "message":"thinking.adaptive.display: Extra inputs are not permitted"}}),
    );
    let server =
        StubServer::start(vec![refused, anthropic_stop("one"), anthropic_stop("two")]).await;
    let m =
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()));
    run(&m, &[user("a")], &[], &opts()).await.0.unwrap();
    run(&m, &[user("b")], &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].json()["thinking"]["display"], "summarized");
    for request in &requests[1..] {
        assert_eq!(request.json()["thinking"], json!({"type":"adaptive"}));
    }
}

fn refusal(message: &str) -> Reply {
    Reply::json(
        400,
        &json!({"error":{"type":"invalid_request_error","message":message}}),
    )
}

/// Two calls that start together both send the field; each is asked again without it.
#[tokio::test]
async fn two_calls_refused_together_are_both_asked_again_without_the_field() {
    let tools = [tool_def("read")];
    for (provider, name, message, field) in [
        (
            "anthropic",
            "claude-opus-5-5",
            "thinking.adaptive.display: Extra inputs are not permitted",
            "/thinking/display",
        ),
        (
            "openai_chat",
            "gpt-4.1",
            "Unsupported parameter: stream_options",
            "/stream_options",
        ),
        (
            "openai_chat",
            "gpt-4.1",
            "Unsupported parameter: parallel_tool_calls",
            "/parallel_tool_calls",
        ),
        (
            "openai_chat",
            "gpt-4.1",
            "Unsupported parameter: max_completion_tokens",
            "/max_completion_tokens",
        ),
        (
            "openai_responses",
            "gpt-4.1",
            "Unsupported parameter: parallel_tool_calls",
            "/parallel_tool_calls",
        ),
    ] {
        let server = StubServer::start(vec![
            refusal(message),
            refusal(message),
            ok_for(provider, "one"),
            ok_for(provider, "two"),
        ])
        .await;
        // neither call hears of its refusal before both have sent the field
        server.hold_replies_until(2);
        let mut m = model(provider, name, &server);
        if provider == "anthropic" {
            m = m.with_reasoning_effort(Some("high".into()));
        }
        let history = [user("a")];
        let options = opts();
        let (a, b) = tokio::join!(
            run(&m, &history, &tools, &options),
            run(&m, &history, &tools, &options)
        );
        a.0.unwrap_or_else(|error| panic!("{provider} {field}: {error}"));
        b.0.unwrap_or_else(|error| panic!("{provider} {field}: {error}"));
        let requests = server.requests();
        assert_eq!(requests.len(), 4, "{provider} {field}");
        for (at, request) in requests.iter().enumerate() {
            assert_eq!(
                request.json().pointer(field).is_some(),
                at < 2,
                "{provider} {field} request {at}"
            );
        }
    }
}

/// The refusal need not say `thinking`.
#[tokio::test]
async fn a_refusal_naming_only_display_leaves_it_out() {
    let server = StubServer::start(vec![
        refusal("unknown field \"display\""),
        anthropic_stop("one"),
    ])
    .await;
    let m =
        model("anthropic", "claude-opus-5-5", &server).with_reasoning_effort(Some("high".into()));
    run(&m, &[user("a")], &[], &opts()).await.0.unwrap();
    assert!(server.requests()[1].json()["thinking"]
        .get("display")
        .is_none());
}

/// A Chat refusal that lists `thinking` and `display` is still about `stream_options`.
#[tokio::test]
async fn a_chat_refusal_listing_display_still_drops_stream_options() {
    let server = StubServer::start(vec![
        refusal("Unsupported parameter: stream_options. Supported: thinking, display"),
        ok_for("openai_chat", "one"),
    ])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    run(&m, &[user("a")], &[], &opts()).await.0.unwrap();
    assert!(server.requests()[1].json().get("stream_options").is_none());
}

#[tokio::test]
async fn the_oldest_images_over_the_models_count_per_request_become_notes() {
    use base64::Engine as _;
    use ish_models::wire::{WireMessage, WirePart};
    use ish_models::ModelBackend;
    let mut png = Vec::new();
    image::DynamicImage::new_rgb8(4, 4)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let image = WirePart::Image {
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(&png),
    };
    let user_with = |count: usize| {
        (0..count).fold(WireMessage::text("user", "look"), |message, _| {
            message.with_part(image.clone())
        })
    };
    // this model takes 100 images per request
    let messages = [
        user_with(2),
        WireMessage::text("assistant", "seen"),
        user_with(99),
    ];
    let server = StubServer::start(vec![anthropic_stop("x")]).await;
    let m = model("anthropic", "claude-opus-4-5", &server);
    m.call_messages(&messages, &[], None, &opts(), &mut |_| {})
        .await
        .unwrap();
    let sent = server.requests()[0].json();
    let kinds = |message: usize| -> Vec<String> {
        sent["messages"][message]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["type"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(kinds(0), ["text", "text", "image"]);
    assert_eq!(kinds(2).iter().filter(|kind| *kind == "image").count(), 99);
    let note = sent["messages"][0]["content"][1]["text"].as_str().unwrap();
    assert!(
        note.starts_with("[image not shown: over the limit of 100 images per request (image/png"),
        "{note}"
    );
}

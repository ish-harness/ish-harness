//! Reasoning replay, effort mapping, thinking budgets, caching and image placement on the wire.

mod common;
use common::*;
use ish_data_plane::types::{ChatMessage, MessagePart};
use ish_models::{CallKind, ModelCallOptions, ModelEvent, ModelReply, PromptCount};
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
    assert_eq!(first["thinking"]["type"], "enabled");
    assert_eq!(first["thinking"]["budget_tokens"], json!(32_768));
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
    // Anthropic: minimal -> low budget, xhigh/max -> high budget, default none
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
        let m = model("anthropic", "claude-sonnet-5-5", &server)
            .with_reasoning_effort(Some(effort.into()))
            .with_max_output_tokens(Some(64_000));
        run(&m, &[user("go")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        match budget {
            Some(b) => assert_eq!(body["thinking"]["budget_tokens"], json!(b), "{effort}"),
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
        assert_eq!(request.json()["thinking"]["budget_tokens"], json!(16_384));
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
        // Anthropic
        let server = StubServer::start(vec![anthropic_stop("x")]).await;
        let m = model("anthropic", "claude-sonnet-5-5", &server)
            .with_reasoning_effort(Some("high".into()));
        run(&m, &[user("sum")], &[], &options).await.0.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(body["thinking"]["budget_tokens"], json!(4096));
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
        model("anthropic", "claude-sonnet-5-5", &server).with_reasoning_effort(Some("high".into()));
    run(&m, &[user("sum")], &[], &options).await.0.unwrap();
    assert_eq!(server.requests()[0].json()["max_tokens"], json!(6768));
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

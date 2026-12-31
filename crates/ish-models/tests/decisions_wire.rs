//! `model.decide` on the wire: the Anthropic tool choice per model, a request's own deadline,
//! bounded replies and caller headers. All through the stub server.

mod common;
use common::*;
use ish_models::decisions::decide_from_args_async;
use serde_json::{json, Value};
use std::time::Duration;

fn args(provider: &str, model: &str, server: &StubServer) -> Value {
    let base_url = match provider {
        "anthropic" => format!("{}/v1", server.url()),
        _ => format!("{}/v1", server.url()),
    };
    json!({
        "provider": provider,
        "model": model,
        "base_url": base_url,
        "api_key": "test-key",
        "text": "Ticket 418 is open.",
        "questions": [{"type": "predicate", "name": "is_open", "instructions": "Is the ticket open?"}],
    })
}

fn anthropic_answer() -> Reply {
    Reply::json(
        200,
        &json!({"content":[{"type":"tool_use","id":"tu_1","name":"submit_decisions","input":{"is_open":true}}],"usage":{"input_tokens":10,"output_tokens":5}}),
    )
}

/// A decision's output count holds everything billed as output: Gemini reports thinking apart from
/// the candidates, and an OpenAI-style server may name the counts `prompt_tokens` and
/// `completion_tokens`.
#[tokio::test]
async fn a_decision_counts_thinking_and_completion_tokens_as_output() {
    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"candidates":[{"content":{"parts":[{"text":"{\"is_open\":true}"}]}}],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":6}}),
    )])
    .await;
    let result = decide_from_args_async(&args("gemini", "gemini-2.5-flash", &server))
        .await
        .unwrap();
    assert_eq!(result["input_tokens"], json!(10));
    assert_eq!(result["output_tokens"], json!(10));

    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"answers":[{"name":"is_open","probability":0.9}],"usage":{"prompt_tokens":12,"completion_tokens":7}}),
    )])
    .await;
    let result = decide_from_args_async(&args("openai", "gpt-4.1", &server))
        .await
        .unwrap();
    assert_eq!(result["input_tokens"], json!(12));
    assert_eq!(result["output_tokens"], json!(7));
}

/// A reply that arrived but holds no usable answer was billed all the same. A failed decision has
/// no result to carry its usage, so the error names it.
#[tokio::test]
async fn a_decision_reply_without_a_usable_answer_names_what_it_was_billed() {
    for (provider, name, body, expected) in [
        (
            "gemini",
            "gemini-2.5-flash",
            json!({"candidates":[{"content":{"parts":[{"text":"not json"}]}}],
                "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":6}}),
            " (the reply was billed: 10 input and 10 output tokens)",
        ),
        (
            "gemini",
            "gemini-2.5-flash",
            json!({"candidates":[],"usageMetadata":{"promptTokenCount":10}}),
            "Gemini generateContent returned no structured text (the reply was billed: 10 input and 0 output tokens)",
        ),
        (
            "openai",
            "gpt-4.1",
            json!({"answers":[],"usage":{"input_tokens":12,"output_tokens":7}}),
            "OpenAI Decisions API returned 0 answers for 1 questions (the reply was billed: 12 input and 7 output tokens)",
        ),
        (
            "anthropic",
            "claude-haiku-4-5",
            json!({"content":[{"type":"text","text":"It is open."}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}}),
            "Anthropic API returned 0 answers for 1 questions (the reply was billed: 10 input and 5 output tokens)",
        ),
        // a reply that reports no usage says nothing about a bill
        (
            "openai",
            "gpt-4.1",
            json!({"answers":[]}),
            "OpenAI Decisions API returned 0 answers for 1 questions",
        ),
    ] {
        let server = StubServer::start(vec![Reply::json(200, &body)]).await;
        let error = decide_from_args_async(&args(provider, name, &server))
            .await
            .unwrap_err();
        assert!(error.ends_with(expected), "{provider}: {error}");
    }
}

/// The client's debug text is for logs: it names no key and no caller header value.
#[test]
fn a_decisions_client_prints_no_key_and_no_header_value() {
    let mut client = ish_models::decisions::DecisionsClient::new(
        "anthropic".into(),
        "claude-haiku-4-5".into(),
        Some("https://user:url-pw@gateway.example/v1?token=url-token".into()),
        "sk-secret-key".into(),
    );
    client.extra_headers.insert(
        "x-gateway-auth",
        reqwest::header::HeaderValue::from_static("header-secret"),
    );
    let printed = format!("{client:?} {:#?}", client.clone());
    for secret in ["sk-secret-key", "header-secret", "url-pw", "url-token"] {
        assert!(!printed.contains(secret), "{secret}: {printed}");
    }
    for kept in ["claude-haiku-4-5", "gateway.example", "x-gateway-auth"] {
        assert!(printed.contains(kept), "{kept}: {printed}");
    }
}

/// A base URL that is not an http(s) URL with a host is a configuration error that does not
/// repeat the value (it can hold a proxy password), on every provider path.
#[tokio::test]
async fn a_decision_base_url_that_is_not_an_http_url_is_a_configuration_error() {
    for provider in ["openai", "anthropic", "gemini", "jev"] {
        for base in ["user:s3cr3t-pw@proxy.internal:8080/v1", "localhost:8080/v1"] {
            let mut request = json!({
                "provider": provider,
                "model": "m",
                "base_url": base,
                "api_key": "test-key",
                "text": "Ticket 418 is open.",
                "questions": [{"type": "predicate", "name": "is_open", "instructions": "Is the ticket open?"}],
            });
            request["retry_attempts"] = json!(0);
            let error = decide_from_args_async(&request).await.unwrap_err();
            assert_eq!(
                error,
                "ModelConfigurationError: base_url must be an http:// or https:// URL with a host",
                "{provider} {base}"
            );
        }
    }
}

#[tokio::test]
async fn anthropic_models_that_refuse_a_forced_tool_get_auto_with_a_strict_tool() {
    for (name, forced) in [
        ("claude-opus-5-5", false),
        ("claude-sonnet-5-5", false),
        ("claude-fable-5-2", false),
        ("claude-opus-5-6", false),
        ("claude-unknown-9", false),
        ("claude-opus-5", true),
        ("claude-mythos-preview", true),
        ("claude-haiku-4-5", true),
    ] {
        let server = StubServer::start(vec![anthropic_answer()]).await;
        let result = decide_from_args_async(&args("anthropic", name, &server))
            .await
            .unwrap();
        assert_eq!(result["answers"][0]["answer"], json!(true), "{name}");
        let body = server.requests()[0].json();
        let tool = &body["tools"][0];
        let content = body["messages"][0]["content"].as_str().unwrap().to_string();
        if forced {
            assert_eq!(
                body["tool_choice"],
                json!({"type":"tool","name":"submit_decisions"}),
                "{name}"
            );
            assert!(tool.get("strict").is_none(), "{name}");
        } else {
            assert_eq!(body["tool_choice"], json!({"type":"auto"}), "{name}");
            assert_eq!(tool["strict"], json!(true), "{name}");
            assert_eq!(tool["input_schema"]["additionalProperties"], json!(false));
            assert_eq!(tool["input_schema"]["required"], json!(["is_open"]));
            assert!(
                content.contains("calling the submit_decisions tool"),
                "{content}"
            );
        }
        // thinking: none where the tool is forced or the model thinks only when asked (and for
        // an unknown name); off where the model can be told; the lowest effort, with room for
        // it, where the model always thinks
        let (thinking, effort, max_tokens) = match name {
            "claude-sonnet-5-5" => (json!({"type":"between_tools"}), Value::Null, 1024),
            "claude-opus-5-5" | "claude-fable-5-2" | "claude-opus-5-6" => {
                (json!({"type":"adaptive"}), json!({"effort":"low"}), 5120)
            }
            // an unknown name may think though nothing is said about it: room, no field
            "claude-unknown-9" => (Value::Null, Value::Null, 5120),
            _ => (Value::Null, Value::Null, 1024),
        };
        assert_eq!(body["thinking"], thinking, "{name}");
        assert_eq!(body["output_config"], effort, "{name}");
        assert_eq!(body["max_tokens"], json!(max_tokens), "{name}");
    }
    // a reply without the tool call is still refused
    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"content":[{"type":"text","text":"yes"}],"usage":{"input_tokens":1,"output_tokens":1}}),
    )])
    .await;
    let error = decide_from_args_async(&args("anthropic", "claude-opus-5-5", &server))
        .await
        .unwrap_err();
    assert!(error.contains("0 answers for 1 questions"), "{error}");
}

/// A decision on a model that accepts no temperature but 1 goes without the caller's temperature;
/// one that takes it gets it as set.
#[tokio::test]
async fn a_decision_leaves_out_a_temperature_the_model_does_not_take() {
    for (name, temperature, sent) in [
        ("claude-opus-5-5", 0.2, None),
        ("claude-opus-4-8", 0.0, None),
        ("claude-mythos-preview", 0.2, None),
        ("claude-unknown-9", 0.2, None),
        ("claude-opus-5-5", 1.0, Some(1.0)),
        ("claude-haiku-4-5", 0.2, Some(0.2)),
        ("claude-sonnet-4-6", 0.0, Some(0.0)),
        ("glm-4.6", 0.2, Some(0.2)),
    ] {
        let server = StubServer::start(vec![anthropic_answer()]).await;
        let mut call = args("anthropic", name, &server);
        call["temperature"] = json!(temperature);
        let result = decide_from_args_async(&call).await.unwrap();
        assert_eq!(result["answers"][0]["answer"], json!(true), "{name}");
        let body = server.requests()[0].json();
        assert_eq!(
            body.get("temperature").and_then(Value::as_f64),
            sent,
            "{name} {temperature}: {body}"
        );
    }
}

/// A reply that holds the tool call but did not end in it is no answer: cut at `max_tokens`, or a
/// strict tool whose input never matched its schema.
#[tokio::test]
async fn a_decision_reply_that_did_not_end_in_the_tool_call_is_refused() {
    let reply = |stop_reason: &str| {
        let mut body = json!({"content":[{"type":"tool_use","id":"tu_1","name":"submit_decisions","input":{"is_open":true}}],"usage":{"input_tokens":10,"output_tokens":5}});
        body["stop_reason"] = json!(stop_reason);
        Reply::json(200, &body)
    };
    for stop_reason in [
        "schema_enforcement_failed",
        "max_tokens",
        "refusal",
        "end_turn",
    ] {
        let server = StubServer::start(vec![reply(stop_reason)]).await;
        let error = decide_from_args_async(&args("anthropic", "claude-opus-5-6", &server))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            format!("Anthropic API ended the reply with stop_reason '{stop_reason}' instead of the submit_decisions tool call (the reply was billed: 10 input and 5 output tokens)")
        );
        assert_eq!(server.request_count(), 1);
    }
    let server = StubServer::start(vec![reply("tool_use")]).await;
    let result = decide_from_args_async(&args("anthropic", "claude-opus-5-6", &server))
        .await
        .unwrap();
    assert_eq!(result["answers"][0]["answer"], json!(true));
}

#[tokio::test]
async fn a_decision_request_that_runs_out_its_own_deadline_is_not_repeated() {
    let server = StubServer::start(vec![
        anthropic_answer().with_delay_headers(Duration::from_secs(5)),
        anthropic_answer(),
    ])
    .await;
    let mut request = args("anthropic", "claude-haiku-4-5", &server);
    request["timeout"] = json!(0.3);
    request["retry_attempts"] = json!(3);
    // The same words every time: no second timer of the same length ends the call.
    assert_eq!(
        decide_from_args_async(&request).await.unwrap_err(),
        "Decisions API request failed: model.decide exceeded its deadline of 0.3 s"
    );
    assert_eq!(server.request_count(), 1);
}

/// A limit inside the call that is as long as the deadline never ends the call in its place: whether it is connecting,
/// waiting for the headers or reading the reply, and with many calls at once, the error is the deadline's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_deadline_of_a_decision_wins_over_every_limit_of_the_same_length() {
    // Accepts connections and never says a word: a TLS handshake there stays part of connecting.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connecting = format!("https://{}/v1", silent.local_addr().unwrap());
    let stalled = || {
        Reply::sse_slow(vec![
            (b"{".to_vec(), Duration::ZERO),
            (b"}".to_vec(), Duration::from_secs(5)),
        ])
    };
    let late = || anthropic_answer().with_delay_headers(Duration::from_secs(5));
    const CALLS: usize = 60;
    for (limit, reply) in [
        ("connect_timeout", None),
        ("headers_timeout", Some(&late as &dyn Fn() -> Reply)),
        ("idle_timeout", Some(&stalled)),
    ] {
        let server = StubServer::start(
            (0..CALLS)
                .filter_map(|_| reply.map(|reply| reply()))
                .collect(),
        )
        .await;
        let mut request = args("anthropic", "claude-haiku-4-5", &server);
        if reply.is_none() {
            request["base_url"] = json!(connecting);
        }
        request["timeout"] = json!(0.3);
        request[limit] = json!(0.3);
        request["retry_attempts"] = json!(3);
        let calls = (0..CALLS).map(|_| {
            let request = request.clone();
            tokio::spawn(async move { decide_from_args_async(&request).await.unwrap_err() })
        });
        for error in futures::future::join_all(calls).await {
            assert_eq!(
                error.unwrap(),
                "Decisions API request failed: model.decide exceeded its deadline of 0.3 s",
                "{limit}"
            );
        }
    }
}

/// `timeout` is one deadline for the whole call: retries and the waits between them end with it.
#[tokio::test]
async fn a_decision_call_has_one_deadline_for_every_attempt_and_wait() {
    let unavailable = || Reply::json(503, &json!({"error":"overloaded"}));
    let server = StubServer::start((0..11).map(|_| unavailable()).collect()).await;
    let mut request = args("anthropic", "claude-haiku-4-5", &server);
    request["timeout"] = json!(0.5);
    request["retry_attempts"] = json!(10);
    request["retry_backoff_base"] = json!(0.2);
    request["retry_backoff_max"] = json!(2.0);
    let started = std::time::Instant::now();
    let error = decide_from_args_async(&request).await.unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(
        error,
        "Decisions API request failed: model.decide exceeded its deadline of 0.5 s"
    );
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    // 0.2 s and 0.4 s of waiting fit in half a second; a third wait does not
    assert!(server.request_count() <= 3, "{}", server.request_count());
}

/// Every time field of `model.decide` has an upper bound; a value above it is refused before any
/// request, and the bound itself is accepted.
#[tokio::test]
async fn decision_time_fields_above_their_bounds_are_refused() {
    for (field, max) in [
        ("timeout", 600.0),
        ("connect_timeout", 60.0),
        ("headers_timeout", 600.0),
        ("idle_timeout", 600.0),
        ("retry_backoff_base", 60.0),
        ("retry_backoff_max", 300.0),
    ] {
        for value in [max + 0.5, 86_400.0, 1e300] {
            let server = StubServer::start(vec![]).await;
            let mut request = args("openai", "gpt-4.1", &server);
            request[field] = json!(value);
            let error = decide_from_args_async(&request).await.unwrap_err();
            assert_eq!(
                error,
                format!(
                    "ModelConfigurationError: model.decide {field} must be at most {max} seconds"
                ),
                "{field} {value}"
            );
            assert_eq!(server.request_count(), 0, "{field} {value}");
        }
        let server = StubServer::start(vec![anthropic_answer()]).await;
        let mut request = args("anthropic", "claude-haiku-4-5", &server);
        request[field] = json!(max);
        decide_from_args_async(&request).await.unwrap();
    }
    // more retries than the bound count as the bound: 1 request and 10 retries
    let unavailable = || Reply::json(503, &json!({"error":"overloaded"}));
    let server = StubServer::start((0..40).map(|_| unavailable()).collect()).await;
    let mut request = args("anthropic", "claude-haiku-4-5", &server);
    request["retry_attempts"] = json!(1_000_000);
    request["retry_backoff_base"] = json!(0.001);
    request["retry_backoff_max"] = json!(0.001);
    let error = decide_from_args_async(&request).await.unwrap_err();
    assert!(error.starts_with("Decisions API error (503"), "{error}");
    assert_eq!(server.request_count(), 11);
}

#[tokio::test]
async fn decision_replies_are_bounded_and_error_text_is_cut() {
    let huge = format!("{{\"error\":\"{}\"}}", "x".repeat(1024 * 1024));
    let server = StubServer::start(vec![Reply::text(400, &huge)]).await;
    let request = args("anthropic", "claude-haiku-4-5", &server);
    let error = decide_from_args_async(&request).await.unwrap_err();
    assert!(
        error.starts_with("Decisions API error (400 Bad Request): {\"error\":\"xxx"),
        "{}",
        &error[..80]
    );
    assert!(error.len() < 4 * 1024 + 64, "{}", error.len());
    assert!(error.ends_with("[truncated]"));

    let filler = "y".repeat(5 * 1024 * 1024);
    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"content":[{"type":"text","text":filler}]}),
    )])
    .await;
    let error = decide_from_args_async(&args("anthropic", "claude-haiku-4-5", &server))
        .await
        .unwrap_err();
    assert!(error.contains("larger than 4194304 bytes"), "{error}");
}

#[tokio::test]
async fn decision_headers_follow_the_model_call_rule() {
    let server = StubServer::start(vec![anthropic_answer()]).await;
    let mut request = args("anthropic", "claude-haiku-4-5", &server);
    request["extra_headers"] = json!({"anthropic-version": "from-the-caller", "x-trace": "kept"});
    decide_from_args_async(&request).await.unwrap();
    let sent = &server.requests()[0];
    assert_eq!(sent.header("x-api-key"), Some("test-key"));
    assert_eq!(sent.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(sent.header("x-trace"), Some("kept"));

    for (provider, name) in [
        ("openai", "gpt-4.1"),
        ("anthropic", "claude-haiku-4-5"),
        ("gemini", "gemini-2.5-flash"),
    ] {
        for (header, expected) in [
            ("Authorization", "carries the provider credential"),
            ("x-api-key", "carries the provider credential"),
            ("x-goog-api-key", "carries the provider credential"),
            ("Host", "cannot be overridden"),
            ("Content-Length", "cannot be overridden"),
            ("proxy-authorization", "cannot be overridden"),
        ] {
            let server = StubServer::start(vec![]).await;
            let mut request = args(provider, name, &server);
            request["extra_headers"] = json!({ header: "from-the-caller" });
            let error = decide_from_args_async(&request).await.unwrap_err();
            assert!(
                error.starts_with("ModelConfigurationError:") && error.contains(expected),
                "{provider} {header}: {error}"
            );
            assert!(!error.contains("from-the-caller"), "{error}");
            assert_eq!(server.request_count(), 0, "{provider} {header}");
        }
    }
}

#[tokio::test]
async fn decision_fields_of_the_wrong_kind_are_refused() {
    for (field, value, expected) in [
        (
            "timeout",
            json!(-1),
            "timeout must be a positive finite number",
        ),
        (
            "timeout",
            json!("5"),
            "timeout must be a positive finite number",
        ),
        (
            "retry_attempts",
            json!(-2),
            "retry_attempts must not be negative",
        ),
        (
            "retry_attempts",
            json!("2"),
            "retry_attempts must be an integer",
        ),
        (
            "temperature",
            json!("0.1"),
            "temperature must be a finite number",
        ),
    ] {
        let server = StubServer::start(vec![]).await;
        let mut request = args("openai", "gpt-4.1", &server);
        request[field] = value;
        let error = decide_from_args_async(&request).await.unwrap_err();
        assert!(error.contains(expected), "{field}: {error}");
        assert_eq!(server.request_count(), 0);
    }
}

/// A name the table does not know is asked with `auto` and no `thinking` field, and may think
/// anyway: it gets the room for that above the answer's limit.
#[tokio::test]
async fn a_decision_for_an_unknown_anthropic_name_leaves_room_for_thinking() {
    let server = StubServer::start(vec![anthropic_answer()]).await;
    decide_from_args_async(&args("anthropic", "claude-unknown-9", &server))
        .await
        .unwrap();
    let body = server.requests()[0].json();
    assert_eq!(body["max_tokens"], json!(1_024 + 4_096));
    assert!(body.get("thinking").is_none(), "{body}");
}

/// A strict schema can be refused (too complex to compile). The decision is then asked once more
/// without `strict`; the reply is still checked for every answer.
#[tokio::test]
async fn a_decision_whose_strict_schema_is_refused_is_asked_again_without_strict() {
    let server = StubServer::start(vec![
        Reply::json(400, &json!({"type":"error","error":{"type":"invalid_request_error","message":"Schema is too complex for compilation"}})),
        anthropic_answer(),
    ])
    .await;
    let result = decide_from_args_async(&args("anthropic", "claude-opus-5-5", &server))
        .await
        .unwrap();
    assert_eq!(result["answers"][0]["answer"], json!(true));
    assert_eq!(server.request_count(), 2);
    assert_eq!(
        server.requests()[0].json()["tools"][0]["strict"],
        json!(true)
    );
    assert!(server.requests()[1].json()["tools"][0]
        .get("strict")
        .is_none());

    // any other 400 is the answer
    let server = StubServer::start(vec![Reply::json(
        400,
        &json!({"error":{"message":"model: not found"}}),
    )])
    .await;
    let error = decide_from_args_async(&args("anthropic", "claude-opus-5-5", &server))
        .await
        .unwrap_err();
    assert!(error.contains("model: not found"), "{error}");
    assert_eq!(server.request_count(), 1);
}

/// Every question needs its own answer of the right kind: an absent property is not `null`, and a
/// predicate takes a boolean, a choice or a score one of its values.
#[tokio::test]
async fn a_decision_answer_that_is_absent_or_of_the_wrong_kind_is_refused() {
    let tool = |input: Value| {
        Reply::json(
            200,
            &json!({"content":[{"type":"tool_use","id":"tu_1","name":"submit_decisions","input":input}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}}),
        )
    };
    let questions = json!([
        {"type": "predicate", "name": "is_open", "instructions": "Open?"},
        {"type": "choice", "name": "team", "instructions": "Whose?", "choices": ["web", "api"]},
        {"type": "score", "name": "urgency", "instructions": "How urgent?", "levels": ["low", "high"]},
    ]);
    for (input, bad) in [
        (json!({"is_open": true, "team": "web"}), "urgency"),
        (
            json!({"is_open": "maybe", "team": "web", "urgency": "low"}),
            "is_open",
        ),
        (
            json!({"is_open": true, "team": "ops", "urgency": "low"}),
            "team",
        ),
        (
            json!({"is_open": true, "team": "web", "urgency": 2}),
            "urgency",
        ),
    ] {
        for (provider, name, label) in [
            ("anthropic", "claude-haiku-4-5", "Anthropic"),
            ("gemini", "gemini-2.5-flash", "Gemini"),
        ] {
            let reply = if provider == "anthropic" {
                tool(input.clone())
            } else {
                Reply::json(
                    200,
                    &json!({"candidates":[{"content":{"parts":[{"text":input.to_string()}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}),
                )
            };
            let server = StubServer::start(vec![reply]).await;
            let mut request = args(provider, name, &server);
            request["questions"] = questions.clone();
            let error = decide_from_args_async(&request).await.unwrap_err();
            assert_eq!(
                error,
                format!("{label} reply omitted or mistyped answer '{bad}' (the reply was billed: 10 input and 5 output tokens)")
            );
        }
    }
    // after the retry without `strict` the same rule holds
    let server = StubServer::start(vec![
        Reply::json(
            400,
            &json!({"error":{"message":"Schema is too complex for compilation"}}),
        ),
        tool(json!({"is_open": true, "team": "web"})),
    ])
    .await;
    let mut request = args("anthropic", "claude-opus-5-5", &server);
    request["questions"] = questions.clone();
    let error = decide_from_args_async(&request).await.unwrap_err();
    assert!(
        error.starts_with(
            "Anthropic reply omitted or mistyped answer 'urgency' (the reply was billed"
        ),
        "{error}"
    );
}

/// Only a refusal of the schema is asked again: other 400s name a schema field or hold a word
/// such as "restricted", and a second request would get the same answer.
#[tokio::test]
async fn a_refusal_that_is_not_about_the_schema_is_not_asked_again() {
    for message in [
        "Your organization is restricted from using this model",
        "tools.0.input_schema: Extra inputs are not permitted",
        "max_tokens must be strictly positive",
    ] {
        let server = StubServer::start(vec![Reply::json(
            400,
            &json!({"error":{"message":message}}),
        )])
        .await;
        let request = args("anthropic", "claude-opus-5-5", &server);
        decide_from_args_async(&request).await.unwrap_err();
        assert_eq!(server.request_count(), 1, "{message}");
    }
}

/// A decision whose response headers never came is not sent again: the abandoned request is
/// probably still billed. 501 and 505 say the server will not serve the request at all.
#[tokio::test]
async fn a_decision_is_not_repeated_after_a_headers_timeout_or_a_501_or_505() {
    let slow = anthropic_answer().with_delay_headers(Duration::from_millis(600));
    let server = StubServer::start(vec![slow, anthropic_answer()]).await;
    let mut request = args("anthropic", "claude-haiku-4-5", &server);
    request["headers_timeout"] = json!(0.2);
    request["retry_backoff_base"] = json!(0.001);
    let error = decide_from_args_async(&request).await.unwrap_err();
    assert_eq!(
        error,
        "Decisions API request failed: HTTP request error: no response headers within 0.2 s"
    );
    assert_eq!(server.request_count(), 1);
    for status in [501, 505] {
        let server = StubServer::start(vec![Reply::text(status, "no"), anthropic_answer()]).await;
        let mut request = args("anthropic", "claude-haiku-4-5", &server);
        request["retry_backoff_base"] = json!(0.001);
        let error = decide_from_args_async(&request).await.unwrap_err();
        assert!(
            error.starts_with(&format!("Decisions API error ({status}")),
            "{error}"
        );
        assert_eq!(server.request_count(), 1, "{status}");
    }
}

/// A decision result says when the temperature was not sent. From API version 2026-10-21 none is
/// accepted, 1 included; a Claude 3 name the model table lacks still takes one before that.
#[tokio::test]
async fn a_decision_says_when_it_left_the_temperature_out() {
    for (name, temperature, version, sent) in [
        ("claude-opus-5-5", 0.5, None, false),
        ("claude-opus-5-5", 1.0, None, true),
        ("claude-haiku-4-5", 0.5, None, true),
        ("claude-3-9-sonnet", 0.5, None, true),
        ("claude-haiku-4-5", 1.0, Some("2026-10-21"), false),
        // not a dated version: it says nothing about the temperature
        ("claude-haiku-4-5", 0.5, Some("vertex-2023-10-16"), true),
    ] {
        let server = StubServer::start(vec![anthropic_answer()]).await;
        let mut request = args("anthropic", name, &server);
        request["temperature"] = json!(temperature);
        if let Some(version) = version {
            request["anthropic_version"] = json!(version);
        }
        let response = decide_from_args_async(&request).await.unwrap();
        let body = server.requests()[0].json();
        assert_eq!(
            body.get("temperature").is_some(),
            sent,
            "{name} {temperature}"
        );
        let codes: Vec<&str> = response["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| warning["code"].as_str().unwrap())
            .collect();
        let expected: &[&str] = if sent { &[] } else { &["temperature_dropped"] };
        assert_eq!(codes, expected, "{name} {temperature}");
    }
}

/// A Claude 3 name the model table lacks is an old model, not a current one: it takes a forced
/// tool choice and does not think, so no room is added for thinking.
#[tokio::test]
async fn a_decision_for_an_unlisted_claude_3_name_forces_the_tool() {
    let server = StubServer::start(vec![anthropic_answer()]).await;
    let request = args("anthropic", "claude-3-9-sonnet", &server);
    decide_from_args_async(&request).await.unwrap();
    let body = server.requests()[0].json();
    assert_eq!(
        body["tool_choice"],
        json!({"type":"tool","name":"submit_decisions"})
    );
    assert_eq!(body["max_tokens"], json!(1024));
}

/// The stop reason is the provider's text: cleaned and cut like an error body.
#[tokio::test]
async fn a_stop_reason_in_an_error_is_cleaned_and_bounded() {
    let reason = format!("sk-echo-0123456789 {}", "x".repeat(8_000));
    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"content":[],"stop_reason":reason,"usage":{"input_tokens":1,"output_tokens":1}}),
    )])
    .await;
    let mut request = args("anthropic", "claude-haiku-4-5", &server);
    request["api_key"] = json!("sk-echo-0123456789");
    let error = decide_from_args_async(&request).await.unwrap_err();
    assert!(!error.contains("sk-echo"), "{}", &error[..200]);
    assert!(error.len() < 4 * 1024 + 256, "{}", error.len());
}

/// Gemini may return thought parts before the answer: they are not part of it.
#[tokio::test]
async fn a_gemini_decision_skips_thought_parts() {
    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"candidates":[{"content":{"parts":[
            {"thought":true,"text":"Ticket 418 is open, so the answer is true."},
            {"text":"{\"is_open\":true}"}
        ]}}]}),
    )])
    .await;
    let result = decide_from_args_async(&args("gemini", "gemini-2.5-flash", &server))
        .await
        .unwrap();
    assert_eq!(result["answers"][0]["answer"], json!(true));
}

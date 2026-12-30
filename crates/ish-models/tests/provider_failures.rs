//! How a model call ends when the provider misbehaves: error bodies that stall or are huge, fields
//! refused with 422, a deadline that ends a stream after it reported usage, a deadline across
//! attempts, a `Retry-After` longer than retries allow, a server that ignores `stream: true`, and
//! caller headers that name ish's own. All through the stub server.

mod common;
use common::stub_server::{Body, Chunk};
use common::*;
use ish_models::{ModelCallOptions, ModelError, TransportOptions};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn opts() -> ModelCallOptions {
    ModelCallOptions::default()
}

fn transport(config: Value) -> TransportOptions {
    TransportOptions::from_config(&config).unwrap()
}

/// A reply with this status whose body is `chunks`, each after its delay; the body is never ended
/// when `complete` is false.
fn chunked(status: u16, chunks: Vec<(&[u8], Duration)>, complete: bool) -> Reply {
    Reply {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Body::Stream {
            chunks: chunks
                .into_iter()
                .map(|(bytes, delay_before)| Chunk {
                    bytes: bytes.to_vec(),
                    delay_before,
                })
                .collect(),
            complete,
        },
        delay_headers: Duration::ZERO,
    }
}

#[tokio::test]
async fn an_error_body_that_stalls_ends_at_the_idle_limit_with_what_arrived() {
    let server = StubServer::start(vec![chunked(
        502,
        vec![
            (b"{\"error\":\"upstream ", Duration::ZERO),
            (b"gone\"}", Duration::from_secs(60)),
        ],
        true,
    )])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server)
        .with_transport_options(transport(json!({"idle_timeout": 0.3})))
        .with_retry_attempts(0);
    let started = Instant::now();
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    match error.cause() {
        ModelError::ProviderResponse {
            status, message, ..
        } => {
            assert_eq!(*status, Some(502));
            assert!(message.starts_with("{\"error\":\"upstream "), "{message}");
            assert!(message.ends_with("[truncated]"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_huge_error_body_is_read_to_64_kib_and_repeated_to_4_kib() {
    let body = format!("{{\"error\":\"{}\"}}", "x".repeat(1024 * 1024));
    let server = StubServer::start(vec![Reply::text(500, &body)]).await;
    let m = model("openai_chat", "gpt-4.1", &server).with_retry_attempts(0);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    let ModelError::ProviderResponse { message, .. } = error.cause() else {
        panic!("{error:?}");
    };
    assert!(message.len() <= 4 * 1024 + 16, "{}", message.len());
    assert!(message.ends_with("[truncated]"));
}

/// The read of an error body stops at 64 KiB: a server that sends more and then keeps the body
/// open is not waited for.
#[tokio::test]
async fn an_error_body_is_not_read_past_64_kib() {
    let head = format!("{{\"error\":\"{}", "x".repeat(200 * 1024));
    let server = StubServer::start(vec![chunked(
        500,
        vec![
            (head.as_bytes(), Duration::ZERO),
            (b"\"}", Duration::from_secs(60)),
        ],
        true,
    )])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server)
        .with_transport_options(transport(json!({"idle_timeout": 20})))
        .with_retry_attempts(0);
    let started = Instant::now();
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let ModelError::ProviderResponse {
        status, message, ..
    } = error.cause()
    else {
        panic!("{error:?}");
    };
    assert_eq!(*status, Some(500));
    assert!(
        message.starts_with("{\"error\":\"xxx"),
        "{}",
        &message[..40]
    );
    assert!(message.ends_with("[truncated]"));
}

#[tokio::test]
async fn fields_refused_with_422_are_dropped_and_the_call_retried() {
    // pydantic's wording, as FastAPI-based servers send it with 422
    let refusal = |field: &str| {
        Reply::json(
            422,
            &json!({"detail":[{"type":"extra_forbidden","loc":["body",field],"msg":"Extra inputs are not permitted","input":{"include_usage":true}}]}),
        )
    };
    let server = StubServer::start(vec![refusal("stream_options"), chat_stop("ok")]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert!(requests[0].json().get("stream_options").is_some());
    assert!(requests[1].json().get("stream_options").is_none());

    let server = StubServer::start(vec![refusal("max_completion_tokens"), chat_stop("ok")]).await;
    let m = model("openai_chat", "gpt-4.1", &server).with_max_output_tokens(Some(1000));
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    let second = server.requests()[1].json();
    assert!(second.get("max_completion_tokens").is_none());
    assert_eq!(second["max_tokens"], json!(1000));
}

#[tokio::test]
async fn a_tgi_422_for_a_too_large_limit_halves_it() {
    let server = StubServer::start(vec![
        Reply::json(
            422,
            &json!({"error":"Input validation error: `inputs` tokens + `max_new_tokens` must be <= 4096. Given: 3000 `inputs` tokens and 2000 `max_new_tokens`","error_type":"validation"}),
        ),
        chat_stop("ok"),
    ])
    .await;
    let m = model("openai_chat", "tgi-model", &server).with_max_output_tokens(Some(2000));
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(
        server.requests()[1].json()["max_completion_tokens"],
        json!(1000)
    );
}

#[tokio::test]
async fn a_deadline_that_ends_a_stream_keeps_the_usage_it_had_reported() {
    let start = sse_frame(
        Some("message_start"),
        &json!({"type":"message_start","message":{"usage":{"input_tokens":150000,"output_tokens":1}}})
            .to_string(),
    );
    let text = sse_frame(
        Some("content_block_delta"),
        &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"late"}})
            .to_string(),
    );
    let server = StubServer::start(vec![Reply::sse_slow(vec![
        (start, Duration::ZERO),
        (text, Duration::from_secs(60)),
    ])])
    .await;
    // long enough for a slow machine to read the first chunk, far short of the second
    let m = model("anthropic", "claude-haiku-4-5", &server).with_timeout_seconds(5.0);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert!(
        matches!(error.cause(), ModelError::RequestTransport(message) if message.contains("deadline")),
        "{error:?}"
    );
    let failed = error.failed_attempts();
    assert_eq!(failed.len(), 1, "{error:?}");
    assert_eq!(failed[0].prompt_tokens, 150_000);
}

#[tokio::test]
async fn the_timeout_is_one_deadline_for_every_attempt_and_wait() {
    // the first attempt fails at once; the 1 s backoff would end past the 0.5 s deadline
    let server = StubServer::start(vec![Reply::text(503, "busy"), chat_stop("ok")]).await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock).with_timeout_seconds(0.5);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert!(
        matches!(error.cause(), ModelError::RequestTransport(message) if message.contains("deadline")),
        "{error:?}"
    );
    assert_eq!(server.request_count(), 1);
    assert!(clock.recorded().is_empty());
}

#[tokio::test]
async fn a_timeout_that_is_not_a_positive_number_is_a_configuration_error() {
    for seconds in [-1.0, 0.0, f64::NAN, f64::NEG_INFINITY] {
        let server = StubServer::start(vec![chat_stop("x")]).await;
        let m = model("openai_chat", "gpt-4.1", &server).with_timeout_seconds(seconds);
        let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
        assert!(
            matches!(error.cause(), ModelError::Configuration(message) if message == "timeout must be a positive finite number"),
            "{seconds}: {error:?}"
        );
        assert_eq!(server.request_count(), 0, "{seconds}");
    }
}

/// Without a deadline a call waits as long as the provider asks, also above the backoff maximum, and
/// says so; above 600 s it ends, and the error names the seconds.
#[tokio::test]
async fn a_retry_after_is_waited_for_up_to_600_seconds_and_ends_the_call_above() {
    let slow = |asked: &str| {
        vec![
            Reply::text(429, "slow").with_header("retry-after", asked),
            chat_stop("ok"),
        ]
    };
    for asked in [120_u64, 600] {
        let server = StubServer::start(slow(&asked.to_string())).await;
        let clock = FakeClock::new(0.0);
        let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
        let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
        result.unwrap();
        assert_eq!(clock.recorded(), vec![asked as f64]);
        assert_eq!(server.request_count(), 2);
        let told = events.iter().find_map(|event| match event {
            ish_models::ModelEvent::Retry {
                reason, delay_ms, ..
            } => Some((reason.clone(), *delay_ms)),
            _ => None,
        });
        let reason = format!("HTTP 429: the provider asked to wait {asked} s");
        assert_eq!(told, Some((reason, asked * 1_000)));
    }

    let server = StubServer::start(slow("601")).await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    let ModelError::ProviderResponse {
        status, message, ..
    } = error.cause()
    else {
        panic!("{error:?}");
    };
    assert_eq!(*status, Some(429));
    assert!(
        message.contains("asked to wait 601 s before a retry, longer than a call without a timeout waits (600 s)"),
        "{message}"
    );
    assert_eq!(server.request_count(), 1);
    assert!(clock.recorded().is_empty());
}

/// A call with a deadline waits for a `Retry-After` as long as the deadline leaves the time, also
/// above the backoff maximum; one the deadline cannot hold ends the call with what was asked.
#[tokio::test]
async fn a_retry_after_is_honoured_up_to_the_deadline_and_refused_past_it() {
    let server = StubServer::start(vec![
        Reply::text(429, "slow").with_header("retry-after", "120"),
        chat_stop("ok"),
    ])
    .await;
    let clock = FakeClock::new(0.5);
    let m =
        with_clock(model("openai_chat", "gpt-4.1", &server), &clock).with_timeout_seconds(600.0);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(clock.recorded(), vec![135.0]);
    assert_eq!(server.request_count(), 2);

    for (retry_after, timeout) in [("30", 5.0), ("120", 100.0)] {
        let server = StubServer::start(vec![
            Reply::text(429, "slow").with_header("retry-after", retry_after),
            chat_stop("ok"),
        ])
        .await;
        let clock = FakeClock::new(0.0);
        let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock)
            .with_timeout_seconds(timeout);
        let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
        let ModelError::ProviderResponse {
            status, message, ..
        } = error.cause()
        else {
            panic!("{error:?}");
        };
        assert_eq!(*status, Some(429));
        assert!(
            message.starts_with(&format!(
                "HTTP 429: the provider asked to wait {retry_after} s before a retry; the wait of "
            )) && message.ends_with(&format!(" s left of the request deadline ({timeout:.1} s)")),
            "{message}"
        );
        assert_eq!(server.request_count(), 1);
        assert!(clock.recorded().is_empty());
    }
}

/// The asked time fits the deadline and the wait with its jitter does not: the error says which.
#[tokio::test]
async fn a_retry_after_that_fits_but_not_with_its_jitter_is_reported_as_the_wait() {
    let server = StubServer::start(vec![
        Reply::text(429, "slow").with_header("retry-after", "10"),
        chat_stop("ok"),
    ])
    .await;
    let clock = FakeClock::new(0.96);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock).with_timeout_seconds(11.0);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    let ModelError::ProviderResponse { message, .. } = error.cause() else {
        panic!("{error:?}");
    };
    assert!(
        message.contains(
            "the provider asked to wait 10 s before a retry; the wait of 12.4 s with jitter does not fit in the "
        ),
        "{message}"
    );
    assert!(!message.contains("longer than"), "{message}");
}

#[tokio::test]
async fn a_retry_after_gets_jitter_but_never_an_earlier_retry() {
    let server = StubServer::start(vec![
        Reply::text(429, "slow").with_header("retry-after", "4"),
        chat_stop("ok"),
    ])
    .await;
    let clock = FakeClock::new(0.5);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(clock.recorded(), vec![4.5]);
}

/// A base URL that is not an http(s) URL with a host can never be reached: it is a configuration
/// error at once, not a transport failure repeated `retry_attempts` times, and its text, which
/// can hold a proxy password, is not repeated.
#[tokio::test]
async fn a_base_url_that_is_not_an_http_url_is_a_configuration_error() {
    for base in [
        "localhost:8080/v1",
        "user:s3cr3t-pw@proxy.internal:8080/v1",
        "ftp://files.internal/v1",
        "/v1",
        "not a url",
    ] {
        for provider in ["openai_chat", "openai_responses", "anthropic", "gemini"] {
            let mut m = ish_models::ProviderModel::new(
                provider.into(),
                "m".into(),
                base.into(),
                "k".into(),
                None,
            );
            m.retry_attempts = 1;
            let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
            let error = result.expect_err("no such endpoint");
            assert!(
                matches!(error, ModelError::Configuration(_)),
                "{provider} {base}: {error:?}"
            );
            let seen = format!("{error} {error:?} {events:?}");
            assert!(
                seen.contains("base_url must be an http:// or https:// URL with a host"),
                "{seen}"
            );
            assert!(!seen.contains("s3cr3t-pw"), "{seen}");
            assert!(events.is_empty(), "{provider} {base}: {events:?}");
        }
    }
}

#[tokio::test]
async fn a_server_that_ignores_stream_true_gets_one_clear_error_and_no_retries() {
    let server = StubServer::start(vec![Reply::json(
        200,
        &json!({"id":"x","choices":[{"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}),
    )])
    .await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    let ModelError::ProviderResponse { message, .. } = error.cause() else {
        panic!("{error:?}");
    };
    assert!(message.contains("instead of an event stream"), "{message}");
    assert!(message.contains("hello"), "{message}");
    assert_eq!(server.request_count(), 1);
}

/// The reply a server sent as one JSON body was produced and billed: the error carries the usage
/// that body reports, in each protocol's shape.
#[tokio::test]
async fn a_reply_sent_as_one_json_body_keeps_the_usage_it_reports() {
    for (provider, name, body, expected) in [
        (
            "openai_chat",
            "gpt-4.1",
            json!({"choices":[{"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":120,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":20},"completion_tokens_details":{"reasoning_tokens":8}}}),
            (120, 20, 0, 30, 8),
        ),
        // a reply that only thought
        (
            "gemini",
            "gemini-2.5-flash",
            json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":120,"thoughtsTokenCount":8}}),
            (120, 0, 0, 8, 8),
        ),
        // the cached count under the name some Chat servers give it
        (
            "openai_chat",
            "gpt-4.1",
            json!({"choices":[{"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":120,"completion_tokens":30,"prompt_cache_hit_tokens":20}}),
            (120, 20, 0, 30, 0),
        ),
        // reasoning reported outside `completion_tokens`, as the stream parser counts it
        (
            "openai_chat",
            "grok-4",
            json!({"choices":[{"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":35,"completion_tokens_details":{"reasoning_tokens":20}}}),
            (10, 0, 0, 25, 20),
        ),
        (
            "openai_responses",
            "gpt-4.1",
            json!({"object":"response","status":"completed","output":[],
                "usage":{"input_tokens":120,"output_tokens":30,"input_tokens_details":{"cached_tokens":20},"output_tokens_details":{"reasoning_tokens":8}}}),
            (120, 20, 0, 30, 8),
        ),
        (
            "anthropic",
            "claude-haiku-4-5",
            json!({"type":"message","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn",
                "usage":{"input_tokens":100,"cache_read_input_tokens":20,"cache_creation_input_tokens":5,"output_tokens":30}}),
            (125, 20, 5, 30, 0),
        ),
        (
            "gemini",
            "gemini-2.5-flash",
            json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":120,"cachedContentTokenCount":20,"candidatesTokenCount":22,"thoughtsTokenCount":8}}),
            (120, 20, 0, 30, 8),
        ),
    ] {
        let server = StubServer::start(vec![Reply::json(200, &body)]).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
        assert!(
            error.to_string().contains("instead of an event stream"),
            "{provider}: {error}"
        );
        let failed = error.failed_attempts();
        assert_eq!(failed.len(), 1, "{provider}: {error:?}");
        assert_eq!(
            (
                failed[0].prompt_tokens,
                failed[0].cached_prompt_tokens,
                failed[0].cache_write_tokens,
                failed[0].completion_tokens,
                failed[0].reasoning_tokens,
            ),
            expected,
            "{provider}"
        );
        assert_eq!(server.request_count(), 1, "{provider}");
    }
}

/// An attempt whose stream broke before any usage arrived, on a gateway that had already named
/// its price in a response header, is recorded with that price.
#[tokio::test]
async fn a_failed_attempt_that_reported_only_a_price_is_recorded() {
    let server = StubServer::start(vec![
        broken("openai_chat", "par").with_header("x-litellm-response-cost", "0.0125"),
        chat_stop("whole"),
    ])
    .await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(reply.failed_attempts.len(), 1, "{reply:?}");
    assert_eq!(reply.failed_attempts[0].estimated_cost_usd, Some(0.0125));
    assert_eq!(reply.failed_attempts[0].prompt_tokens, 0);
}

#[tokio::test]
async fn caller_headers_cannot_name_the_credential_the_proxy_or_the_framing() {
    // ish's own headers replace a caller header of the same name; other headers are kept
    for (provider, header, expected) in [
        ("anthropic", "anthropic-version", "2023-06-01"),
        ("openai_chat", "content-type", "application/json"),
    ] {
        let server = StubServer::start(vec![ok_for(provider, "x")]).await;
        let extra = json!({ header: "from-the-caller", "x-trace": "kept" });
        let m = model(provider, "m", &server).with_gateway_options(Some(&extra), None, None);
        run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
        let request = &server.requests()[0];
        assert_eq!(
            request.header(header),
            Some(expected),
            "{provider} {header}"
        );
        assert_eq!(request.header("x-trace"), Some("kept"));
    }
    // the credential headers of every protocol are refused for every provider, and so are the
    // proxy's and the HTTP client's: no request is sent
    for provider in ["openai_chat", "openai_responses", "anthropic", "gemini"] {
        for (header, expected) in [
            ("Authorization", "carries the provider credential"),
            ("x-api-key", "carries the provider credential"),
            ("X-Goog-Api-Key", "carries the provider credential"),
            ("Host", "is set by the HTTP client"),
            ("content-length", "is set by the HTTP client"),
            ("Transfer-Encoding", "is set by the HTTP client"),
            ("proxy-authorization", "is set by the HTTP client"),
            ("Proxy-Connection", "is set by the HTTP client"),
        ] {
            let server = StubServer::start(vec![]).await;
            let extra = json!({ header: "from-the-caller", "x-trace": "kept" });
            let m = model(provider, "m", &server).with_gateway_options(Some(&extra), None, None);
            let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
            assert!(
                matches!(error.cause(), ModelError::Configuration(_)),
                "{provider} {header}: {error:?}"
            );
            let text = error.to_string();
            assert!(
                text.contains(&format!("extra header '{header}' {expected}")),
                "{provider} {header}: {text}"
            );
            assert!(!text.contains("from-the-caller"), "{text}");
            assert_eq!(server.request_count(), 0, "{provider} {header}");
        }
    }
    // a model without a key of its own is no exception
    let server = StubServer::start(vec![]).await;
    let extra = json!({"authorization": "Bearer gateway-token"});
    let m = ish_models::ProviderModel::new(
        "openai_chat".into(),
        "m".into(),
        format!("{}/v1", server.url()),
        String::new(),
        None,
    )
    .with_gateway_options(Some(&extra), None, None);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("carries the provider credential"),
        "{error}"
    );
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn an_endpoint_that_refuses_encrypted_reasoning_or_parallel_calls_gets_neither_again() {
    let server = StubServer::start(vec![
        Reply::json(
            400,
            &json!({"error":{"message":"Encrypted content is not supported with this model.","type":"invalid_request_error","param":"include","code":"unsupported_value"}}),
        ),
        responses_stop("ok"),
        responses_stop("again"),
    ])
    .await;
    let m = model("openai_responses", "gpt-4o", &server);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].json()["include"],
        json!(["reasoning.encrypted_content"])
    );
    assert!(requests[1].json().get("include").is_none());
    assert!(requests[2].json().get("include").is_none());

    for provider in ["openai_chat", "openai_responses"] {
        let server = StubServer::start(vec![
            Reply::json(
                422,
                &json!({"detail":[{"type":"extra_forbidden","loc":["body","parallel_tool_calls"],"msg":"Extra inputs are not permitted"}]}),
            ),
            ok_for(provider, "ok"),
        ])
        .await;
        let m = model(provider, "local-model", &server);
        run(&m, &[user("hi")], &[tool_def("read")], &opts())
            .await
            .0
            .unwrap();
        let requests = server.requests();
        assert_eq!(
            requests[0].json()["parallel_tool_calls"],
            json!(true),
            "{provider}"
        );
        assert!(
            requests[1].json().get("parallel_tool_calls").is_none(),
            "{provider}"
        );
        assert!(requests[1].json().get("tools").is_some(), "{provider}");
    }
}

#[tokio::test]
async fn reasoning_tokens_reported_outside_the_completion_count_are_added_to_it() {
    // (prompt, completion, reasoning, total) -> completion recorded
    for (completion, reasoning, total, expected) in [
        // inside, as OpenAI reports them
        (300, 200, Some(310), 300),
        (300, 200, None, 300),
        // outside: the total says so, or there is more reasoning than completion
        (14, 310, Some(334), 324),
        (14, 310, None, 324),
        (100, 50, Some(160), 150),
    ] {
        let mut usage = json!({"prompt_tokens":10,"completion_tokens":completion,
            "completion_tokens_details":{"reasoning_tokens":reasoning}});
        if let Some(total) = total {
            usage["total_tokens"] = json!(total);
        }
        let server = StubServer::start(vec![chat_chunks(
            vec![json!({"content":"x"})],
            "stop",
            Some(usage),
        )])
        .await;
        let m = model("openai_chat", "grok-4", &server);
        let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
        assert_eq!(
            reply.response.completion_tokens, expected,
            "{completion} {reasoning} {total:?}"
        );
        assert_eq!(reply.response.reasoning_tokens, reasoning);
    }
}

fn cascade_of(first: &StubServer, second: &StubServer) -> ish_models::ModelCascade {
    ish_models::ModelCascade {
        providers: vec![
            std::sync::Arc::new(model("openai_chat", "gpt-4.1", first).with_retry_attempts(0)),
            std::sync::Arc::new(model("openai_chat", "gpt-4.1", second)),
        ],
    }
}

async fn run_cascade(
    cascade: &ish_models::ModelCascade,
) -> Result<ish_models::ModelReply, ModelError> {
    use ish_models::ModelBackend;
    cascade
        .call(&[user("hi")], &[], None, &opts(), &mut |_| {})
        .await
}

#[tokio::test]
async fn a_cascade_falls_over_a_member_with_a_refused_account_or_key_or_a_retired_model() {
    for status in [401, 402, 403, 404] {
        let first = StubServer::start(vec![Reply::text(status, "nope")]).await;
        let second = StubServer::start(vec![chat_stop("from the second")]).await;
        let cascade = cascade_of(&first, &second);
        let reply = run_cascade(&cascade).await.unwrap();
        assert_eq!(
            reply.response.content.as_deref(),
            Some("from the second"),
            "{status}"
        );
    }
    // a request the provider cannot take still stops it: the next member would refuse it too
    let first = StubServer::start(vec![Reply::text(400, "bad request")]).await;
    let second = StubServer::start(vec![chat_stop("x")]).await;
    let cascade = cascade_of(&first, &second);
    assert!(run_cascade(&cascade).await.is_err());
    assert_eq!(second.request_count(), 0);
}

/// A JSON body longer than what an error repeats is no stream either: the call is not repeated (the
/// reply would be billed again), and the usage at the end of the body is kept.
#[tokio::test]
async fn a_long_json_body_instead_of_a_stream_is_not_asked_for_again() {
    let body = format!(
        r#"{{"choices":[{{"message":{{"role":"assistant","content":"{}"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":120,"completion_tokens":30}}}}"#,
        "x".repeat(200 * 1024)
    );
    let server = StubServer::start(vec![Reply::text(200, &body), Reply::text(200, &body)]).await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert_eq!(server.request_count(), 1, "{error}");
    let ModelError::ProviderResponse { message, .. } = error.cause() else {
        panic!("{error:?}");
    };
    assert!(message.contains("instead of an event stream"), "{message}");
    assert!(message.contains("\"choices\""), "{message}");
    assert!(message.len() < 8 * 1024, "{}", message.len());
    let billed = error.failed_attempts();
    assert_eq!(
        (billed[0].prompt_tokens, billed[0].completion_tokens),
        (120, 30)
    );
}

/// A key no header can carry (a line break read from a file) is named as the fault, and nothing is
/// sent without it.
#[tokio::test]
async fn an_api_key_no_header_can_carry_is_refused_and_never_repeated() {
    for provider in ["openai_chat", "openai_responses", "anthropic", "gemini"] {
        let server = StubServer::start(vec![Reply::status_only(401)]).await;
        let mut m = model(provider, "m", &server);
        m.api_key = "s3cr3t-key\n".into();
        let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
        let error = result.expect_err("no credential can be sent");
        assert!(
            matches!(error, ModelError::Configuration(_)),
            "{provider}: {error:?}"
        );
        let seen = format!("{error} {error:?} {events:?}");
        assert!(seen.contains("api_key"), "{seen}");
        assert!(!seen.contains("s3cr3t-key"), "{seen}");
        assert_eq!(server.request_count(), 0, "{provider}");
    }
}

/// A gateway's cost sits in the reply's `usage`, which the Responses protocol nests in `response`.
#[tokio::test]
async fn a_gateway_cost_in_a_responses_reply_is_read() {
    let completed = json!({"type":"response.completed","response":{"status":"completed",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}],
        "usage":{"input_tokens":10,"output_tokens":3,"cost":0.0125}}});
    let server = StubServer::start(vec![Reply::sse(vec![sse_frame(
        Some("response.completed"),
        &completed.to_string(),
    )])])
    .await;
    let m = model("openai_responses", "gpt-4o", &server);
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(reply.response.estimated_cost_usd, Some(0.0125));
}

//! Transport, reply-limit, temperature and fallback cases against the scripted stub server.

mod common;
use common::*;
use ish_models::{FinishReason, ModelCallOptions, ModelError, ModelEvent, PromptCount};
use serde_json::{json, Value};
use std::time::Duration;

fn opts() -> ModelCallOptions {
    ModelCallOptions::default()
}

fn retries(events: &[ModelEvent]) -> Vec<(u32, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Retry {
                attempt, reason, ..
            } => Some((*attempt, reason.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_defaults_are_connect_30_headers_300_idle_30_minutes_and_5_retries() {
    let defaults = ish_models::TransportOptions::default();
    assert_eq!(defaults.connect_timeout(), 30.0);
    assert_eq!(defaults.headers_timeout(), Duration::from_secs(300));
    assert_eq!(defaults.idle_timeout(), Duration::from_secs(1800));
    let server = StubServer::start(vec![]).await;
    let model = model("openai_chat", "gpt-4.1", &server);
    assert_eq!(model.retry_attempts, 5);
}

#[tokio::test]
async fn retries_follow_1_2_4_8_16_seconds_for_429_every_5xx_and_599() {
    for status in [429_u16, 500, 502, 503, 504, 599] {
        let server = StubServer::start(vec![
            Reply::text(status, "no"),
            Reply::text(status, "no"),
            Reply::text(status, "no"),
            Reply::text(status, "no"),
            Reply::text(status, "no"),
            chat_stop("done"),
        ])
        .await;
        let clock = FakeClock::new(0.0);
        let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
        let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
        let reply = result.unwrap_or_else(|error| panic!("{status}: {error}"));
        assert_eq!(reply.response.content.as_deref(), Some("done"));
        assert_eq!(server.request_count(), 6, "status {status}");
        assert_eq!(
            clock.recorded(),
            vec![1.0, 2.0, 4.0, 8.0, 16.0],
            "status {status}"
        );
        assert_eq!(retries(&events).len(), 5);
        assert_eq!(reply.attempt, 5);
    }
}

#[tokio::test]
async fn a_sixth_failure_ends_the_call_and_other_statuses_are_not_retried() {
    let server = StubServer::start((0..6).map(|_| Reply::text(503, "down")).collect()).await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
    assert!(matches!(
        result,
        Err(ModelError::ProviderResponse {
            status: Some(503),
            ..
        })
    ));
    assert_eq!(server.request_count(), 6);

    let server = StubServer::start(vec![Reply::text(401, "denied"), chat_stop("x")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
    assert!(matches!(
        result,
        Err(ModelError::ProviderResponse {
            status: Some(401),
            ..
        })
    ));
    assert_eq!(server.request_count(), 1);

    // the server will not serve the request at all
    for status in [501, 505] {
        let server = StubServer::start(vec![Reply::text(status, "no"), chat_stop("x")]).await;
        let m = with_clock(
            model("openai_chat", "gpt-4.1", &server),
            &FakeClock::new(0.0),
        );
        let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
        assert!(
            matches!(result, Err(ModelError::ProviderResponse { status: Some(got), .. }) if got == status),
            "status {status}"
        );
        assert_eq!(server.request_count(), 1, "status {status}");
    }
}

#[tokio::test]
async fn jitter_adds_up_to_25_percent() {
    let server = StubServer::start(vec![Reply::text(500, "x"), chat_stop("ok")]).await;
    let clock = FakeClock::new(0.999999);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    let delay = clock.recorded()[0];
    assert!(delay > 1.2 && delay <= 1.25, "{delay}");
}

#[tokio::test]
async fn retry_after_seconds_and_http_date_are_honoured() {
    // seconds
    let server = StubServer::start(vec![
        Reply::text(429, "slow").with_header("retry-after", "3"),
        chat_stop("ok"),
    ])
    .await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(clock.recorded(), vec![3.0]);
    // one above the 60 s longest backoff, waited for up to 600 s without a timeout: provider_failures.rs
    // HTTP date, 10 s after the injected clock's now
    let when = httpdate::fmt_http_date(FakeClock::new(0.0).now + Duration::from_secs(10));
    let server = StubServer::start(vec![
        Reply::text(503, "slow").with_header("retry-after", &when),
        chat_stop("ok"),
    ])
    .await;
    let clock = FakeClock::new(0.0);
    let m = with_clock(model("openai_chat", "gpt-4.1", &server), &clock);
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(clock.recorded(), vec![10.0]);
}

/// The wait a provider asked for is a value of the error, with and without billed attempts and also when the
/// call has a deadline it does not fit in; an error of a call that was not ended by it has none.
#[tokio::test]
async fn a_retry_after_that_ends_the_call_is_a_member_of_the_error() {
    let asked = |timeout: Option<f64>, asked: &'static str| async move {
        let server = StubServer::start(vec![
            Reply::text(429, "slow").with_header("retry-after", asked)
        ])
        .await;
        let mut m = model("openai_chat", "gpt-4.1", &server);
        if let Some(seconds) = timeout {
            m = m.with_timeout_seconds(seconds);
        }
        let m = with_clock(m, &FakeClock::new(0.0));
        let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
        assert_eq!(server.request_count(), 1);
        error.retry_after_seconds()
    };
    assert_eq!(asked(None, "601.5").await, Some(601.5));
    assert_eq!(asked(Some(5.0), "30").await, Some(30.0));

    let server = StubServer::start(vec![Reply::text(401, "denied")]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let error = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap_err();
    assert_eq!(error.retry_after_seconds(), None);
}

#[tokio::test]
async fn a_real_time_retry_after_of_2_seconds_waits_about_2_seconds() {
    let server = StubServer::start(vec![
        Reply::text(429, "slow").with_header("retry-after", "2"),
        chat_stop("ok"),
    ])
    .await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let started = std::time::Instant::now();
    run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(1900) && waited < Duration::from_secs(6),
        "{waited:?}"
    );
}

#[tokio::test]
async fn a_response_whose_headers_take_longer_than_headers_timeout_is_retried() {
    let server = StubServer::start(vec![
        chat_stop("late").with_delay_headers(Duration::from_secs(30)),
        chat_stop("on time"),
    ])
    .await;
    let clock = FakeClock::new(0.0);
    let transport = ish_models::TransportOptions {
        headers_timeout: Some(3.0),
        ..Default::default()
    }
    .with_clock(clock.clone());
    let m = model("openai_chat", "gpt-4.1", &server).with_transport_options(transport);
    let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
    assert_eq!(result.unwrap().response.content.as_deref(), Some("on time"));
    assert_eq!(retries(&events).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_configured_deadline_ends_the_call_with_one_error_and_no_retry() {
    // the deadline is a single limit: whichever part of the request is slow, the call ends with
    // the same error, once, and nothing is sent again. The reply never comes within the test, and
    // the deadline is long enough for a slow machine to send the request before it ends.
    const DEADLINE: f64 = 1.5;
    let rounds = (0..20).map(|round| async move {
        let server = StubServer::start(vec![
            chat_stop("late").with_delay_headers(Duration::from_secs(600)),
            chat_stop("never asked for"),
        ])
        .await;
        let m = model("openai_chat", "gpt-4.1", &server).with_timeout_seconds(DEADLINE);
        let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
        match result {
            Err(ModelError::RequestTransport(text)) => assert_eq!(
                text, "request exceeded the configured deadline of 1.5 s",
                "round {round}"
            ),
            other => panic!("round {round}: {other:?}"),
        }
        assert!(retries(&events).is_empty(), "round {round}");
        server
    });
    let servers = futures::future::join_all(rounds).await;
    // the stub may read a request after the call that sent it has ended: wait for each one, then
    // a little longer for any other that was sent
    let waiting = std::time::Instant::now();
    while servers.iter().any(|server| server.request_count() == 0)
        && waiting.elapsed() < Duration::from_secs(30)
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for (round, server) in servers.iter().enumerate() {
        assert_eq!(server.request_count(), 1, "round {round}");
    }
}

/// The deadline also names the error when a limit of the last attempt is exactly as long: while connecting, while waiting
/// for the headers and while reading the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_deadline_of_a_call_wins_over_every_limit_of_the_same_length() {
    // Accepts connections and never says a word: a TLS handshake there stays part of connecting.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connecting = format!("https://{}/v1", silent.local_addr().unwrap());
    let late = || chat_stop("late").with_delay_headers(Duration::from_secs(5));
    let stalled = || {
        Reply::sse_slow(vec![
            (b": waiting\n\n".to_vec(), Duration::ZERO),
            (b"data: [DONE]\n\n".to_vec(), Duration::from_secs(5)),
        ])
    };
    const CALLS: usize = 60;
    for (limit, reply) in [
        ("connect_timeout", None),
        ("headers_timeout", Some(&late as &dyn Fn() -> Reply)),
        ("idle_timeout", Some(&stalled)),
    ] {
        let replies = (0..CALLS).filter_map(|_| reply.map(|reply| reply()));
        let server = StubServer::start(replies.collect()).await;
        let mut transport = ish_models::TransportOptions::default();
        let mut m = model("openai_chat", "gpt-4.1", &server);
        match limit {
            "connect_timeout" => {
                m = ish_models::ProviderModel::new(
                    "openai_chat".into(),
                    "gpt-4.1".into(),
                    connecting.clone(),
                    "test-key".into(),
                    None,
                );
                transport.connect_timeout = Some(0.3);
            }
            "headers_timeout" => transport.headers_timeout = Some(0.3),
            _ => transport.idle_timeout = Some(0.3),
        }
        let m = m
            .with_transport_options(transport)
            .with_retry_attempts(0)
            .with_timeout_seconds(0.3);
        let messages = [user("hi")];
        let options = opts();
        let calls = (0..CALLS).map(|_| run(&m, &messages, &[], &options));
        for (result, events) in futures::future::join_all(calls).await {
            match result {
                Err(ModelError::RequestTransport(text)) => assert_eq!(
                    text, "request exceeded the configured deadline of 0.3 s",
                    "{limit}"
                ),
                other => panic!("{limit}: {other:?}"),
            }
            assert!(retries(&events).is_empty());
        }
    }
}

#[tokio::test]
async fn an_idle_gap_longer_than_idle_timeout_is_a_broken_stream_and_is_retried() {
    let slow = Reply::sse_slow(vec![
        (
            sse_frame(
                None,
                &json!({"choices":[{"delta":{"content":"a"}}]}).to_string(),
            ),
            Duration::ZERO,
        ),
        (
            sse_frame(
                None,
                &json!({"choices":[{"delta":{"content":"b"}}]}).to_string(),
            ),
            Duration::from_millis(1500),
        ),
    ]);
    let server = StubServer::start(vec![slow, chat_stop("fine")]).await;
    let clock = FakeClock::new(0.0);
    let transport = ish_models::TransportOptions {
        idle_timeout: Some(0.5),
        ..Default::default()
    }
    .with_clock(clock);
    let m = model("openai_chat", "gpt-4.1", &server).with_transport_options(transport);
    let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
    assert_eq!(result.unwrap().response.content.as_deref(), Some("fine"));
    assert_eq!(retries(&events).len(), 1);
    // the failed attempt's chunk carried attempt 0, the retried reply's attempt 1
    let attempts: Vec<u32> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Text { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts.first(), Some(&0));
    assert_eq!(attempts.last(), Some(&1));
}

#[tokio::test]
async fn a_stream_without_its_terminal_event_is_retried_for_every_provider() {
    for (provider, name) in PROVIDERS {
        for style in ["broken", "clean_end"] {
            let first = if style == "broken" {
                broken(provider, "partial")
            } else {
                ended_without_terminal(provider, "partial")
            };
            let server = StubServer::start(vec![first, ok_for(provider, "whole")]).await;
            let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
            let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
            let reply = result.unwrap_or_else(|error| panic!("{provider} {style}: {error}"));
            assert_eq!(
                reply.response.content.as_deref(),
                Some("whole"),
                "{provider} {style}"
            );
            assert_eq!(retries(&events).len(), 1, "{provider} {style}");
            assert_eq!(server.request_count(), 2);
        }
    }
}

#[tokio::test]
async fn a_stream_broken_after_tool_call_deltas_discards_the_partial_and_runs_no_tool() {
    let partial = Reply::sse_broken(vec![sse_frame(
        None,
        &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"x\":"}}]}}],"usage":null}).to_string(),
    )]);
    let server = StubServer::start(vec![partial, chat_stop("no tool")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("hi")], &[tool_def("read")], &opts()).await;
    let reply = result.unwrap();
    assert!(reply.response.tool_calls.is_empty());
    assert_eq!(reply.response.content.as_deref(), Some("no tool"));
}

#[tokio::test]
async fn the_usage_of_every_attempt_that_reports_usage_is_counted() {
    let server = StubServer::start(vec![
        broken("anthropic", "partial"),
        anthropic_stop("whole"),
    ])
    .await;
    let m = with_clock(
        model("anthropic", "claude-sonnet-4-5", &server),
        &FakeClock::new(0.0),
    );
    let (result, events) = run(&m, &[user("hi")], &[], &opts()).await;
    let reply = result.unwrap();
    assert_eq!(reply.failed_attempts.len(), 1);
    assert_eq!(reply.failed_attempts[0].prompt_tokens, 7);
    // The event that announces the next attempt carries it too.
    let announced: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Retry { usage, .. } => usage.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(announced, reply.failed_attempts);
    // final attempt: 10 uncached + 4 cache read + 2 cache write
    assert_eq!(reply.response.prompt_tokens, 16);
    assert_eq!(reply.response.cached_prompt_tokens, 4);
    assert_eq!(reply.response.cache_write_tokens, 2);
    assert_eq!(reply.total_usage().prompt_tokens, 23);
}

#[tokio::test]
async fn every_call_streams_even_with_no_event_callback() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![ok_for(provider, "x")]).await;
        let m = model(provider, name, &server);
        use ish_models::ModelBackend;
        m.generate(&[user("hi")]).await.unwrap();
        let body = server.requests()[0].json();
        if provider == "gemini" {
            assert!(
                server.requests()[0].query.contains("alt=sse"),
                "{:?}",
                server.requests()[0].query
            );
            assert!(server.requests()[0]
                .path
                .ends_with(":streamGenerateContent"));
        } else {
            assert_eq!(body["stream"], json!(true), "{provider}");
        }
    }
}

#[tokio::test]
async fn chat_requests_to_a_non_openai_base_url_carry_include_usage_and_a_400_drops_it_for_the_run()
{
    let server = StubServer::start(vec![
        Reply::json(
            400,
            &json!({"error":{"message":"Unsupported parameter: 'stream_options'"}}),
        ),
        chat_stop("a"),
        chat_stop("b"),
    ])
    .await;
    let m = with_clock(
        model("openai_chat", "local-model", &server),
        &FakeClock::new(0.0),
    );
    run(&m, &[user("1")], &[], &opts()).await.0.unwrap();
    run(&m, &[user("2")], &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].json()["stream_options"],
        json!({"include_usage": true})
    );
    assert!(requests[1].json().get("stream_options").is_none());
    assert!(requests[2].json().get("stream_options").is_none());
}

#[tokio::test]
async fn a_400_naming_max_completion_tokens_is_retried_with_max_tokens_and_kept() {
    let server = StubServer::start(vec![
        Reply::json(400, &json!({"error":{"message":"Unsupported parameter: 'max_completion_tokens' is not supported with this model."}})),
        chat_stop("a"),
        chat_stop("b"),
    ])
    .await;
    let m = with_clock(
        model("openai_chat", "local", &server).with_max_output_tokens(Some(500)),
        &FakeClock::new(0.0),
    );
    run(&m, &[user("1")], &[], &opts()).await.0.unwrap();
    run(&m, &[user("2")], &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].json()["max_completion_tokens"], json!(500));
    assert_eq!(requests[1].json()["max_tokens"], json!(500));
    assert!(requests[1].json().get("max_completion_tokens").is_none());
    assert_eq!(requests[2].json()["max_tokens"], json!(500));
}

#[tokio::test]
async fn a_length_400_halves_the_limit_once_then_ends_with_a_length_error() {
    let length = || {
        Reply::json(
            400,
            &json!({"error":{"message":"max_tokens is too large: 8000. This model supports at most 4096 completion tokens"}}),
        )
    };
    let server = StubServer::start(vec![length(), chat_stop("ok")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(8000)),
        &FakeClock::new(0.0),
    );
    run(&m, &[user("1")], &[], &opts()).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].json()["max_completion_tokens"], json!(8000));
    assert_eq!(requests[1].json()["max_completion_tokens"], json!(4000));

    let server = StubServer::start(vec![length(), length(), chat_stop("never")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(8000)),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("1")], &[], &opts()).await;
    assert!(
        matches!(result, Err(ModelError::LengthError(_))),
        "{result:?}"
    );
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn a_context_400_below_the_trigger_halves_the_limit_once_at_or_above_it_returns_for_compaction(
) {
    let context = || {
        Reply::json(
            400,
            &json!({"error":{"message":"This model's maximum context length is 32768 tokens. However, you requested 40000 tokens"}}),
        )
    };
    let below = ModelCallOptions {
        context_window: Some(32_768),
        prompt: Some(PromptCount {
            tokens: 10_000,
            reported: true,
        }),
        first_request: false,
        compaction_trigger: Some(20_000),
        ..Default::default()
    };
    let server = StubServer::start(vec![context(), chat_stop("ok")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(8192)),
        &FakeClock::new(0.0),
    );
    run(&m, &[user("1")], &[], &below).await.0.unwrap();
    let requests = server.requests();
    assert_eq!(requests[0].json()["max_completion_tokens"], json!(8192));
    assert_eq!(requests[1].json()["max_completion_tokens"], json!(4096));

    // the strict-window retry fails too: overflow
    let server = StubServer::start(vec![context(), context(), chat_stop("never")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(8192)),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("1")], &[], &below).await;
    assert!(matches!(result, Err(ModelError::ContextOverflow(_))));
    assert_eq!(server.request_count(), 2);

    // at the trigger: no strict retry
    let above = ModelCallOptions {
        prompt: Some(PromptCount {
            tokens: 25_000,
            reported: true,
        }),
        ..below.clone()
    };
    let server = StubServer::start(vec![context(), chat_stop("never")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(1024)),
        &FakeClock::new(0.0),
    );
    let (result, _) = run(&m, &[user("1")], &[], &above).await;
    assert!(matches!(result, Err(ModelError::ContextOverflow(_))));
    assert_eq!(server.request_count(), 1);

    // no limit sent: the retry carries W/4
    let server = StubServer::start(vec![context(), chat_stop("ok")]).await;
    let m = with_clock(
        model("openai_chat", "unknown-model", &server),
        &FakeClock::new(0.0),
    );
    run(&m, &[user("1")], &[], &below).await.0.unwrap();
    assert!(server.requests()[0]
        .json()
        .get("max_completion_tokens")
        .is_none());
    assert_eq!(
        server.requests()[1].json()["max_completion_tokens"],
        json!(8192)
    );
}

#[tokio::test]
async fn the_reply_limit_is_in_each_providers_own_field_with_anthropics_8192_when_unknown() {
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![ok_for(provider, "x"), ok_for(provider, "x")]).await;
        let m = model(provider, name, &server).with_max_output_tokens(Some(512));
        run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        let sent = match provider {
            "openai_chat" => body["max_completion_tokens"].clone(),
            "openai_responses" => body["max_output_tokens"].clone(),
            "anthropic" => body["max_tokens"].clone(),
            _ => body["generationConfig"]["maxOutputTokens"].clone(),
        };
        assert_eq!(sent, json!(512), "{provider}");
        // a caller's 512 with ample room stays 512 on a later request too
        let later = ModelCallOptions {
            context_window: Some(128_000),
            prompt: Some(PromptCount {
                tokens: 1_000,
                reported: true,
            }),
            first_request: false,
            ..Default::default()
        };
        run(&m, &[user("hi")], &[], &later).await.0.unwrap();
        let body = server.requests()[1].json();
        let sent = match provider {
            "openai_chat" => body["max_completion_tokens"].clone(),
            "openai_responses" => body["max_output_tokens"].clone(),
            "anthropic" => body["max_tokens"].clone(),
            _ => body["generationConfig"]["maxOutputTokens"].clone(),
        };
        assert_eq!(sent, json!(512), "{provider} later");
    }
    // unknown limit: nothing sent, except Anthropic's 8192
    for (provider, name) in PROVIDERS {
        let server = StubServer::start(vec![ok_for(provider, "x")]).await;
        let m = model(provider, &format!("{name}-unlisted-variant"), &server);
        run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
        let body = server.requests()[0].json();
        match provider {
            "anthropic" => assert_eq!(body["max_tokens"], json!(8192)),
            "openai_chat" => assert!(
                body.get("max_completion_tokens").is_none() && body.get("max_tokens").is_none()
            ),
            "openai_responses" => assert!(body.get("max_output_tokens").is_none()),
            _ => assert!(
                body.get("generationConfig").is_none()
                    || body["generationConfig"].get("maxOutputTokens").is_none()
            ),
        }
    }
}

#[tokio::test]
async fn a_request_without_room_is_not_sent() {
    let server = StubServer::start(vec![chat_stop("never")]).await;
    let m = model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(8192));
    let options = ModelCallOptions {
        context_window: Some(32_768),
        prompt: Some(PromptCount {
            tokens: 28_000,
            reported: true,
        }),
        first_request: false,
        ..Default::default()
    };
    let (result, _) = run(&m, &[user("1")], &[], &options).await;
    assert!(
        matches!(
            result,
            Err(ModelError::RoomTooSmall {
                room: 672,
                needed: 1024
            })
        ),
        "{result:?}"
    );
    assert_eq!(server.request_count(), 0);
    // the first request of a run is min(L, W/4)
    let first = ModelCallOptions {
        context_window: Some(32_768),
        ..Default::default()
    };
    let server = StubServer::start(vec![chat_stop("ok")]).await;
    let m = model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(8192));
    run(&m, &[user("1")], &[], &first).await.0.unwrap();
    assert_eq!(
        server.requests()[0].json()["max_completion_tokens"],
        json!(8192)
    );
    let server = StubServer::start(vec![chat_stop("ok")]).await;
    let m = model("openai_chat", "gpt-x", &server).with_max_output_tokens(Some(20_000));
    run(&m, &[user("1")], &[], &first).await.0.unwrap();
    assert_eq!(
        server.requests()[0].json()["max_completion_tokens"],
        json!(8192)
    );
}

/// A plain `generate*` call returns one response and nothing else, so its token counts are those
/// of every attempt the call was billed for: its own failed attempts and, in a cascade, those of
/// the members that failed first.
#[tokio::test]
async fn a_plain_generate_result_counts_the_attempts_that_failed_before_it() {
    use ish_models::ModelBackend;
    let server = StubServer::start(vec![
        broken("anthropic", "partial"),
        anthropic_stop("whole"),
    ])
    .await;
    let m = with_clock(
        model("anthropic", "claude-sonnet-4-5", &server),
        &FakeClock::new(0.0),
    );
    let response = m.generate(&[user("hi")]).await.unwrap();
    assert_eq!(response.content.as_deref(), Some("whole"));
    // 7 of the broken attempt, then 10 uncached + 4 cache read + 2 cache write
    assert_eq!(response.prompt_tokens, 23);
    assert_eq!(response.cached_prompt_tokens, 4);
    assert_eq!(response.completion_tokens, 1 + 5);
    assert_eq!(response.total_tokens, 29);

    let first = StubServer::start(vec![broken("anthropic", "partial")]).await;
    let second = StubServer::start(vec![chat_stop("whole")]).await;
    let cascade = ish_models::ModelCascade {
        providers: vec![
            std::sync::Arc::new(
                model("anthropic", "claude-sonnet-4-5", &first).with_retry_attempts(0),
            ),
            std::sync::Arc::new(model("openai_chat", "gpt-4.1", &second)),
        ],
    };
    let response = cascade.generate(&[user("hi")]).await.unwrap();
    assert_eq!(response.content.as_deref(), Some("whole"));
    assert_eq!(response.prompt_tokens, 7 + 10);
    assert_eq!(response.completion_tokens, 1 + 3);
    let mut chunks = Vec::new();
    let first = StubServer::start(vec![broken("anthropic", "partial")]).await;
    let second = StubServer::start(vec![chat_stop("whole")]).await;
    let cascade = ish_models::ModelCascade {
        providers: vec![
            std::sync::Arc::new(
                model("anthropic", "claude-sonnet-4-5", &first).with_retry_attempts(0),
            ),
            std::sync::Arc::new(model("openai_chat", "gpt-4.1", &second)),
        ],
    };
    let response = cascade
        .generate_stream_with_tools(&[user("hi")], &[], &mut |chunk| chunks.push(chunk))
        .await
        .unwrap();
    assert_eq!(response.prompt_tokens, 7 + 10);
    assert_eq!(chunks, ["whole"]);
}

/// A chunk callback cannot take text back. Once text of the reply went to it, a stream that
/// breaks ends the call: starting again would hand the callback the reply's beginning twice.
/// A call that reports events (they carry the attempt's number) and a plain call without chunks
/// are repeated as before.
#[tokio::test]
async fn a_stream_that_breaks_after_text_went_to_a_chunk_callback_is_not_repeated() {
    use ish_models::ModelBackend;
    for (provider, name) in PROVIDERS {
        let server =
            StubServer::start(vec![broken(provider, "par"), ok_for(provider, "whole")]).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let mut chunks = Vec::new();
        let error = m
            .generate_stream_with_tools_and_schema_model_error(
                &[user("hi")],
                &[],
                None,
                &mut |chunk| chunks.push(chunk),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error.cause(), ModelError::BrokenStream(_)),
            "{provider}: {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("not repeated: text of the reply had already gone to the chunk callback"),
            "{provider}: {error}"
        );
        assert_eq!(chunks, ["par"], "{provider}");
        assert_eq!(server.request_count(), 1, "{provider}");

        // no chunk callback: the call starts again
        let server =
            StubServer::start(vec![broken(provider, "par"), ok_for(provider, "whole")]).await;
        let m = with_clock(model(provider, name, &server), &FakeClock::new(0.0));
        let response = m.generate(&[user("hi")]).await.unwrap();
        assert_eq!(response.content.as_deref(), Some("whole"), "{provider}");
        assert_eq!(server.request_count(), 2, "{provider}");
    }
    // a stream that breaks before any text reached the callback is repeated
    let partial = Reply::sse_broken(vec![sse_frame(
        None,
        &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"x\":"}}]}}]}).to_string(),
    )]);
    let server = StubServer::start(vec![partial, chat_stop("no tool")]).await;
    let m = with_clock(
        model("openai_chat", "gpt-4.1", &server),
        &FakeClock::new(0.0),
    );
    let mut chunks = Vec::new();
    m.generate_stream_with_tools(&[user("hi")], &[tool_def("read")], &mut |chunk| {
        chunks.push(chunk)
    })
    .await
    .unwrap();
    assert_eq!(chunks, ["no tool"]);
}

/// The Gemini API's own spelling of a model name, `models/<id>`, is one `models/` in the path.
#[tokio::test]
async fn a_gemini_model_name_with_its_models_prefix_is_one_path_segment() {
    for name in ["gemini-2.5-flash", "models/gemini-2.5-flash"] {
        let server = StubServer::start(vec![ok_for("gemini", "x")]).await;
        let m = model("gemini", name, &server);
        run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
        let path = server.requests()[0].path.clone();
        assert!(
            path.ends_with("/models/gemini-2.5-flash:streamGenerateContent")
                && !path.contains("models/models"),
            "{name}: {path}"
        );

        let server = StubServer::start(vec![Reply::json(
            200,
            &json!({"candidates":[{"content":{"parts":[{"text":"{\"q\":true}"}]}}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1}}),
        )])
        .await;
        let client = ish_models::decisions::DecisionsClient::new(
            "gemini".into(),
            name.into(),
            Some(server.url()),
            "k".into(),
        );
        let questions = vec![ish_models::DecisionQuestion::Predicate {
            name: "q".into(),
            instructions: "is it".into(),
        }];
        client.decide("text", &questions).await.unwrap();
        let path = server.requests()[0].path.clone();
        assert!(
            path.ends_with("/models/gemini-2.5-flash:generateContent"),
            "{name}: {path}"
        );
    }
}

#[tokio::test]
async fn no_temperature_or_top_p_is_sent_by_default_and_a_set_value_is_sent_as_set() {
    let names = [
        "gpt-4.1",
        "gpt-5",
        "gpt-5-mini",
        "o1",
        "o3-mini",
        "o4-mini",
        "claude-sonnet-4-5",
        "gemini-2.5-flash",
    ];
    for (provider, _) in PROVIDERS {
        for name in names {
            // none set
            let server = StubServer::start(vec![ok_for(provider, "x")]).await;
            let m = model(provider, name, &server);
            run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
            let text = server.requests()[0].body.clone();
            let text = String::from_utf8(text).unwrap();
            assert!(!text.contains("temperature"), "{provider} {name}: {text}");
            assert!(
                !text.contains("top_p") && !text.contains("topP"),
                "{provider} {name}"
            );
            for value in [0.0, 0.2] {
                let server = StubServer::start(vec![ok_for(provider, "x")]).await;
                let m = model(provider, name, &server).with_temperature(Some(value));
                run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
                let body = server.requests()[0].json();
                let sent = match provider {
                    "gemini" => body["generationConfig"]["temperature"].clone(),
                    _ => body["temperature"].clone(),
                };
                assert_eq!(sent, json!(value), "{provider} {name} {value}");
            }
        }
    }
}

#[tokio::test]
async fn a_providers_rejection_of_a_set_value_is_surfaced_as_its_error_without_a_silent_retry() {
    let server = StubServer::start(vec![
        Reply::json(
            400,
            &json!({"error":{"message":"temperature may only be set to 1 with thinking enabled"}}),
        ),
        chat_stop("never"),
    ])
    .await;
    let m = model("openai_chat", "gpt-5", &server).with_temperature(Some(0.2));
    let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
    match result {
        Err(ModelError::ProviderResponse {
            status: Some(400),
            message,
            ..
        }) => assert!(message.contains("temperature")),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn model_decide_sends_no_temperature_unless_set_on_each_path() {
    use ish_models::decisions::DecisionsClient;
    for provider in ["anthropic", "gemini", "openai", "jev"] {
        for set in [None, Some(0.3)] {
            let reply = match provider {
                "openai" => Reply::json(
                    200,
                    &json!({"answers":[{"name":"q","type":"predicate","probability":0.9}],"usage":{"input_tokens":1,"output_tokens":1}}),
                ),
                "anthropic" => Reply::json(
                    200,
                    &json!({"content":[{"type":"tool_use","name":"submit_decisions","input":{"q":true}}],"usage":{"input_tokens":1,"output_tokens":1}}),
                ),
                "gemini" => Reply::json(
                    200,
                    &json!({"candidates":[{"content":{"parts":[{"text":"{\"q\":true}"}]}}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1}}),
                ),
                _ => Reply::json(
                    200,
                    &json!({"answers":{"q":{"answer":true}},"usage":{"input_tokens":1,"output_tokens":1}}),
                ),
            };
            let server = StubServer::start(vec![reply]).await;
            let mut client =
                DecisionsClient::new(provider.into(), "m".into(), Some(server.url()), "k".into());
            client.temperature = set;
            let questions = vec![ish_models::DecisionQuestion::Predicate {
                name: "q".into(),
                instructions: "is it".into(),
            }];
            client
                .decide("text", &questions)
                .await
                .unwrap_or_else(|error| panic!("{provider}: {error}"));
            let body: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
            let sent = match provider {
                "gemini" => body.pointer("/generationConfig/temperature"),
                _ => body.get("temperature"),
            };
            assert_eq!(sent.and_then(Value::as_f64), set, "{provider}: {body}");
        }
    }
}

#[tokio::test]
async fn a_stream_of_130_seconds_with_a_chunk_every_10_seconds_completes_with_no_total_deadline() {
    let mut chunks = Vec::new();
    for i in 0..13 {
        chunks.push((
            sse_frame(
                None,
                &json!({"choices":[{"delta":{"content":format!("{i} ")}}]}).to_string(),
            ),
            Duration::from_secs(10),
        ));
    }
    chunks.push((
        sse_frame(
            None,
            &json!({"choices":[{"delta":{},"finish_reason":"stop"}]}).to_string(),
        ),
        Duration::ZERO,
    ));
    chunks.push((sse_frame(None, "[DONE]"), Duration::ZERO));
    let server = StubServer::start(vec![Reply::sse_slow(chunks)]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let (result, _) = run(&m, &[user("hi")], &[], &opts()).await;
    let reply = result.unwrap();
    assert!(reply.response.content.unwrap().starts_with("0 1 2"));
    assert_eq!(reply.finish, FinishReason::Stop);
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn repeated_finish_reasons_and_several_tool_calls_per_reply_are_tolerated() {
    let reply = Reply::sse(vec![
        sse_frame(
            None,
            &json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"a","function":{"name":"read","arguments":"{\"x\":\"1\"}"}},
            {"index":1,"id":"b","function":{"name":"read","arguments":"{\"x\":\"2\"}"}}]}}]})
            .to_string(),
        ),
        sse_frame(
            None,
            &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
        ),
        sse_frame(
            None,
            &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
        ),
        sse_frame(None, "[DONE]"),
    ]);
    let server = StubServer::start(vec![reply]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let reply = run(&m, &[user("hi")], &[tool_def("read")], &opts())
        .await
        .0
        .unwrap();
    assert_eq!(reply.response.tool_calls.len(), 2);
    assert_eq!(reply.finish, FinishReason::ToolCalls);
    // parallel_tool_calls only with tools
    let body = server.requests()[0].json();
    assert_eq!(body["parallel_tool_calls"], json!(true));
}

#[tokio::test]
async fn parallel_tool_calls_is_sent_to_openai_wires_with_tools_and_absent_elsewhere_or_without_tools(
) {
    for (provider, name) in PROVIDERS {
        for with_tools in [false, true] {
            let server = StubServer::start(vec![ok_for(provider, "x")]).await;
            let m = model(provider, name, &server);
            let tools = if with_tools {
                vec![tool_def("read")]
            } else {
                vec![]
            };
            run(&m, &[user("hi")], &tools, &opts()).await.0.unwrap();
            let text = String::from_utf8(server.requests()[0].body.clone()).unwrap();
            let expected = with_tools && provider.starts_with("openai");
            assert_eq!(
                text.contains("parallel_tool_calls"),
                expected,
                "{provider} tools={with_tools}"
            );
        }
    }
}

#[tokio::test]
async fn malformed_tool_call_json_is_reported_not_run_and_text_format_calls_are_parsed() {
    let malformed = Reply::sse(vec![
        sse_frame(None, &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{\"x\": "}}]}}]}).to_string()),
        sse_frame(None, &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string()),
        sse_frame(None, "[DONE]"),
    ]);
    let text_call = chat_chunks(
        vec![
            json!({"content":"<tool_call>{\"name\":\"read\",\"arguments\":{\"x\":\"a\"}}</tool_call>"}),
        ],
        "stop",
        None,
    );
    let unclosed = chat_chunks(
        vec![json!({"content":"<tool_call>{\"name\":\"read\""})],
        "stop",
        None,
    );
    let fenced = chat_chunks(
        vec![
            json!({"content":"```\n<tool_call>{\"name\":\"read\",\"arguments\":{}}</tool_call>\n```"}),
        ],
        "stop",
        None,
    );
    let truncated = chat_chunks(
        vec![json!({"content":"<tool_call>{\"name\":\"read\",\"arguments\":{}}</tool_call>"})],
        "length",
        None,
    );
    let server = StubServer::start(vec![malformed, text_call, unclosed, fenced, truncated]).await;
    let m = model("openai_chat", "gpt-4.1", &server);
    let tools = [tool_def("read")];
    let r = run(&m, &[user("1")], &tools, &opts()).await.0.unwrap();
    assert!(r.response.tool_calls.is_empty());
    assert_eq!(r.malformed_tool_calls.len(), 1);
    assert_eq!(r.malformed_tool_calls[0].name, "read");
    assert!(r.malformed_tool_calls[0].raw_arguments.contains("\"x\""));

    let r = run(&m, &[user("2")], &tools, &opts()).await.0.unwrap();
    assert_eq!(r.response.tool_calls.len(), 1);
    assert_eq!(r.response.tool_calls[0].arguments, json!({"x":"a"}));
    assert_eq!(r.finish, FinishReason::ToolCalls);

    let r = run(&m, &[user("3")], &tools, &opts()).await.0.unwrap();
    assert!(r.response.tool_calls.is_empty());
    assert!(r.text_call_error.is_some());

    let r = run(&m, &[user("4")], &tools, &opts()).await.0.unwrap();
    assert!(r.response.tool_calls.is_empty());
    assert!(r.text_call_error.is_none());

    let r = run(&m, &[user("5")], &tools, &opts()).await.0.unwrap();
    assert!(
        r.response.tool_calls.is_empty(),
        "a reply cut at the length limit runs no calls"
    );
    assert_eq!(r.finish, FinishReason::Length);
}

#[tokio::test]
async fn each_providers_refusal_signal_ends_as_a_refusal_finish() {
    let cases: Vec<(&str, &str, Reply)> = vec![
        ("openai_chat", "gpt-4.1", chat_chunks(vec![json!({"content":"no"})], "content_filter", None)),
        ("openai_chat", "gpt-4.1", chat_chunks(vec![json!({"refusal":"I can't"})], "stop", None)),
        ("openai_responses", "gpt-4.1", Reply::sse(vec![
            sse_frame(Some("response.output_item.done"), &json!({"type":"response.output_item.done","item":{"type":"message","content":[{"type":"refusal","refusal":"no"}]}}).to_string()),
            sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1},"output":[]}}).to_string()),
        ])),
        ("anthropic", "claude-sonnet-4-5", Reply::sse(vec![
            sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}).to_string()),
            sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}).to_string()),
            sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
        ])),
        ("gemini", "gemini-2.5-flash", Reply::sse(vec![sse_frame(None, &json!({"candidates":[{"content":{"parts":[]},"finishReason":"SAFETY"}]}).to_string())])),
    ];
    for (provider, name, reply) in cases {
        let server = StubServer::start(vec![reply]).await;
        let m = model(provider, name, &server);
        let r = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
        assert_eq!(r.finish, FinishReason::Refusal, "{provider}");
    }
}

#[tokio::test]
async fn the_per_entry_model_limits_resolve_through_the_model() {
    let server = StubServer::start(vec![]).await;
    let m = model("anthropic", "claude-sonnet-5-5", &server);
    let limits = ish_models::ModelBackend::resolved_limits(&m);
    assert!(limits.requires_reply_limit);
    assert!(limits.context_window.is_some());
    let unknown = model("openai_chat", "my-private-model", &server);
    let limits = ish_models::ModelBackend::resolved_limits(&unknown);
    assert_eq!(limits.context_window, None);
    assert_eq!(limits.reply_limit, None);
    assert!(!limits.images);
    let _: Value = json!(null);
}

#[tokio::test]
async fn a_failed_attempts_cost_is_priced_like_a_successful_reply() {
    let server = StubServer::start(vec![
        broken("anthropic", "partial"),
        anthropic_stop("whole"),
    ])
    .await;
    let m = with_clock(
        model("anthropic", "claude-sonnet-5-5", &server).with_cost_rates(Some(2.0), Some(4.0)),
        &FakeClock::new(0.0),
    );
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    // 7 prompt tokens, 1 completion token (the usage the broken attempt reported)
    let cost = reply.failed_attempts[0].estimated_cost_usd.expect("priced");
    assert!(
        (cost - (7.0 * 2.0 + 1.0 * 4.0) / 1_000_000.0).abs() < 1e-12,
        "{cost}"
    );
    // without rates there is no price
    let server = StubServer::start(vec![
        broken("anthropic", "partial"),
        anthropic_stop("whole"),
    ])
    .await;
    let m = with_clock(
        model("anthropic", "claude-sonnet-5-5", &server),
        &FakeClock::new(0.0),
    );
    let reply = run(&m, &[user("hi")], &[], &opts()).await.0.unwrap();
    assert_eq!(reply.failed_attempts[0].estimated_cost_usd, None);
}

/// A cascade holds a member's chunks back until the member succeeds, so it can drop the text of
/// a broken attempt: the member is repeated as usual.
#[tokio::test]
async fn a_cascade_repeats_a_member_that_broke_after_text_and_hands_on_one_reply() {
    use ish_models::ModelBackend;
    let server = StubServer::start(vec![
        broken("openai_chat", "par"),
        ok_for("openai_chat", "whole"),
    ])
    .await;
    let member = with_clock(model("openai_chat", "gpt-5", &server), &FakeClock::new(0.0));
    let cascade = ish_models::cascade::ModelCascade {
        providers: vec![std::sync::Arc::new(member)],
    };
    let mut chunks = Vec::new();
    let response = cascade
        .generate_stream_with_tools_and_schema_model_error(&[user("hi")], &[], None, &mut |chunk| {
            chunks.push(chunk)
        })
        .await
        .expect("repeated");
    assert_eq!(chunks, ["whole"]);
    assert_eq!(response.content.as_deref(), Some("whole"));
    assert_eq!(server.request_count(), 2);
}

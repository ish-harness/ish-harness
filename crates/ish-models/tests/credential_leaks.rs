//! Credentials must not reach a URL, and a URL in an error must not carry a secret.

mod common;
use common::*;
use ish_models::{ModelCallOptions, ModelError, ProviderModel};
use serde_json::json;

const KEY: &str = "fake-gemini-key-0123456789";
const URL_SECRET: &str = "fake-url-secret-9876";

/// A port that refuses connections for as long as the socket is kept: it is bound, so nobody else can
/// have the port, and does not listen.
fn refusing_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

#[tokio::test]
async fn gemini_sends_its_key_in_a_header_and_never_in_the_url() {
    let server = StubServer::start(vec![gemini_stop("hi")]).await;
    let base = format!("{}/v1beta", server.url());
    let m = ProviderModel::new("gemini".into(), "g".into(), base, KEY.into(), None);
    let (result, _) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    result.unwrap();
    let request = &server.requests()[0];
    assert_eq!(request.header("x-goog-api-key"), Some(KEY));
    assert!(!request.query.contains(KEY), "query: {}", request.query);
    assert!(!request.path.contains(KEY));
}

#[tokio::test]
async fn a_gemini_transport_failure_does_not_carry_the_key_or_base_url_secrets() {
    let (_held, port) = refusing_port();
    let base = format!("http://user:{URL_SECRET}@127.0.0.1:{port}/v1beta");
    let mut m = ProviderModel::new("gemini".into(), "g".into(), base, KEY.into(), None);
    m.retry_attempts = 0;
    let (result, events) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    let error = result.expect_err("nothing listens on the port");
    assert!(
        matches!(error, ModelError::RequestTransport(_)),
        "{error:?}"
    );
    let seen = format!("{error} {error:?} {events:?}");
    assert!(seen.contains(&format!("127.0.0.1:{port}")), "{seen}");
    assert!(seen.contains("/v1beta/models/g"), "{seen}");
    for secret in [KEY, URL_SECRET] {
        assert!(!seen.contains(secret), "{secret} leaked: {seen}");
    }
}

/// A model call that fails in the TLS handshake says so: the HTTP client's own text ("error
/// sending request") names only the kind of failure, its causes name the reason. The endpoint
/// answers the handshake with plain HTTP, which every TLS library refuses (each in its words).
#[tokio::test]
async fn a_tls_failure_names_its_cause_and_the_url_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = socket.read(&mut [0u8; 4096]).await;
                let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                let _ = socket.shutdown().await;
                // Read to the end: a socket closed with unread data resets the connection.
                let _ = socket.read_to_end(&mut Vec::new()).await;
            });
        }
    });
    let base = format!("https://127.0.0.1:{port}/v1");
    let mut m = ProviderModel::new("openai_chat".into(), "g".into(), base, KEY.into(), None);
    m.retry_attempts = 0;
    let (result, _) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    let error = result.expect_err("the endpoint speaks no TLS").to_string();
    let endpoint = format!("https://127.0.0.1:{port}/v1/chat/completions");
    let start = format!(
        "HTTP request error: for {endpoint}: error sending request: client error (Connect): "
    );
    let cause = error.strip_prefix(&start).unwrap_or_default();
    assert!(!cause.is_empty(), "no cause: {error}");
    assert_eq!(error.matches(&endpoint).count(), 1, "{error}");
    assert!(!error.contains(KEY), "{error}");
}

#[tokio::test]
async fn a_base_url_query_is_dropped_from_transport_errors() {
    let (_held, port) = refusing_port();
    let base = format!("http://127.0.0.1:{port}/v1");
    let mut m = ProviderModel::new(
        "openai_chat".into(),
        "g".into(),
        format!("{base}?token={URL_SECRET}"),
        KEY.into(),
        None,
    );
    m.retry_attempts = 0;
    let (result, events) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    let seen = format!("{:?} {events:?}", result.expect_err("refused"));
    assert!(!seen.contains(URL_SECRET), "{seen}");
    assert!(seen.contains(&format!("127.0.0.1:{port}")), "{seen}");
}

/// A server, or a proxy in front of it, can repeat the request's credential in its reply: an
/// "invalid key" message, an echo of the request headers. That text goes into the error and the
/// retry events, so the key and the values of caller headers that carry a credential are
/// replaced in it, whatever the status and wherever in the reply they stand.
#[tokio::test]
async fn a_reply_that_repeats_the_credential_does_not_put_it_in_the_error() {
    const GATEWAY: &str = "gw-secret-0123456789";
    let echo = format!("invalid key {KEY}; gateway said Bearer {GATEWAY}");
    for (provider, name) in PROVIDERS {
        let in_stream = match provider {
            "anthropic" => Reply::sse(vec![sse_frame(
                Some("error"),
                &json!({"type":"error","error":{"type":"authentication_error","message":echo}})
                    .to_string(),
            )]),
            "openai_responses" => Reply::sse(vec![sse_frame(
                Some("error"),
                &json!({"type":"error","code":"invalid_api_key","message":echo}).to_string(),
            )]),
            _ => Reply::sse(vec![sse_frame(
                None,
                &json!({"error":{"message":echo,"code":401}}).to_string(),
            )]),
        };
        for reply in [
            Reply::json(401, &json!({"error":{"message":echo}})),
            Reply::json(400, &json!({"error":{"message":echo}})),
            Reply::text(503, &echo),
            // an echo endpoint: one JSON body with the request's headers
            Reply::json(
                200,
                &json!({"headers":{"Authorization":format!("Bearer {KEY}"),"x-gateway-auth":format!("Bearer {GATEWAY}")}}),
            ),
            in_stream,
        ] {
            let server = StubServer::start(vec![reply]).await;
            let mut m = model(provider, name, &server)
                .with_retry_attempts(0)
                .with_gateway_options(
                    Some(&json!({"x-gateway-auth": format!("Bearer {GATEWAY}"), "x-trace": "run-0123456789"})),
                    None,
                    None,
                );
            m.api_key = KEY.into();
            let (result, events) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
            let error = result.expect_err("refused");
            let seen = format!("{error} {error:?} {events:?}");
            for secret in [KEY, GATEWAY] {
                assert!(
                    !seen.contains(secret),
                    "{provider}: {secret} leaked: {seen}"
                );
            }
            assert!(seen.contains("[redacted]"), "{provider}: {seen}");
        }
    }
}

/// The same for `model.decide`.
#[tokio::test]
async fn a_decision_reply_that_repeats_the_credential_does_not_put_it_in_the_error() {
    const GATEWAY: &str = "gw-secret-0123456789";
    for provider in ["openai", "anthropic", "gemini"] {
        let server = StubServer::start(vec![Reply::json(
            401,
            &json!({"error":{"message":format!("invalid key {KEY}; gateway said {GATEWAY}")}}),
        )])
        .await;
        let error = ish_models::decisions::decide_from_args_async(&json!({
            "provider": provider,
            "model": "m",
            "base_url": format!("{}/v1", server.url()),
            "api_key": KEY,
            "extra_headers": {"x-gateway-token": GATEWAY},
            "retry_attempts": 0,
            "text": "Ticket 418 is open.",
            "questions": [{"type": "predicate", "name": "is_open", "instructions": "Is the ticket open?"}],
        }))
        .await
        .unwrap_err();
        for secret in [KEY, GATEWAY] {
            assert!(
                !error.contains(secret),
                "{provider}: {secret} leaked: {error}"
            );
        }
        assert!(
            error.contains("invalid key [redacted]"),
            "{provider}: {error}"
        );
    }
}

async fn refused_with(
    provider: &str,
    name: &str,
    reply: Reply,
    url: Option<&str>,
    headers: serde_json::Value,
) -> String {
    let server = StubServer::start(vec![reply]).await;
    let mut m = model(provider, name, &server)
        .with_retry_attempts(0)
        .with_gateway_options(Some(&headers), None, None);
    m.api_key = KEY.into();
    if let Some(user_info) = url {
        m.base_url = m.base_url.replacen("://", &format!("://{user_info}@"), 1);
    }
    let (result, events) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    let error = result.expect_err("refused");
    format!("{error} {error:?} {events:?}")
}

/// The reply is cleaned before it is cut to the length an error repeats, so a key that stands
/// across the cut leaves no beginning of itself behind, nor does one the read limit cuts.
#[tokio::test]
async fn a_credential_across_a_cut_leaves_no_part_of_itself() {
    for (provider, name) in PROVIDERS {
        let across_the_cut = Reply::text(401, &format!("{}{KEY}", "a".repeat(4_080)));
        // the connection breaks in the middle of the key
        let mut broken =
            Reply::sse_broken(vec![format!("invalid key {}", &KEY[..12]).into_bytes()]);
        broken.status = 401;
        for reply in [across_the_cut, broken] {
            let seen = refused_with(provider, name, reply, None, json!({})).await;
            assert!(!seen.contains(&KEY[..8]), "{provider}: {seen}");
        }
    }
}

/// A password in `base_url` travels as `Authorization: Basic`, so an echo can repeat either form.
#[tokio::test]
async fn an_echoed_password_of_the_base_url_is_redacted() {
    // base64 of `gateway:pw-123456`
    let echo = "Authorization: Basic Z2F0ZXdheTpwdy0xMjM0NTY= password pw-123456";
    for (provider, name) in [
        ("anthropic", "claude-opus-5-5"),
        ("gemini", "gemini-2.5-flash"),
    ] {
        let reply = Reply::text(401, echo);
        let seen = refused_with(provider, name, reply, Some("gateway:pw-123456"), json!({})).await;
        for secret in ["pw-123456", "Z2F0ZXdheTpwdy0xMjM0NTY="] {
            assert!(!seen.contains(secret), "{provider}: {secret}: {seen}");
        }
    }
}

/// Which caller headers carry a credential: by a whole word of the name, or by a long value.
#[tokio::test]
async fn caller_headers_are_redacted_by_the_words_of_their_names_and_by_length() {
    let headers = json!({
        "x-upstream-password": "hunter2-22",
        "x-signature": "sig-998877",
        "x-session-id": "sess-55443",
        "x-jwt-assertion": "jwt-112233",
        "x-opaque": "a-long-opaque-value-42",
        "x-portkey-provider": "anthropic",
    });
    let echo = "hunter2-22 sig-998877 sess-55443 jwt-112233 a-long-opaque-value-42 anthropic";
    let reply = Reply::text(401, echo);
    let seen = refused_with("openai_chat", "gpt-5", reply, None, headers).await;
    assert!(
        seen.contains("[redacted] [redacted] [redacted] [redacted] [redacted] anthropic"),
        "{seen}"
    );
}

/// A credential given as the user name of `base_url` is sent as `Basic` too.
#[tokio::test]
async fn an_echoed_user_name_of_the_base_url_is_redacted() {
    const TOKEN: &str = "gw-token-0123456789";
    const BASIC: &str = "Z3ctdG9rZW4tMDEyMzQ1Njc4OTo=";
    let echo = format!("Authorization: Basic {BASIC} user {TOKEN}");
    for (provider, name) in [
        ("anthropic", "claude-opus-5-5"),
        ("gemini", "gemini-2.5-flash"),
    ] {
        let reply = Reply::text(401, &echo);
        let seen = refused_with(provider, name, reply, Some(TOKEN), json!({})).await;
        for secret in [TOKEN, BASIC] {
            assert!(!seen.contains(secret), "{provider}: {secret}: {seen}");
        }
    }
    for provider in ["anthropic", "gemini"] {
        let server = StubServer::start(vec![Reply::text(401, &echo)]).await;
        let base = format!("{}/v1", server.url()).replacen("://", &format!("://{TOKEN}@"), 1);
        let error = ish_models::decisions::decide_from_args_async(&json!({
            "provider": provider, "model": "m", "base_url": base, "api_key": KEY,
            "text": "t", "questions": [{"type":"predicate","name":"q","instructions":"?"}]}))
        .await
        .unwrap_err();
        for secret in [TOKEN, BASIC] {
            assert!(!error.contains(secret), "{provider}: {secret}: {error}");
        }
    }
}

/// An echo can write the value escaped, and can repeat one part of a cookie.
#[tokio::test]
async fn escaped_forms_and_cookie_parts_of_a_credential_are_redacted() {
    const SLASHED: &str = "sk/live+0123456789=";
    let echo = r"json sk\/live+0123456789= url sk%2Flive%2B0123456789%3D cookie sid-abcdef123456";
    let server = StubServer::start(vec![Reply::text(401, echo)]).await;
    let mut m = model("openai_chat", "gpt-5", &server)
        .with_retry_attempts(0)
        .with_gateway_options(
            Some(&serde_json::json!({"cookie": "session=sid-abcdef123456; theme=dark"})),
            None,
            None,
        );
    m.api_key = SLASHED.into();
    let (result, _) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    let error = result.expect_err("refused").to_string();
    assert!(
        error.contains("json [redacted] url [redacted] cookie [redacted]"),
        "{error}"
    );
}

/// What an `openai_chat` call with key `key` and `headers` reports for a 401 whose body is `echo`.
async fn echoed(key: &str, headers: serde_json::Value, echo: &str) -> String {
    let server = StubServer::start(vec![Reply::text(401, echo)]).await;
    let mut m = model("openai_chat", "gpt-5", &server)
        .with_retry_attempts(0)
        .with_gateway_options(Some(&headers), None, None);
    m.api_key = key.into();
    let (result, _) = run(&m, &[user("hi")], &[], &ModelCallOptions::default()).await;
    result.expect_err("refused").to_string()
}

/// Percent-encoding with lower-case hex digits keeps the case of the value's own letters.
#[tokio::test]
async fn a_mixed_case_key_percent_encoded_in_lower_case_is_redacted() {
    let key = "sk/Live+AB12cd34=";
    let error = echoed(key, json!({}), "url sk%2fLive%2bAB12cd34%3d end").await;
    assert!(error.contains("url [redacted] end"), "{error}");
}

/// One part of a credential header can be echoed alone, with or without its quotes; a name
/// in it is no secret.
#[tokio::test]
async fn the_values_in_a_credential_header_are_redacted_and_its_names_are_not() {
    let error = echoed(
        KEY,
        json!({"x-auth-token": "Bearer tok-1234567890; tenant=acme"}),
        "token tok-1234567890 end",
    )
    .await;
    assert!(error.contains("token [redacted] end"), "{error}");
    let cookie = json!({"cookie": "sid=\"abcdef123456\""});
    let error = echoed(
        KEY,
        cookie,
        r#"plain abcdef123456 escaped \"abcdef123456\" end"#,
    )
    .await;
    assert!(!error.contains("abcdef123456"), "{error}");
    let cookie = json!({"cookie": "session_identifier=abcdef123456"});
    let error = echoed(KEY, cookie, "missing session_identifier field").await;
    assert!(
        error.contains("missing session_identifier field"),
        "{error}"
    );
}

/// The forms a JSON writer can give a value: its string escapes, and `+` as `\u002B`.
#[tokio::test]
async fn json_string_forms_of_a_credential_are_redacted() {
    let key = r#"sk"q\uo+te-123456"#;
    for echo in [
        r#"key sk\"q\\uo+te-123456 end"#,
        r#"key sk\"q\\uo\u002Bte-123456 end"#,
        r#"key sk\"q\\uo\u002bte-123456 end"#,
    ] {
        let error = echoed(key, json!({}), echo).await;
        assert!(error.contains("key [redacted] end"), "{echo}: {error}");
    }
}

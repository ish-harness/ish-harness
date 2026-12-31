//! A provider endpoint that redirects gets no credential sent on: the clients follow no redirect,
//! and the call fails at once (no retry) with an error naming the status and the target host.
//! Each case has a first stub answer 307 to a second stub on another host name (`localhost`
//! against `127.0.0.1`); the second must receive nothing.

mod common;
use common::*;
use ish_models::{ModelCallOptions, ModelError, ProviderModel};
use serde_json::json;

const KEY: &str = "fake-provider-key-0123456789";
const GATEWAY_KEY: &str = "fake-gateway-key-5555";

/// The first stub, answering 307 to the second one's matching path, and the second.
async fn redirecting_pair(path: &str) -> (StubServer, StubServer) {
    let target = StubServer::start(vec![]).await;
    let port = target.url().rsplit(':').next().unwrap().to_string();
    let location = format!("http://localhost:{port}{path}?leak=url-secret-1234");
    let first = StubServer::start(vec![
        Reply::text(307, "moved").with_header("location", &location)
    ])
    .await;
    (first, target)
}

fn assert_refused(error: &ModelError, target: &StubServer, first: &StubServer, what: &str) {
    let port = target.url().rsplit(':').next().unwrap().to_string();
    match error {
        ModelError::ProviderResponse {
            status: Some(307),
            message,
            ..
        } => {
            assert!(message.contains("HTTP 307"), "{what}: {message}");
            assert!(
                message.contains(&format!("a redirect to http://localhost:{port};")),
                "{what}: {message}"
            );
            for secret in [KEY, GATEWAY_KEY, "url-secret-1234"] {
                assert!(!message.contains(secret), "{what}: {message}");
            }
        }
        other => panic!("{what}: {other:?}"),
    }
    assert_eq!(
        first.request_count(),
        1,
        "{what}: a redirect is not retried"
    );
    assert_eq!(
        target.request_count(),
        0,
        "{what}: the redirect target received {:?}",
        target.requests()
    );
}

#[tokio::test]
async fn a_model_call_follows_no_redirect_for_any_provider_header_style() {
    // (provider, base path, the credential header the request carries)
    let cases = [
        ("anthropic", "/v1", "x-api-key"),
        ("gemini", "/v1beta", "x-goog-api-key"),
        ("openai_chat", "/v1", "authorization"),
        ("openai_responses", "/v1", "authorization"),
    ];
    for (provider, base, header) in cases {
        let (first, target) = redirecting_pair(&format!("{base}/next")).await;
        let mut model = ProviderModel::new(
            provider.into(),
            "m".into(),
            format!("{}{base}", first.url()),
            KEY.into(),
            None,
        );
        model.retry_attempts = 3;
        let (result, _) = run(&model, &[user("hi")], &[], &ModelCallOptions::default()).await;
        let error = result.expect_err("a redirect fails the call");
        let sent = &first.requests()[0];
        assert!(
            sent.header(header).is_some_and(|value| value.contains(KEY)),
            "{provider}: the first request carries {header}"
        );
        assert_refused(&error, &target, &first, provider);
    }
}

/// An Azure-style gateway key (`api-key`, a header reqwest does not treat as sensitive).
#[tokio::test]
async fn a_gateway_credential_header_does_not_follow_a_redirect() {
    let (first, target) = redirecting_pair("/v1/next").await;
    let headers = json!({"api-key": GATEWAY_KEY});
    let model = ProviderModel::new(
        "openai_chat".into(),
        "m".into(),
        format!("{}/v1", first.url()),
        KEY.into(),
        None,
    )
    .with_gateway_options(Some(&headers), None, None);
    let (result, _) = run(&model, &[user("hi")], &[], &ModelCallOptions::default()).await;
    let error = result.expect_err("a redirect fails the call");
    assert_eq!(first.requests()[0].header("api-key"), Some(GATEWAY_KEY));
    assert_refused(&error, &target, &first, "gateway");
}

/// The structured-decision client shares the provider clients and their retry loop.
#[tokio::test]
async fn a_decision_call_follows_no_redirect() {
    use ish_models::decisions::DecisionsClient;
    for provider in ["anthropic", "gemini", "openai"] {
        let (first, target) = redirecting_pair("/next").await;
        let client =
            DecisionsClient::new(provider.into(), "m".into(), Some(first.url()), KEY.into());
        let questions = vec![ish_models::DecisionQuestion::Predicate {
            name: "q".into(),
            instructions: "is it".into(),
        }];
        let error = client
            .decide("text", &questions)
            .await
            .expect_err("a redirect fails the call");
        let port = target.url().rsplit(':').next().unwrap().to_string();
        assert!(
            error.contains("HTTP 307")
                && error.contains(&format!("a redirect to http://localhost:{port};")),
            "{provider}: {error}"
        );
        assert!(!error.contains(KEY), "{provider}: {error}");
        assert_eq!(first.request_count(), 1, "{provider}");
        assert_eq!(
            target.request_count(),
            0,
            "{provider}: {:?}",
            target.requests()
        );
    }
}

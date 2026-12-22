//! Credentials must not reach a URL, and a URL in an error must not carry a secret.

mod common;
use common::*;
use ish_models::{ModelCallOptions, ModelError, ProviderModel};

const KEY: &str = "fake-gemini-key-0123456789";
const URL_SECRET: &str = "fake-url-secret-9876";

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
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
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

#[tokio::test]
async fn a_base_url_query_is_dropped_from_transport_errors() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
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

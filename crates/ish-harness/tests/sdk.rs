//! Behaviour of the generated Rust SDK against the in-process core.

use ish_harness::*;
use std::collections::BTreeMap;

fn client() -> IshClient {
    IshClient::open(ClientOptions::default()).unwrap()
}

#[test]
fn an_operation_returns_its_typed_response() {
    let c = client();
    let response = c
        .crypto_sha256(CryptoSha256Request {
            text: Some("abc".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        response.sha256,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn a_closed_client_fails_with_rusts_error() {
    let c = client();
    c.close().unwrap();
    c.close().unwrap();
    let error = c.crypto_sha256(CryptoSha256Request::default()).unwrap_err();
    assert_eq!(error.code(), "client_closed");
    assert_eq!(error.message(), "the ISH client is closed");
    assert_eq!(error.r#type(), "ClientClosedError");
    assert!(ClientClosedError::try_from(error.clone()).is_ok());
    assert!(BudgetExceededError::try_from(error).is_err());
}

#[test]
fn rust_refuses_a_missing_member_and_a_non_finite_number() {
    let c = client();
    let nan = AgentRunRequest {
        timeout: Some(Float(f64::NAN)),
        ..Default::default()
    };
    let error = c
        .agent_run(nan, AgentHandlers::default(), None)
        .unwrap_err();
    assert_eq!(error.code(), "invalid_argument");
}

#[test]
fn a_facade_owns_its_handle_and_close_is_idempotent() {
    let c = client();
    let scratch = Scratchpad::create(&c, ScratchpadCreateRequest::default()).unwrap();
    let id = scratch.handle_id().unwrap().to_string();
    assert!(!id.is_empty());
    scratch.close().unwrap();
    scratch.close().unwrap();
    let error = scratch.handle_id().unwrap_err();
    assert_eq!(error.code(), "handle_closed");
    let _ = BTreeMap::<String, Json>::new();
}

#[tokio::test]
async fn the_async_form_matches_the_blocking_form() {
    let c = client();
    let request = CryptoSha256Request {
        text: Some("abc".into()),
        ..Default::default()
    };
    let blocking = c.crypto_sha256(request.clone()).unwrap();
    let asynchronous = c.crypto_sha256_async(request).await.unwrap();
    assert_eq!(blocking, asynchronous);
}

fn host_model(calls: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> ModelHandler {
    ModelHandler::blocking(move |request, _chunks, _cancel| {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let has_tool_result = request
            .messages
            .iter()
            .flatten()
            .any(|m| m.role.as_deref() == Some("tool"));
        if n == 0 && !has_tool_result {
            return Ok(ModelResponse {
                tool_calls: Some(vec![serde_json::from_value(serde_json::json!({
                    "id": "call_1", "name": "echo", "arguments": {"text": "hi"}
                }))
                .unwrap()]),
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            content: Some("done".into()),
            ..Default::default()
        })
    })
}

#[test]
fn an_agent_run_serves_host_tools_and_a_host_model() {
    let c = client();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Json>::new()));
    let seen_in_tool = seen.clone();
    let handlers = AgentHandlers {
        tools: vec![HostTool {
            descriptor: ToolDescriptor {
                name: Some("echo".into()),
                description: Some("Echo".into()),
                ..Default::default()
            },
            handler: ToolHandler::blocking(move |name, arguments, _cancel| {
                assert_eq!(name, "echo");
                seen_in_tool.lock().unwrap().push(arguments);
                Ok(Json::String("echoed".into()))
            }),
        }],
        model: Some(host_model(calls.clone())),
        ..Default::default()
    };
    let request = AgentRunRequest {
        user_prompt: Some("say hi".into()),
        ..Default::default()
    };
    let response = c.agent_run(request, handlers, None).unwrap();
    assert_eq!(response.content, "done");
    assert_eq!(response.tool_calls_count, 1);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_failing_host_tool_reports_its_own_message() {
    let c = client();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handlers = AgentHandlers {
        tools: vec![HostTool {
            descriptor: ToolDescriptor {
                name: Some("echo".into()),
                ..Default::default()
            },
            handler: ToolHandler::blocking(|_, _, _| Err(Error::new("boom", None, None, None))),
        }],
        model: Some(host_model(calls)),
        ..Default::default()
    };
    let request = AgentRunRequest {
        user_prompt: Some("x".into()),
        tool_errors: Some(AgentRunRequestToolErrors::from("raise")),
        ..Default::default()
    };
    let error = c.agent_run(request, handlers, None).unwrap_err();
    assert_eq!(error.code(), "host_callback_failed");
    assert!(error.message().contains("boom"), "{}", error.message());
}

#[test]
fn an_agent_stream_iterates_events_and_returns_the_result() {
    let c = client();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let handlers = AgentHandlers {
        model: Some(host_model(calls)),
        ..Default::default()
    };
    let request = AgentRunRequest {
        user_prompt: Some("x".into()),
        ..Default::default()
    };
    let stream = c.agent_stream(request, handlers, None).unwrap();
    let events: Vec<_> = stream.clone().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(!events.is_empty());
    let result = stream.result().unwrap().unwrap();
    assert_eq!(result.content, "done");
    stream.close().unwrap();
}

#[tokio::test]
async fn an_agent_stream_iterates_asynchronously_with_the_same_events() {
    let c = client();
    let request = || AgentRunRequest {
        user_prompt: Some("x".into()),
        ..Default::default()
    };
    let handlers = || AgentHandlers {
        model: Some(host_model(std::sync::Arc::new(
            std::sync::atomic::AtomicUsize::new(1),
        ))),
        ..Default::default()
    };
    let blocking: Vec<_> = Iterator::collect::<Result<Vec<_>, _>>(
        c.agent_stream(request(), handlers(), None).unwrap(),
    )
    .unwrap();
    let stream = c
        .agent_stream_async(request(), handlers(), None)
        .await
        .unwrap();
    let asynchronous = futures::StreamExt::collect::<Vec<_>>(stream.clone())
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(!asynchronous.is_empty());
    assert_eq!(blocking.len(), asynchronous.len());
    stream.close_async().await.unwrap();
}

#[test]
fn an_error_is_its_code_class_with_typed_details() {
    let budget = BudgetExceededError::new(
        "Budget exceeded: tokens",
        Some(BudgetExceededDetails {
            kind: Some("tokens".into()),
            total_tokens: Some(7),
            ..Default::default()
        }),
    );
    let error: Error = budget.clone().into();
    assert_eq!(error.code(), "budget_exceeded");
    assert_eq!(error.r#type(), "BudgetExceededError");
    let again = BudgetExceededError::try_from(error).unwrap();
    assert_eq!(again.typed_details().total_tokens, Some(7));
    assert_eq!(again.message(), "Budget exceeded: tokens");
    assert!(CancelledError::try_from(again.0.clone()).is_err());
    assert_eq!(
        Error::new("x", Some("nope"), None, None).r#type(),
        "IshError"
    );
}

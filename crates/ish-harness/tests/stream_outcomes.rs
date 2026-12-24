//! How a stream ends when its run fails or is cancelled, the same in every SDK: the loop ends with no error after the
//! events, and `result()` reports the run's own outcome (its failure with its code and message, or the response with
//! stop reason `cancelled`). A session turn that fails ends its prompt stream and the session's event stream with
//! `turn_end` (stop reason `error`, the failure's message).

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::errors::Error;
use ish_harness::types::{AgentRunRequest, ModelResponse};
use ish_harness::*;
use serde_json::{json, Map, Value as Json};

fn failing_model() -> Agent {
    Agent::new().model_handler(
        |_request: types::HostModelRequest, _chunks: ModelChunks| -> Result<ModelResponse, Error> {
            Err(Error::new("the model is down", None, Map::new(), None))
        },
    )
}

fn assert_run_failure(result: Result<types::AgentRunResponse, Error>, message: &str) {
    let error = result.expect_err("the result of a failed run");
    assert_eq!(error.code(), Some("model_failure"), "{error}");
    assert!(error.to_string().contains(message), "{error}");
}

#[test]
fn a_failed_streamed_run_ends_the_loop_and_its_result_reports_the_failure() {
    let stream = failing_model().stream("x").unwrap();
    let items: Vec<_> = stream.clone().collect();
    assert!(items.is_empty(), "{items:?}");
    assert_run_failure(stream.result(), "the model is down");
    stream.close().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_streamed_run_ends_the_async_loop_and_its_result_reports_the_failure() {
    let stream = failing_model().stream_async("x").await.unwrap();
    let items: Vec<_> = futures::StreamExt::collect(stream.clone()).await;
    assert!(items.is_empty(), "{items:?}");
    assert_run_failure(stream.result_async().await, "the model is down");
    stream.close_async().await.unwrap();
}

#[test]
fn a_cancelled_streamed_run_ends_the_loop_and_its_result_is_cancelled() {
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let agent = Agent::new().model_handler(
        move |_request: types::HostModelRequest,
              _chunks: ModelChunks|
              -> Result<ModelResponse, Error> {
            cancel.cancel();
            Ok(ModelResponse::new().content("done"))
        },
    );
    let stream = agent
        .stream_with("x", AgentRunRequest::new().cancellation(&cancellation))
        .unwrap();
    for item in stream.clone() {
        item.unwrap();
    }
    let response = stream.result().unwrap();
    assert_eq!(
        serde_json::to_value(&response.stop_reason).unwrap(),
        json!("cancelled")
    );
    stream.close().unwrap();
}

/// A loopback model server that refuses every request (HTTP 400) after `delay`. Returns the base URL.
fn failing_model_server(delay: std::time::Duration) -> String {
    model_server(
        delay,
        "400 Bad Request",
        "application/json",
        json!({"error": {"message": "the provider is down", "type": "invalid_request_error"}})
            .to_string(),
    )
}

/// A loopback model server that gives every request the same answer after `delay`. Returns the base URL.
fn model_server(
    delay: std::time::Duration,
    status: &'static str,
    content_type: &'static str,
    answer: String,
) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let length = String::from_utf8_lossy(&request)
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0_u8; length];
            let _ = stream.read_exact(&mut body);
            std::thread::sleep(delay);
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    format!("http://{address}/v1")
}

#[test]
fn a_failed_session_turn_ends_its_streams_with_turn_end_and_its_result_reports_the_failure() {
    let base_url = failing_model_server(std::time::Duration::ZERO);
    let session = Agent::new()
        .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": base_url, "api_key": "fixture", "retry_attempts": 0}))
        .start_session()
        .unwrap();
    let turn = session.prompt("x").unwrap();
    let events: Vec<_> = turn.clone().map(Result::unwrap).collect();
    let last = events.last().expect("the turn's events");
    assert_eq!(last.event_type, "turn_end");
    assert_eq!(last.data["stop_reason"], "error");
    assert!(
        last.data["message"]
            .as_str()
            .unwrap_or("")
            .contains("the provider is down"),
        "{last:?}"
    );
    assert_run_failure(turn.result(), "the provider is down");
    let log = session.events().unwrap();
    let mut ended: Option<Map<String, Json>> = None;
    for event in log.clone() {
        let event = event.unwrap();
        if serde_json::to_value(&event.kind).unwrap() == json!("turn_end") {
            ended = Some(event.payload);
            break;
        }
    }
    let ended = ended.expect("turn_end in the session's event stream");
    assert_eq!(ended["stop_reason"], "error");
    assert!(
        ended["message"]
            .as_str()
            .unwrap_or("")
            .contains("the provider is down"),
        "{ended:?}"
    );
    log.close().unwrap();
    turn.close().unwrap();
    session.close().unwrap();
}

/// What a provider sends is parsed with a limit of 128 levels: however deep it nests, the run ends with a result or an error.
#[test]
fn a_provider_answer_nested_100000_levels_deep_ends_the_run_and_not_the_process() {
    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let finish =
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}).to_string();
    let call = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [
        {"index": 0, "id": "call_1", "type": "function", "function": {"name": "look", "arguments": deep}}
    ]}}]})
    .to_string();
    let text = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": deep}, "finish_reason": "stop"}]})
        .to_string();
    for frames in [vec![deep.clone()], vec![call, finish], vec![text]] {
        let body: String = frames
            .iter()
            .map(String::as_str)
            .chain(["[DONE]"])
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        let base_url = model_server(
            std::time::Duration::ZERO,
            "200 OK",
            "text/event-stream",
            body,
        );
        let run = Agent::new()
            .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": base_url, "api_key": "fixture", "retry_attempts": 0}))
            .max_turns(2)
            .run("x");
        match run {
            Ok(response) => println!("ended: {:?}", response.stop_reason),
            Err(error) => println!("refused: {:.200}", error.to_string()),
        }
    }
}

/// The stream of a model that sends "a", waits until it is let go, then sends "b"; read up to "a".
fn gated_stream() -> (AgentStream, std::sync::mpsc::Sender<()>) {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let agent = Agent::new().model_handler(move |_, chunks: ModelChunks| {
        chunks.send("a")?;
        let _ = released
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(60));
        chunks.send("b")?;
        Ok(types::ModelResponse::new().content("ab"))
    });
    let stream = agent.stream("x").unwrap();
    while stream.next().unwrap().unwrap().data != "a" {}
    (stream, release)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_pull_takes_no_event() {
    let (stream, release) = gated_stream();
    let waiting = tokio::time::timeout(std::time::Duration::from_millis(1), stream.next_async());
    assert!(waiting.await.is_err());
    release.send(()).unwrap();
    assert_eq!(stream.next_async().await.unwrap().unwrap().data, "b");
    stream.close().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocking_pull_takes_the_event_a_dropped_one_waited_for() {
    let (stream, release) = gated_stream();
    let waiting = tokio::time::timeout(std::time::Duration::from_millis(1), stream.next_async());
    assert!(waiting.await.is_err());
    release.send(()).unwrap();
    let blocking = tokio::task::spawn_blocking(move || stream.next().unwrap().unwrap().data);
    assert_eq!(blocking.await.unwrap(), "b");
}

//! An error from a pull in the loop over a stream (the pull operation itself fails, not the run) is surfaced once and ends the
//! loop, and the stream's result is then Rust's `stream_closed`. The pull is made to fail for real: Rust's side of the stream is
//! released by id before the loop, so the test needs no fault hook in the library.

use crate::errors::Error;
use crate::runtime::native_call;
use crate::types::ModelResponse;
use crate::{Agent, AgentStream, ModelChunks};
use serde_json::json;

fn agent() -> Agent {
    Agent::new().model_handler(
        |_request: crate::types::HostModelRequest,
         _chunks: ModelChunks|
         -> Result<ModelResponse, Error> { Ok(ModelResponse::new().content("done")) },
    )
}

/// Releases Rust's side of the stream, behind the SDK's back.
fn release(stream: &AgentStream) {
    let id = stream.native_handle().unwrap();
    native_call("handle.close", &json!({"handle": id}).to_string()).unwrap();
}

fn assert_closed_after_one_error(failures: usize, stream: &AgentStream) {
    assert_eq!(failures, 1, "the loop surfaced {failures} errors");
    let error = stream.result().expect_err("the result after a failed pull");
    assert_eq!(error.code(), Some("stream_closed"), "{error}");
}

#[test]
fn an_error_from_a_pull_in_the_loop_is_surfaced_once() {
    let stream = agent().stream("x").unwrap();
    release(&stream);
    // At most five items: a loop that keeps pulling after the error would never end.
    let failures = stream.clone().take(5).filter(Result::is_err).count();
    assert_closed_after_one_error(failures, &stream);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_from_a_pull_in_the_async_loop_is_surfaced_once() {
    let stream = agent().stream_async("x").await.unwrap();
    release(&stream);
    let failures = futures::StreamExt::count(futures::StreamExt::filter(
        futures::StreamExt::take(stream.clone(), 5),
        |item| std::future::ready(item.is_err()),
    ))
    .await;
    tokio::task::spawn_blocking(move || assert_closed_after_one_error(failures, &stream))
        .await
        .unwrap();
}

//! A stream dropped while an asynchronous pull is in flight is released, so its run ends: the pending pull holds the stream's
//! handle, never the stream's own slot (no reference cycle keeps it alive).

use crate::runtime::native_call;
use crate::types::ModelResponse;
use crate::Agent;
use std::time::{Duration, Instant};

/// Pulls the stream `id` behind the SDK's back until Rust refuses it: `Some(code)` for the error, `None` when the stream is
/// still open after 10 s. A stream that reached its end while still open answers with no event; it is pulled again, since its
/// release can come later (when the dropped pull ends on a loaded machine).
fn released(id: String) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match native_call(
            "agent.stream.advance",
            &serde_json::json!({"stream": id}).to_string(),
        ) {
            Err(error) => return Some(error.code().unwrap_or("").to_string()),
            Ok(_) if Instant::now() >= deadline => return None,
            Ok(answer) if answer["event"].is_null() => {
                std::thread::sleep(Duration::from_millis(25))
            }
            Ok(_) => continue,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_dropped_while_a_pull_is_in_flight_is_released_and_its_run_ends() {
    let agent = Agent::new().model_handler(|_, _| Ok(ModelResponse::new().content("done")));
    let mut stream = agent.stream_async("x").await.unwrap();
    let id = stream.native_handle().unwrap();
    {
        let mut pull = std::pin::pin!(futures::StreamExt::next(&mut stream));
        let _ = futures::poll!(pull.as_mut()); // the pull is in flight; this future is dropped before it ends
    }
    drop(stream);
    let answer = tokio::task::spawn_blocking(move || released(id))
        .await
        .unwrap();
    assert_eq!(
        answer.as_deref(),
        Some("stream_closed"),
        "the dropped stream was never released"
    );
}

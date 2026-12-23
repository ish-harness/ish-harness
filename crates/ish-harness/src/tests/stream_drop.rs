//! A stream dropped while an asynchronous pull is in flight is released at once, so its run ends: the pending pull holds the
//! stream's id and its call, never the stream's handle. The run here cannot end by itself (its tool waits to be cancelled), and
//! nothing pulls the stream behind the SDK's back: only the release of the dropped stream ends the pull and the run.

use crate::errors::Error;
use crate::runtime::native_call;
use crate::types::{ModelResponse, ToolCall};
use crate::{Agent, Cancellation, Tool};
use serde_json::{json, Map, Value as Json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// Whether Rust still holds the stream `id`, asked by id without pulling it: the result of a stream whose run goes on is
/// refused as not finished, and a released stream is not known at all.
fn stream_open(id: &str) -> bool {
    let answer = native_call("agent.stream.result", &json!({"stream": id}).to_string());
    matches!(answer, Err(error) if error.code() == Some("stream_not_finished"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_dropped_while_a_pull_is_in_flight_is_released_and_its_run_ends() {
    let (started, began) = mpsc::channel::<()>();
    let (woke, woken) = mpsc::channel::<bool>();
    let (started, woke) = (Mutex::new(started), Mutex::new(woke));
    let tool = Tool::new(
        "echo",
        "Waits to be cancelled.",
        "text: string",
        move |_: Map<String, Json>, cancellation: Cancellation| -> Result<Json, Error> {
            let _ = started.lock().unwrap().send(());
            let cancelled = cancellation.wait(Some(60.0))?;
            let _ = woke.lock().unwrap().send(cancelled);
            Ok(json!("stopped"))
        },
    );
    let turns = AtomicUsize::new(0);
    let agent = Agent::new().tools([&tool]).model_handler(move |_, _| {
        if turns.fetch_add(1, Ordering::SeqCst) == 0 {
            let call: ToolCall = serde_json::from_value(
                json!({"id": "call_1", "name": "echo", "arguments": {"text": "hi"}}),
            )
            .unwrap();
            return Ok(ModelResponse::new().tool_calls([call]));
        }
        Ok(ModelResponse::new().content("done"))
    });
    let mut stream = agent.stream_async("x").await.unwrap();
    let id = stream.native_handle().unwrap();
    // Pulls until the tool runs and no event has arrived for a while: the pull then in flight is one that only the end of the
    // run can answer (the events before the tool's wait were all taken).
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut tool_runs, mut quiet_since) = (false, Instant::now());
    while !(tool_runs && quiet_since.elapsed() >= Duration::from_millis(500)) {
        assert!(
            Instant::now() < deadline,
            "no pull stayed in flight (tool started: {tool_runs})"
        );
        let polled = {
            let mut pull = std::pin::pin!(futures::StreamExt::next(&mut stream));
            futures::poll!(pull.as_mut())
        };
        if polled.is_ready() {
            quiet_since = Instant::now();
        }
        tool_runs = tool_runs || began.try_recv().is_ok();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(stream_open(&id), "the stream closed before it was dropped");
    drop(stream);
    let cancelled =
        tokio::task::spawn_blocking(move || woken.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap();
    assert_eq!(
        cancelled,
        Ok(true),
        "the run of the dropped stream was not ended: its pull in flight kept the stream"
    );
    assert!(!stream_open(&id), "the dropped stream was never released");
}

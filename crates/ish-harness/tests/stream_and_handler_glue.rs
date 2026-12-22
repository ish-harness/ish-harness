//! The language's own cleanup, cancel and thread hooks of the Rust SDK: each calls one core operation (a stream's cancellation,
//! a handler's failure, a fleet's close).

use ish_harness::errors::Error;
use ish_harness::types::{AgentRunRequest, ModelResponse, ToolCall};
use ish_harness::*;
use serde_json::{json, Map, Value as Json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A host model that asks for the tool `echo` once, then answers `done`.
fn tool_then_done(
) -> impl Fn(types::HostModelRequest, ModelChunks) -> Result<ModelResponse, Error> + Send + Sync + 'static
{
    let calls = Arc::new(AtomicUsize::new(0));
    move |_request, _chunks| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let call: ToolCall = serde_json::from_value(
                json!({"id": "call_1", "name": "echo", "arguments": {"text": "hi"}}),
            )
            .unwrap();
            return Ok(ModelResponse::new().tool_calls([call]));
        }
        Ok(ModelResponse::new().content("done"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cancellation_of_an_async_stream_stays_linked_while_the_stream_is_open() {
    let (started, began) = mpsc::channel::<()>();
    let started = Mutex::new(started);
    let (saw, seen) = mpsc::channel::<bool>();
    let saw = Mutex::new(saw);
    let tool = Tool::new(
        "echo",
        "Echo.",
        "text: string",
        move |_: Map<String, Json>, cancellation: Cancellation| -> Result<Json, Error> {
            let _ = started.lock().unwrap().send(());
            let cancelled = cancellation.wait(Some(10.0)).unwrap_or(false);
            let _ = saw.lock().unwrap().send(cancelled);
            Ok(json!("stopped"))
        },
    );
    let cancel = Cancellation::new();
    let agent = Agent::new().tools([&tool]).model_handler(tool_then_done());
    let stream = agent
        .stream_with_async("go", AgentRunRequest::new().cancellation(&cancel))
        .await
        .unwrap();
    let pulling = {
        let stream = stream.clone();
        tokio::spawn(async move { while let Ok(Some(_)) = stream.next_async().await {} })
    };
    tokio::task::spawn_blocking(move || began.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .expect("the tool never ran");
    cancel.cancel();
    let cancelled = tokio::task::spawn_blocking(move || seen.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap();
    assert_eq!(
        cancelled,
        Ok(true),
        "cancelling the caller's Cancellation did not reach the open stream's run"
    );
    pulling.await.unwrap();
    let _ = stream.close();
}

#[test]
fn a_panicking_host_function_fails_its_request_as_a_failing_one_does() {
    let tool = Tool::new(
        "echo",
        "Echo.",
        "text: string",
        |_: Map<String, Json>, _: Cancellation| -> Result<Json, Error> {
            panic!("the tool panicked")
        },
    );
    let agent = Agent::new()
        .tools([&tool])
        .model_handler(tool_then_done())
        .tool_errors("raise");
    let error = agent.run("go").unwrap_err();
    assert_eq!(error.code(), Some("host_callback_failed"), "{error}");
    assert!(error.message().contains("the tool panicked"), "{error}");
}

#[test]
fn closing_a_fleet_whose_handler_uses_the_fleet_does_not_deadlock() {
    let slot: Arc<Mutex<Option<Fleet>>> = Arc::new(Mutex::new(None));
    let (started, began) = mpsc::channel::<()>();
    let started = Mutex::new(started);
    let reach = slot.clone();
    let subagent = Subagent::new(
        "worker",
        "Waits, then reads its fleet.",
        move |_: Map<String, Json>, cancellation: Cancellation| -> Result<Json, Error> {
            let _ = started.lock().unwrap().send(());
            cancellation.wait(Some(20.0))?;
            let fleet = reach.lock().unwrap().clone();
            let listed = fleet.map(|fleet| fleet.list().map(|jobs| jobs.len()));
            Ok(json!(format!("{listed:?}")))
        },
    );
    let fleet = Fleet::new([subagent], FleetOptions::new()).unwrap();
    *slot.lock().unwrap() = Some(fleet.clone());
    fleet.launch("worker", "go").unwrap();
    began
        .recv_timeout(Duration::from_secs(30))
        .expect("the job never started");
    let (closed, done) = mpsc::channel();
    let closing = fleet.clone();
    std::thread::spawn(move || {
        let _ = closed.send(closing.close());
    });
    let outcome = done.recv_timeout(Duration::from_secs(60));
    assert!(
        matches!(outcome, Ok(Ok(()))),
        "closing the fleet deadlocked with its own handler: {outcome:?}"
    );
    slot.lock().unwrap().take();
}

#[test]
fn a_chunk_sent_after_the_run_ended_raises_chunk_refused() {
    let kept: Arc<Mutex<Vec<ModelChunks>>> = Arc::new(Mutex::new(Vec::new()));
    let keep = kept.clone();
    let agent = Agent::new().model_handler(move |_, chunks| {
        keep.lock().unwrap().push(chunks);
        Ok(ModelResponse::new().content("done"))
    });
    assert_eq!(agent.run("x").unwrap().content, "done");
    let error = kept.lock().unwrap()[0].send("late").unwrap_err();
    assert_eq!(error.code(), Some("chunk_refused"), "{error}");
}

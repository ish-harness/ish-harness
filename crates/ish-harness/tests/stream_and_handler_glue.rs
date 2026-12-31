//! The language's own cleanup, cancel and thread hooks of the Rust SDK: each calls one core operation (a stream's cancellation,
//! a handler's failure, a fleet's close).

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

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

/// An agent whose first turn calls `echo`; the tool signals `started`, then waits on its own request's cancellation.
fn waiting_in_a_tool(started: mpsc::Sender<()>) -> Agent {
    let started = Mutex::new(started);
    let tool = Tool::new(
        "echo",
        "Echo.",
        "text: string",
        move |_: Map<String, Json>, cancellation: Cancellation| -> Result<Json, Error> {
            let _ = started.lock().unwrap().send(());
            let _ = cancellation.wait(Some(30.0));
            Ok(json!("stopped"))
        },
    );
    Agent::new().tools([&tool]).model_handler(tool_then_done())
}

/// Cancelling one call's future (dropping it) cancels that call only: the Cancellation the caller shares with other calls stays
/// uncancelled and a later call under it runs to its end.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_calls_future_leaves_the_callers_shared_cancellation_alone() {
    let (started, began) = mpsc::channel::<()>();
    let shared = Cancellation::new();
    let agent = waiting_in_a_tool(started);
    let run = agent.run_with_async("x", AgentRunRequest::new().cancellation(&shared));
    let waited = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            _ = run => panic!("the run ended before its tool was cancelled"),
            _ = tokio::task::spawn_blocking(move || began.recv_timeout(Duration::from_secs(20))) => {}
        }
    })
    .await;
    assert!(waited.is_ok(), "the tool never started");
    assert!(
        !shared.is_cancelled(),
        "cancelling one call's future cancelled the Cancellation other calls share"
    );
    let later = Agent::new().model_handler(|_, _| Ok(ModelResponse::new().content("done")));
    let answer = tokio::task::spawn_blocking(move || {
        later.run_with("x", AgentRunRequest::new().cancellation(&shared))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        answer.content, "done",
        "a later call under the shared Cancellation"
    );
}

/// Closing one call's stream cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a
/// later call under it runs to its end.
#[test]
fn closing_a_calls_stream_leaves_the_callers_shared_cancellation_alone() {
    let (started, began) = mpsc::channel::<()>();
    let shared = Cancellation::new();
    let stream = waiting_in_a_tool(started)
        .stream_with("x", AgentRunRequest::new().cancellation(&shared))
        .unwrap();
    let pulling = {
        let stream = stream.clone();
        std::thread::spawn(move || {
            let _ = stream.next();
        })
    };
    began
        .recv_timeout(Duration::from_secs(20))
        .expect("the tool never started");
    let _ = stream.close();
    assert!(
        !shared.is_cancelled(),
        "closing one call's stream cancelled the Cancellation other calls share"
    );
    let later = Agent::new().model_handler(|_, _| Ok(ModelResponse::new().content("done")));
    let answer = later
        .run_with("x", AgentRunRequest::new().cancellation(&shared))
        .unwrap();
    assert_eq!(
        answer.content, "done",
        "a later call under the shared Cancellation"
    );
    pulling.join().unwrap();
}

/// Cancelling one job of a fleet cancels that job's request only (Rust's `__ish_cancel` notice for its id; no call's token is cancelled):
/// the handler blocked in `Cancellation::wait` wakes, keeps running and still answers, and Rust waits for that answer; the handler of the
/// other job running beside it is not cancelled.
#[test]
fn cancelling_one_fleet_job_wakes_only_its_own_handler_which_keeps_running_and_answers() {
    let (started, began) = mpsc::channel::<String>();
    let started = Mutex::new(started);
    let woke: Arc<Mutex<std::collections::BTreeMap<String, bool>>> = Arc::default();
    let finished: Arc<Mutex<std::collections::BTreeSet<String>>> = Arc::default();
    let (record, done) = (woke.clone(), finished.clone());
    let worker = Subagent::new(
        "worker",
        "Waits on its cancellation.",
        move |arguments: Map<String, Json>, cancellation: Cancellation| -> Result<Json, Error> {
            let prompt = arguments["prompt"].as_str().unwrap_or("").to_string();
            let _ = started.lock().unwrap().send(prompt.clone());
            let limit = if prompt == "a" { 10.0 } else { 3.0 };
            let cancelled = cancellation.wait(Some(limit)).unwrap_or(false);
            std::thread::sleep(Duration::from_millis(50)); // still running after the notice
            record.lock().unwrap().insert(prompt.clone(), cancelled);
            done.lock().unwrap().insert(prompt.clone());
            Ok(json!(format!("stopped {prompt}")))
        },
    );
    let fleet = Fleet::new([worker], FleetOptions::new()).unwrap();
    let a = fleet.launch("worker", "a").unwrap().job.unwrap().job_id;
    let b = fleet.launch("worker", "b").unwrap().job.unwrap().job_id;
    for _ in 0..2 {
        began
            .recv_timeout(Duration::from_secs(20))
            .expect("the jobs never started");
    }
    fleet.cancel(&a).unwrap();
    fleet.drain().unwrap();
    let woke = woke.lock().unwrap().clone();
    assert_eq!(
        woke,
        [("a".to_string(), true), ("b".to_string(), false)].into(),
        "cancelling job a woke the handlers {woke:?}"
    );
    assert_eq!(
        finished.lock().unwrap().len(),
        2,
        "Rust did not wait for the cancelled handler's answer"
    );
    assert_eq!(fleet.get(&a).unwrap().unwrap().status, "cancelled");
    let job = fleet.get(&b).unwrap().unwrap();
    assert_eq!(
        (job.status.as_str(), job.result.as_deref()),
        ("completed", Some("stopped b"))
    );
    fleet.close().unwrap();
}

/// A drain cancelled after it started fails with `stream_cancelled`; the job it waited for goes on, and a later drain waits for its end.
#[test]
fn a_cancelled_drain_leaves_the_jobs_running() {
    let (started, began) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let (started, released) = (Mutex::new(started), Mutex::new(released));
    let woken: Arc<Mutex<Vec<bool>>> = Arc::default();
    let record = woken.clone();
    let worker = Subagent::new(
        "worker",
        "Waits.",
        move |_: Map<String, Json>, cancellation: Cancellation| -> Result<Json, Error> {
            let _ = started.lock().unwrap().send(());
            let _ = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(60));
            record.lock().unwrap().push(cancellation.is_cancelled());
            Ok(json!("done"))
        },
    );
    let fleet = Fleet::new([worker], FleetOptions::new()).unwrap();
    let job = fleet.launch("worker", "x").unwrap().job.unwrap().job_id;
    began
        .recv_timeout(Duration::from_secs(20))
        .expect("the job never started");
    let stop = Cancellation::new();
    let request = types::AsyncFleetDrainRequest::new()
        .timeout_seconds(60.0)
        .cancellation(&stop);
    let (answer, ended) = mpsc::channel();
    let draining = fleet.clone();
    let drainer = std::thread::spawn(move || answer.send(draining.drain_with(request)).unwrap());
    // the SDK gives no sign of a call Rust started: a drain that failed at once would answer here
    assert!(ended.recv_timeout(Duration::from_millis(500)).is_err());
    stop.cancel();
    let refused = ended
        .recv_timeout(Duration::from_secs(20))
        .expect("the cancelled drain never ended");
    assert_eq!(refused.unwrap_err().code(), Some("stream_cancelled"));
    drainer.join().unwrap();
    assert_eq!(fleet.get(&job).unwrap().unwrap().status, "running");
    assert!(woken.lock().unwrap().is_empty());
    release.send(()).unwrap();
    assert!(fleet.drain().unwrap().idle);
    assert_eq!(fleet.get(&job).unwrap().unwrap().status, "completed");
    assert_eq!(*woken.lock().unwrap(), [false]);
    fleet.close().unwrap();
}

//! Handlers of a call: a blocking call serves one at a time (Rust decides), an asynchronous call is not bounded by Rust,
//! and an asynchronous handler is refused before it is invoked when the call is blocking.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::errors::Error;
use ish_harness::types::{A2aMessageInput, NodeKind, WorkflowGraphAddNodeRequest};
use ish_harness::*;
use serde_json::{json, Map, Value as Json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn graph(
    function: impl Fn(Map<String, Json>, Cancellation) -> Result<Json, Error> + Send + Sync + 'static,
    items: usize,
) -> Graph {
    let graph = Graph::new(GraphOptions::new().entry("node").max_steps(5)).unwrap();
    let request = if items == 0 {
        WorkflowGraphAddNodeRequest::new().kind(NodeKind::STEP)
    } else {
        WorkflowGraphAddNodeRequest::new()
            .kind(NodeKind::MAP_FAN_OUT)
            .items_path("items")
            .output_key("mapped")
            .max_concurrency(items as i64)
    };
    graph.add_node_with("node", function, request).unwrap();
    graph.add_edge("node", "END").unwrap();
    graph
}

fn counting(
    running: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
) -> impl Fn(Map<String, Json>, Cancellation) -> Result<Json, Error> + Send + Sync + 'static {
    move |_args, _cancel| {
        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        running.fetch_sub(1, Ordering::SeqCst);
        Ok(json!({"ok": 1}))
    }
}

#[test]
fn a_blocking_call_never_overlaps_its_handlers_and_the_async_form_does() {
    let state = json!({"items": [0, 1, 2, 3]});
    for asynchronous in [false, true] {
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let graph = graph(counting(running, peak.clone()), 4);
        let workflow = Workflow::new("w", WorkflowOptions::new()).unwrap();
        if asynchronous {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime
                .block_on(workflow.run_graph_async(&graph, state.clone()))
                .unwrap();
            assert!(
                peak.load(Ordering::SeqCst) > 1,
                "the async form overlaps its handlers"
            );
        } else {
            workflow.run_graph(&graph, state.clone()).unwrap();
            assert_eq!(
                peak.load(Ordering::SeqCst),
                1,
                "a blocking call serves one handler at a time"
            );
        }
    }
}

#[test]
fn an_asynchronous_handler_in_a_blocking_call_is_refused_before_it_is_invoked() {
    let invoked = Arc::new(AtomicBool::new(false));
    let seen = invoked.clone();
    let later = AsyncTool::new(
        "later",
        "An asynchronous handler.",
        "",
        move |_: Map<String, Json>, _: Cancellation| {
            seen.store(true, Ordering::SeqCst);
            async { Ok::<Json, Error>(json!({"ok": 1})) }
        },
    );
    assert!(later.is_async());
    let router = A2aRouter::new(A2aRouterOptions::new()).unwrap();
    router.register_endpoint("later").unwrap();
    let message = || {
        A2aMessageInput::new()
            .sender("me")
            .recipient("later")
            .payload(json!({}))
    };
    let error = router
        .send(message(), [&later])
        .expect_err("a blocking call refuses an asynchronous handler");
    assert_eq!(error.code(), Some("async_handler_in_sync_call"));
    assert!(
        !invoked.load(Ordering::SeqCst),
        "the handler was never invoked"
    );

    // The async form runs it.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(router.send_async(message(), [&later]))
        .unwrap();
    assert!(invoked.load(Ordering::SeqCst));
}

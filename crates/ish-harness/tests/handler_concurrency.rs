//! Handlers of a call: a blocking call serves one at a time (Rust decides), an asynchronous call is not bounded by Rust,
//! and an asynchronous handler is refused before it is invoked when the call is blocking.

use ish_harness::*;
use serde_json::{json, Value as Json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn graph(
    client: &IshClient,
    handler: &str,
    items: usize,
) -> (DurableWorkflow, WorkflowGraphRunRequest) {
    let store = client
        .persistence_create(serde_json::from_value(json!({"mode": "Memory"})).unwrap())
        .unwrap();
    let workflow = DurableWorkflow::borrow(
        client,
        store.handle.unwrap(),
        DurableWorkflowOptions::default(),
    );
    let node = if items == 0 {
        json!({"id": "node", "kind": "step", "handler": handler})
    } else {
        json!({"id": "node", "kind": "map_fan_out", "handler": handler, "items_path": "items", "output_key": "mapped", "max_concurrency": items})
    };
    let request = json!({"workflow_id": "w", "initial_state": {"items": (0..items).collect::<Vec<_>>()},
                         "graph": {"entry": "node", "max_steps": 5, "nodes": [node], "edges": {"node": ["END"]}}});
    (workflow, serde_json::from_value(request).unwrap())
}

fn counting(running: Arc<AtomicUsize>, peak: Arc<AtomicUsize>) -> ToolHandler {
    ToolHandler::blocking(move |_name, _args, _cancel| {
        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        running.fetch_sub(1, Ordering::SeqCst);
        Ok(json!({"ok": 1}))
    })
}

#[test]
fn a_blocking_call_never_overlaps_its_handlers_and_the_async_form_does() {
    let client = IshClient::open(ClientOptions::default()).unwrap();
    for asynchronous in [false, true] {
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (workflow, request) = graph(&client, "probe", 4);
        let handlers = BTreeMap::from([("probe".to_string(), counting(running, peak.clone()))]);
        if asynchronous {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime
                .block_on(workflow.run_graph_async(request, handlers, None, None))
                .unwrap();
            assert!(
                peak.load(Ordering::SeqCst) > 1,
                "the async form overlaps its handlers"
            );
        } else {
            workflow.run_graph(request, handlers, None, None).unwrap();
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
    let client = IshClient::open(ClientOptions::default()).unwrap();
    let invoked = Arc::new(AtomicBool::new(false));
    let seen = invoked.clone();
    let later = ToolHandler::asynchronous(move |_name, _args, _cancel| {
        seen.store(true, Ordering::SeqCst);
        async { Ok::<Json, Error>(json!({"ok": 1})) }
    });
    let (workflow, request) = graph(&client, "later", 0);
    let error = workflow
        .run_graph(
            request,
            BTreeMap::from([("later".to_string(), later.clone())]),
            None,
            None,
        )
        .expect_err("a blocking call refuses an asynchronous handler");
    assert_eq!(error.code(), Some("async_handler_in_sync_call"));
    assert!(
        !invoked.load(Ordering::SeqCst),
        "the handler was never invoked"
    );

    // The async form runs it.
    let (workflow, request) = graph(&client, "later", 0);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(workflow.run_graph_async(
            request,
            BTreeMap::from([("later".to_string(), later)]),
            None,
            None,
        ))
        .unwrap();
    assert!(invoked.load(Ordering::SeqCst));
}

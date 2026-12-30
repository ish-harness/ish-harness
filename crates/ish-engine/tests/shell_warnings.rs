//! Warnings raised by a `bash` call reach the run: as `warning` events and in the result.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[path = "../../ish-models/tests/common/mod.rs"]
mod common;

use common::{chat_chunks, model, with_clock, FakeClock, Reply, StubServer};
use ish_caps::jobs::{JobsConfig, SupervisorLauncher};
use ish_caps::{LocalSandbox, ToolSelection};
use ish_data_plane::barrier::ArtifactBarrierConfig;
use ish_engine::{CoreRunner, RunnerConfig};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn bash_call(id: &str, command: &str) -> Reply {
    chat_chunks(
        vec![json!({"tool_calls":[{"index":0,"id":id,"function":{
            "name":"bash","arguments":json!({"command":command}).to_string()}}]})],
        "tool_calls",
        Some(json!({"prompt_tokens": 10, "completion_tokens": 3})),
    )
}

fn done() -> Reply {
    chat_chunks(
        vec![json!({"content": "done"})],
        "stop",
        Some(json!({"prompt_tokens": 10, "completion_tokens": 3})),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unavailable_supervisor_is_reported_once_per_run_as_event_and_in_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.supervisor_override = None;
    // A cache folder that cannot be created and no memory file: the supervisor cannot start.
    cfg.cache_dir = Some(PathBuf::from("/dev/null/x"));
    cfg.test_hooks.no_memfd = true;
    let sandbox = LocalSandbox::new(dir.path().to_str().unwrap())
        .with_shell_launcher(Arc::new(SupervisorLauncher::new(cfg)));
    let tools = sandbox.coding_tools(&ToolSelection::default()).tools;

    let server = StubServer::start(vec![
        bash_call("c1", "echo one"),
        bash_call("c2", "echo two"),
        done(),
    ])
    .await;
    let provider = with_clock(
        model("openai_chat", "gpt-test", &server),
        &FakeClock::new(0.0),
    );
    let runner = CoreRunner::with_config(
        Arc::new(provider),
        tools,
        20,
        ArtifactBarrierConfig::default(),
        RunnerConfig::default(),
    );
    let mut events: Vec<(String, Value)> = Vec::new();
    let result = {
        let mut on_event =
            |event: ish_data_plane::types::StreamEvent| events.push((event.event_type, event.data));
        runner
            .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap()
    };
    assert_eq!(result.content, "done");

    let emitted: Vec<&Value> = events
        .iter()
        .filter(|(kind, data)| kind == "warning" && data["code"] == "supervisor_fallback")
        .map(|(_, data)| data)
        .collect();
    assert_eq!(emitted.len(), 1, "once per run: {events:?}");
    assert!(
        emitted[0]["message"]
            .as_str()
            .unwrap()
            .contains("could not write the supervisor to the cache folder"),
        "{}",
        emitted[0]
    );
    let in_result: Vec<_> = result
        .warnings
        .iter()
        .filter(|w| w.code == "supervisor_fallback")
        .collect();
    assert_eq!(in_result.len(), 1, "{:?}", result.warnings);
    assert!(
        !in_result[0].message.starts_with("supervisor_fallback"),
        "code and message stay separate: {}",
        in_result[0].message
    );
}

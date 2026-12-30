#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_code::agent::{create_coding_agent, CodingAgentOptions};
use ish_data_plane::types::{ModelResponse, ToolCall};
use ish_models::{MockModel, ModelBackend};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn coding_agent_reads_workspace_and_respects_readonly_mode() {
    let workspace = std::env::temp_dir().join(format!("ish-code-test-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("notes.txt"), "fixture").unwrap();
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(Vec::new()));
    let agent = create_coding_agent(
        model,
        &workspace,
        CodingAgentOptions {
            mode: "readonly".into(),
            ..CodingAgentOptions::default()
        },
    )
    .unwrap();
    let tools = agent.runner().tools.keys();
    let mut names: Vec<_> = tools.map(String::as_str).collect();
    names.sort();
    assert_eq!(names, ["glob", "grep", "read"]);
    let _ = std::fs::remove_dir_all(workspace);
}

/// Read-only mode mounts no tool group whatever is asked, and the run says which it left out.
#[tokio::test]
async fn readonly_mode_refuses_the_tool_groups_and_the_run_names_them() {
    let workspace = std::env::temp_dir().join(format!("ish-code-ro-{}", std::process::id()));
    std::fs::create_dir_all(workspace.join("skills")).unwrap();
    let reply = ModelResponse {
        content: Some("done".into()),
        tool_calls: vec![],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let agent = create_coding_agent(
        Arc::new(MockModel::new(vec![reply])),
        &workspace,
        CodingAgentOptions {
            mode: "readonly".into(),
            planner: true,
            subagents: true,
            skills: true,
            context_tools: true,
            ..CodingAgentOptions::default()
        },
    )
    .unwrap();
    let mut names: Vec<_> = agent.runner().tools.keys().cloned().collect();
    names.sort();
    assert_eq!(names, ["glob", "grep", "read"]);
    assert!(agent.plan.is_none());
    let result = agent.run("look").await.unwrap();
    let told: Vec<_> = result
        .warnings
        .iter()
        .filter(|w| w.code == "tool_not_mounted")
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(told.len(), 4, "{told:?}");
    for group in ["planner", "subagents", "skills", "context"] {
        assert!(told.iter().any(|m| m.contains(&format!("'{group}'"))));
    }
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn coding_agent_modes_mount_expected_workspace_tools() {
    let workspace = std::env::temp_dir().join(format!("ish-code-modes-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(Vec::new()));
    for mode in ["ask", "auto"] {
        let agent = create_coding_agent(
            Arc::clone(&model),
            &workspace,
            CodingAgentOptions {
                mode: mode.into(),
                ..CodingAgentOptions::default()
            },
        )
        .unwrap();
        let names: Vec<_> = agent.runner().tools.keys().map(String::as_str).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(sorted, ["bash", "edit", "read", "write"]);
    }
    let _ = std::fs::remove_dir_all(workspace);
}

#[tokio::test]
async fn coding_agent_reads_then_edits_a_workspace_file() {
    let workspace = std::env::temp_dir().join(format!("ish-code-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("sample.txt"), "answer=42").unwrap();
    let response = |content: Option<&str>, tool_calls: Vec<ToolCall>| ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 10,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 15,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(vec![
        response(
            None,
            vec![ToolCall {
                id: "read-1".into(),
                name: "read".into(),
                arguments: json!({"path":"sample.txt"}),
            }],
        ),
        response(
            None,
            vec![ToolCall {
                id: "edit-1".into(),
                name: "edit".into(),
                arguments: json!({"path":"sample.txt","edits":[{"old_string":"42","new_string":"43"}]}),
            }],
        ),
        response(Some("The sample said answer=42 and now says 43."), vec![]),
    ]));
    let agent = create_coding_agent(
        model,
        &workspace,
        CodingAgentOptions {
            ..CodingAgentOptions::default()
        },
    )
    .unwrap();

    let result = agent
        .run("Read the sample and change 42 to 43.")
        .await
        .unwrap();
    assert_eq!(result.content, "The sample said answer=42 and now says 43.");
    assert_eq!(
        std::fs::read_to_string(workspace.join("sample.txt")).unwrap(),
        "answer=43"
    );
    assert_eq!(result.tool_calls_count, 2);
    assert!(result
        .history
        .iter()
        .any(|message| { message.role == "tool" && message.text().contains("answer=42") }));
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn old_defaults_are_gone_and_extras_are_opt_in() {
    let defaults = CodingAgentOptions::default();
    assert_eq!(defaults.max_turns, None);
    assert!(
        !defaults.planner && !defaults.subagents && !defaults.skills && !defaults.context_tools
    );
    let workspace = std::env::temp_dir().join(format!("ish-code-optin-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(Vec::new()));
    let tool_names = |options: CodingAgentOptions| {
        let agent = create_coding_agent(Arc::clone(&model), &workspace, options).unwrap();
        let mut names: Vec<String> = agent.runner().tools.keys().cloned().collect();
        names.sort();
        names
    };
    assert_eq!(
        tool_names(CodingAgentOptions::default()),
        ["bash", "edit", "read", "write"]
    );
    let planner = tool_names(CodingAgentOptions {
        planner: true,
        ..CodingAgentOptions::default()
    });
    assert!(planner.iter().any(|n| n == "update_plan"));
    let context = tool_names(CodingAgentOptions {
        context_tools: true,
        ..CodingAgentOptions::default()
    });
    assert!(context.len() > 4);
    let _ = std::fs::remove_dir_all(workspace);
}

/// A `tool_end` event says `"failed": true` exactly when the tool returned an error, whatever
/// the result's text says: for calls run together (two reads in one reply, the read-only batch)
/// and for a call run on its own.
#[tokio::test]
async fn a_tool_end_event_says_whether_the_tool_failed() {
    let workspace = std::env::temp_dir().join(format!(
        "ish-code-failed-flag-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&workspace).unwrap();
    // A successful read whose text starts with the word a failure would.
    std::fs::write(
        workspace.join("log.txt"),
        "error: this is only a log line\n",
    )
    .unwrap();
    let response = |content: Option<&str>, tool_calls: Vec<ToolCall>| ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 10,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 15,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let call = |id: &str, name: &str, arguments: serde_json::Value| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    };
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(vec![
        response(
            None,
            vec![
                call("read-ok", "read", json!({"path": "log.txt"})),
                call("read-missing", "read", json!({"path": "missing.txt"})),
            ],
        ),
        response(
            None,
            vec![call(
                "edit-missing",
                "edit",
                json!({"path": "missing.txt", "edits": [{"old_string": "a", "new_string": "b"}]}),
            )],
        ),
        response(
            None,
            vec![call(
                "write-ok",
                "write",
                json!({"path": "made.txt", "content": "Error: not a failure either\n"}),
            )],
        ),
        response(Some("done"), vec![]),
    ]));
    let agent = create_coding_agent(model, &workspace, CodingAgentOptions::default()).unwrap();
    let mut ends = Vec::new();
    let mut on_event = |event: ish_data_plane::types::StreamEvent| {
        if event.event_type == "tool_end" {
            ends.push(event.data);
        }
    };
    agent
        .runner()
        .run_with_history_streaming_cancellable(
            "failed-flag".into(),
            Some(agent.system_prompt().to_string()),
            "go".into(),
            None,
            &mut on_event,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&workspace);
    let failed: Vec<(String, Option<bool>)> = ends
        .iter()
        .map(|data| {
            (
                data["id"].as_str().unwrap().to_string(),
                data.get("failed").and_then(serde_json::Value::as_bool),
            )
        })
        .collect();
    let mut sorted = failed.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            ("edit-missing".to_string(), Some(true)),
            ("read-missing".to_string(), Some(true)),
            ("read-ok".to_string(), None),
            ("write-ok".to_string(), None),
        ],
        "{ends:?}"
    );
    let text = |id: &str| {
        ends.iter()
            .find(|data| data["id"] == id)
            .and_then(|data| data["result"].as_str())
            .unwrap()
            .to_string()
    };
    assert!(text("read-ok").contains("error: this is only a log line"));
}

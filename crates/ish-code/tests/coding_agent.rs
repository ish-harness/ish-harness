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

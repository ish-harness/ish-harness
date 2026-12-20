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
            planner: false,
            subagents: false,
            ..CodingAgentOptions::default()
        },
    )
    .unwrap();
    let tools = agent.runner().tools.keys();
    assert!(tools.clone().any(|tool| tool.as_str() == "read_file"));
    assert!(tools.clone().any(|tool| tool.as_str() == "eval_code"));
    assert!(!tools.clone().any(|tool| tool.as_str() == "write_file"));
    assert!(!tools.clone().any(|tool| tool.as_str() == "update_plan"));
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
                planner: false,
                subagents: false,
                ..CodingAgentOptions::default()
            },
        )
        .unwrap();
        let names: Vec<_> = agent.runner().tools.keys().map(String::as_str).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"write_file"));
        assert!(names.contains(&"execute"));
    }
    let _ = std::fs::remove_dir_all(workspace);
}

#[tokio::test]
async fn coding_agent_runs_workspace_read_and_eval_code_turns() {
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
                name: "read_file".into(),
                arguments: json!({"path":"sample.txt"}),
            }],
        ),
        response(
            None,
            vec![ToolCall {
                id: "eval-1".into(),
                name: "eval_code".into(),
                arguments: json!({"code":"6 * 7"}),
            }],
        ),
        response(Some("The sample is answer=42 and 6 times 7 is 42."), vec![]),
    ]));
    let agent = create_coding_agent(
        model,
        &workspace,
        CodingAgentOptions {
            mode: "readonly".into(),
            planner: false,
            subagents: false,
            ..CodingAgentOptions::default()
        },
    )
    .unwrap();

    let result = agent
        .run("Read the sample and calculate 6 times 7.")
        .await
        .unwrap();
    assert_eq!(
        result.content,
        "The sample is answer=42 and 6 times 7 is 42."
    );
    assert_eq!(result.tool_calls_count, 2);
    assert!(result.history.iter().any(|message| {
        message.role == "tool"
            && message
                .content
                .as_deref()
                .is_some_and(|content| content.contains("answer=42"))
    }));
    assert!(result.history.iter().any(|message| message.role == "tool"
        && message
            .content
            .as_deref()
            .is_some_and(|content| content.contains("42"))));
    let _ = std::fs::remove_dir_all(workspace);
}

use crate::ffi::ish_invoke_json;
use serde_json::{json, Value};

fn invoke(op: &str, payload: Value) -> Value {
    let answer: Value = serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    answer["data"].clone()
}

fn resolve(agent: Value) -> Value {
    invoke("agent.configuration", json!({ "agent": agent }))
}

/// Every default of an agent that sets only its model: the golden the SDKs' cases compare with.
#[test]
fn an_agent_that_sets_only_its_model_resolves_to_the_defaults() {
    let mut found = resolve(json!({"model": "openai_chat:some-unlisted-model"}));
    // The endpoint follows the environment.
    assert!(found["models"][0]["base_url"].is_string());
    found["models"][0]
        .as_object_mut()
        .unwrap()
        .remove("base_url");
    let model = json!({
        "provider": "openai_chat",
        "name": "some-unlisted-model",
        "temperature": null,
        "reasoning_effort": null,
        "reasoning_display": "summarized",
        "preserve_thinking": false,
        "parallel_tool_calls": true,
        "store": false,
        "anthropic_prompt_caching": false,
        "context_window_tokens": null,
        "max_output_tokens": null,
        "image_limits": {
            "enabled": false, "max_edge_px": 2048, "max_bytes": 5242880,
            "max_images_per_request": null,
            "accepted_formats": found["models"][0]["image_limits"]["accepted_formats"],
        },
        "retries": {
            "attempts": 5, "backoff_base": 1.0, "backoff_max": 60.0, "jitter_fraction": 0.25,
        },
        "timeouts": {"connect": 30.0, "headers": 300.0, "idle": 1800.0, "total": null},
        "sse_max_line_bytes": 16777216,
    });
    assert_eq!(
        found,
        json!({
            "name": "agent",
            "preset": "generic",
            "system_prompt": "You are a helpful AI assistant.",
            "tools": [],
            "read_only": false,
            "isolated": false,
            "shell": null,
            "output_cap": {
                "inline_max_chars": 12000, "head_chars": 4000, "tail_chars": 8000,
                "read_max_lines": 2000, "read_max_bytes": 51200,
            },
            "max_tool_result_chars": 12000,
            "max_turns": 20,
            "max_depth": 3,
            "compaction": true,
            "compaction_ceiling": null,
            "context_window_tokens": null,
            "context_max_output_tokens": null,
            "kept_images": 10,
            "finish_gate": false,
            "enable_circuit_breaker": true,
            "circuit_breaker_threshold": 3,
            "max_cost_usd": null,
            "max_total_tokens": null,
            "on_budget_exceeded": "summarize_and_exit",
            "max_unfolded_calls": 32,
            "structured_output_retries": 1,
            "models": [model],
        })
    );
}

#[test]
fn what_the_caller_sets_replaces_the_default() {
    let found = resolve(json!({
        "model_config": {
            "name": "claude-x", "provider": "anthropic", "retry_attempts": 2, "connect_timeout": 3.5,
            "headers_timeout": 40, "idle_timeout": 50, "timeout": 60, "retry_backoff_max": 7,
        },
        "max_turns": 1000,
        "compaction": false,
    }));
    let model = &found["models"][0];
    assert_eq!(model["retries"]["attempts"], 2);
    assert_eq!(model["retries"]["backoff_max"], 7.0);
    assert_eq!(
        model["timeouts"],
        json!({"connect": 3.5, "headers": 40.0, "idle": 50.0, "total": 60.0})
    );
    assert_eq!(model["anthropic_prompt_caching"], true);
    // Anthropic takes no request without a limit.
    assert_eq!(model["max_output_tokens"], 8192);
    // As a run takes it.
    assert_eq!(found["max_turns"], 1000);
    assert_eq!(found["compaction"], false);
}

#[test]
fn the_sandbox_and_the_preset_show_in_the_tools_and_the_shell() {
    let dir = std::env::temp_dir().join(format!("ish-configuration-{}", uuid::Uuid::new_v4()));
    let open = |extra: Value| {
        let mut request = json!({"root_dir": dir});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        invoke("sandbox.create", request)["handle"].clone()
    };
    let agent = |sandbox: &Value, preset: Value| {
        let tools = invoke("sandbox.tools", json!({"handle": sandbox}))["tools"].clone();
        resolve(json!({"model": "openai_chat:m", "preset": preset, "tools": tools}))
    };
    let isolated = open(json!({"isolated": true}));
    let found = agent(&isolated, json!("coding"));
    assert_eq!(found["preset"], "coding");
    assert_eq!(found["max_turns"], Value::Null);
    assert_eq!(found["isolated"], true);
    assert_eq!(found["shell"]["environment"], "inherit_minus_credentials");
    assert_eq!(found["shell"]["default_timeout_seconds"], 300.0);
    assert!(found["tools"].as_array().unwrap().contains(&json!("bash")));

    let read_only = open(json!({"read_only": true}));
    let found = agent(&read_only, Value::Null);
    assert_eq!(found["read_only"], true);
    assert_eq!(found["shell"], Value::Null);
    assert_eq!(found["tools"], json!(["read", "grep", "glob"]));
    for handle in [isolated, read_only] {
        invoke("handle.close", json!({"handle": handle}));
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A run without a model uses the default model, and so does its configuration.
#[test]
fn an_agent_without_a_model_shows_the_default_model() {
    let found = resolve(json!({}));
    let models = found["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["name"], "gpt-4o-mini");
    assert_eq!(models[0]["provider"], "openai_chat");
    // The setting of the definition, not only its default.
    assert_eq!(
        resolve(json!({"max_tool_result_chars": 0}))["max_tool_result_chars"],
        0
    );
}

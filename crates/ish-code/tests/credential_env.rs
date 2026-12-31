//! The model key never reaches the shell, whatever the variable holding it is called.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_code::agent::create_coding_agent;
use ish_code::cli::{agent_options, parse_options_from};
use ish_code::config::RunSettings;
use ish_data_plane::types::{ModelResponse, ToolCall};
use ish_models::{MockModel, ModelBackend};
use serde_json::json;
use std::sync::Arc;

const KEY_VAR: &str = "ISH_TEST_CUSTOM_KEY_NAME";
const COPY_VAR: &str = "ISH_TEST_COPY_OF_THE_KEY";
const OTHER_VAR: &str = "ISH_TEST_UNRELATED_VALUE";
const KEY: &str = "fake-key-value-for-the-shell-test";

fn reply(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

/// Removes a test's folder when the test ends, also when it panics.
struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn shell_env_through_the_cli_path(isolated: bool, key_var: &str, key: &str) -> String {
    // A folder of its own for each call; its name must not hold the variable names the
    // tests look for in the shell's environment (it is the shell's PWD).
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let workspace = std::env::temp_dir().join(format!(
        "ish-code-credenv-{}-{call}-{isolated}",
        std::process::id()
    ));
    std::fs::create_dir_all(&workspace).unwrap();
    let _workspace = RemoveOnDrop(workspace.clone());
    let args = ["run", "go", "--api-key-env", key_var]
        .into_iter()
        .map(String::from);
    let options = parse_options_from(args).unwrap();
    let env = |name: &str| std::env::var(name).ok();
    let settings = RunSettings::resolve(&options.flags, &env, std::path::Path::new("/"), true)
        .expect("the key variable is set");
    assert_eq!(settings.api_key, key);
    let mut agent_options = agent_options(&options, &settings);
    agent_options.isolated = isolated;
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(vec![
        reply(
            None,
            vec![ToolCall {
                id: "b1".into(),
                name: "bash".into(),
                arguments: json!({"command": "env"}),
            }],
        ),
        reply(Some("done"), vec![]),
    ]));
    let agent = create_coding_agent(model, &workspace, agent_options).unwrap();
    let result = agent.run("show the environment").await.unwrap();
    result
        .history
        .iter()
        .filter(|message| message.role == "tool")
        .map(|message| message.text())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The names of the variables the shell saw, for a failure message. Values stay out: a failing
/// run would otherwise print whatever this machine's environment holds into a log.
fn names(seen: &str) -> String {
    seen.lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn the_custom_key_variable_and_its_copies_stay_out_of_the_shell() {
    std::env::set_var(KEY_VAR, KEY);
    std::env::set_var(COPY_VAR, KEY);
    std::env::set_var(OTHER_VAR, "an-unrelated-value");
    for isolated in [true, false] {
        let seen = shell_env_through_the_cli_path(isolated, KEY_VAR, KEY).await;
        assert!(seen.contains("PATH="), "the shell ran: {}", names(&seen));
        assert!(
            !seen.contains(KEY),
            "isolated={isolated}: the key leaked; variables: {}",
            names(&seen)
        );
        assert!(
            !seen.contains(KEY_VAR),
            "isolated={isolated}: {}",
            names(&seen)
        );
        assert!(
            !seen.contains(COPY_VAR),
            "isolated={isolated}: {}",
            names(&seen)
        );
        // Control: other variables are still passed on when isolated.
        assert_eq!(seen.contains(OTHER_VAR), isolated, "isolated={isolated}");
    }
}

const PLACEHOLDER_VAR: &str = "ISH_TEST_PLACEHOLDER_KEY_NAME";
const SAME_TEXT_VAR: &str = "ISH_TEST_SAME_SHORT_TEXT";
const PLACEHOLDER: &str = "ollama";

/// A placeholder key for a local server (`--api-key-env LOCAL_KEY` with `LOCAL_KEY=ollama`) is
/// removed itself, but removes no other variable that happens to hold the same short text.
#[tokio::test]
async fn a_placeholder_key_removes_no_other_variable() {
    std::env::set_var(PLACEHOLDER_VAR, PLACEHOLDER);
    std::env::set_var(SAME_TEXT_VAR, PLACEHOLDER);
    let seen = shell_env_through_the_cli_path(true, PLACEHOLDER_VAR, PLACEHOLDER).await;
    assert!(seen.contains("PATH="), "the shell ran: {}", names(&seen));
    assert!(!seen.contains(PLACEHOLDER_VAR), "{}", names(&seen));
    assert!(
        seen.contains(&format!("{SAME_TEXT_VAR}={PLACEHOLDER}")),
        "an unrelated variable was removed; variables: {}",
        names(&seen)
    );
}

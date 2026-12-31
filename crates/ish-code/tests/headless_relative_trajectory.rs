//! A trajectory named without a folder (`--trajectory t.json`) keeps the run's stored tool
//! outputs beside it, in the current folder. Its own test binary: it changes the current folder.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_code::cli::parse_options_from;
use ish_code::headless::run_with_model;
use ish_data_plane::types::{ModelResponse, ToolCall};
use ish_models::{MockModel, ModelBackend};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

const KEY_VAR: &str = "ISH_TEST_RELATIVE_TRAJECTORY_KEY";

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
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_trajectory_with_no_folder_keeps_the_outputs_in_the_current_folder() {
    let base = RemoveOnDrop(std::env::temp_dir().join(format!(
        "ish-code-relative-trajectory-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    let (workspace, logs) = (base.0.join("workspace"), base.0.join("logs"));
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let original = std::env::current_dir().unwrap();
    std::env::set_current_dir(&logs).unwrap();
    // Back to the first folder at the end, so the scratch folder can be removed (Windows refuses
    // to remove the current folder).
    struct Back(PathBuf);
    impl Drop for Back {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _back = Back(original);
    let options = parse_options_from(
        [
            "run",
            "go",
            "--api-key-env",
            KEY_VAR,
            "--workspace",
            &workspace.to_string_lossy(),
            "--trajectory",
            "t.json",
        ]
        .into_iter()
        .map(str::to_owned),
    )
    .unwrap();
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(vec![
        reply(
            None,
            vec![ToolCall {
                id: "b1".into(),
                name: "bash".into(),
                arguments: json!({"command": "seq 1 5000"}),
            }],
        ),
        reply(Some("done"), vec![]),
    ]));
    let env = |name: &str| (name == KEY_VAR).then(|| "fake-key".to_string());
    assert_eq!(run_with_model(options, Some(model), &env).await, 0);

    let trajectory = logs.join("t.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&trajectory).unwrap()).unwrap();
    let path = doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|step| {
            step.pointer("/extra/raw_output_path")
                .and_then(Value::as_str)
        })
        .map(PathBuf::from)
        .expect("no stored output named in the trajectory");
    let folder = logs
        .join(format!("t.json{}", ish_code::headless::KEPT_OUTPUT_SUFFIX))
        .canonicalize()
        .expect("no output folder beside the trajectory");
    let path = path.canonicalize().expect("the stored output is gone");
    assert!(
        path.starts_with(&folder),
        "{} is not in {}",
        path.display(),
        folder.display()
    );
    let stored = std::fs::read_to_string(&path).expect("the stored output is gone");
    assert!(stored.ends_with("\n4999\n5000\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), mode(&trajectory));
    }
}

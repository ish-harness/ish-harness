//! What a headless run reports when it does not finish normally (interrupted, failed), the ids
//! it writes, and what it leaves behind: run in this process with a scripted model, so it runs
//! the same on every platform and needs no signal.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use ish_code::cli::parse_options_from;
use ish_code::headless::{run_with_model, run_with_model_interruptible};
use ish_data_plane::types::{ChatMessage, ModelResponse, ToolCall};
use ish_models::ModelBackend;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const KEY_VAR: &str = "ISH_TEST_HEADLESS_OUTCOME_KEY";

fn env(name: &str) -> Option<String> {
    (name == KEY_VAR).then(|| "fake-key-for-the-outcome-test".into())
}

fn reply(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 100,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 10,
        reasoning_tokens: 0,
        total_tokens: 110,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

fn echo(id: &str) -> ModelResponse {
    reply(
        Some("working"),
        vec![ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: json!({"command": "echo hi"}),
        }],
    )
}

/// What the model does at each call, in order; past the end it answers "done".
enum Step {
    Reply(ModelResponse),
    Fail(&'static str),
    /// Cancels the token (the test's interrupt) and never answers.
    InterruptAndHang(CancellationToken),
    /// Runs the closure, then replies.
    Then(Box<dyn Fn() + Send + Sync>, ModelResponse),
}

struct Scripted {
    steps: Mutex<Vec<Step>>,
    calls: AtomicUsize,
    /// How many of the calls asked for the summary of a compaction.
    summary_calls: AtomicUsize,
}

impl Scripted {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
            calls: AtomicUsize::new(0),
            summary_calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ModelBackend for Scripted {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let asked = "Reply with the summary only.";
        if history.iter().any(|message| message.text().contains(asked)) {
            self.summary_calls.fetch_add(1, Ordering::SeqCst);
        }
        let step = {
            let mut steps = self.steps.lock().unwrap();
            (!steps.is_empty()).then(|| steps.remove(0))
        };
        match step {
            None => Ok(reply(Some("done"), vec![])),
            Some(Step::Reply(reply)) => Ok(reply),
            Some(Step::Fail(message)) => Err(message.into()),
            Some(Step::InterruptAndHang(token)) => {
                token.cancel();
                std::future::pending().await
            }
            Some(Step::Then(action, reply)) => {
                action();
                Ok(reply)
            }
        }
    }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> RemoveOnDrop {
    let base = RemoveOnDrop(std::env::temp_dir().join(format!(
        "ish-code-outcome-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    std::fs::create_dir_all(base.0.join("workspace")).unwrap();
    base
}

fn options(base: &Path, extra: &[&str]) -> ish_code::cli::Options {
    let mut args: Vec<String> = [
        "run",
        "go",
        "--api-key-env",
        KEY_VAR,
        "--workspace",
        &base.join("workspace").to_string_lossy(),
        "--log-dir",
        &base.join("logs").to_string_lossy(),
        "--trajectory",
        &base.join("trajectory.json").to_string_lossy(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(extra.iter().map(|s| s.to_string()));
    parse_options_from(args.into_iter()).unwrap()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

async fn bounded(run: impl std::future::Future<Output = i32>) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(120), run)
        .await
        .expect("the run did not end")
}

#[tokio::test]
async fn an_interrupted_run_reports_what_it_used_until_then() {
    let base = scratch("interrupted");
    let interrupt = CancellationToken::new();
    let model = Scripted::new(vec![
        Step::Reply(echo("c1")),
        Step::Reply(echo("c2")),
        Step::InterruptAndHang(interrupt.clone()),
    ]);
    let exit = bounded(run_with_model_interruptible(
        options(&base.0, &[]),
        Some(model),
        &env,
        interrupt,
    ))
    .await;
    assert_eq!(exit, 130);
    let result = read_json(&base.0.join("logs/result.json"));
    assert_eq!(result["error"]["code"], "interrupted", "{result}");
    assert_eq!(result["exit_status"], 130);
    assert_eq!(result["turns"], 2, "{result}");
    assert_eq!(result["tool_calls"], 2, "{result}");
    assert_eq!(result["usage"]["prompt_tokens"], 200, "{result}");
    assert_eq!(result["usage"]["completion_tokens"], 20, "{result}");
    let doc = read_json(&base.0.join("trajectory.json"));
    assert_eq!(doc["final_metrics"]["total_prompt_tokens"], 200, "{doc}");
    assert_eq!(
        doc["final_metrics"]["extra"]["error"]["code"],
        "interrupted"
    );
}

#[tokio::test]
async fn a_failed_run_reports_what_it_used_before_the_failure() {
    let base = scratch("failed");
    let model = Scripted::new(vec![
        Step::Reply(echo("c1")),
        Step::Fail("Model API error (400): refused"),
    ]);
    let exit = bounded(run_with_model(options(&base.0, &[]), Some(model), &env)).await;
    assert_eq!(exit, 3);
    let result = read_json(&base.0.join("logs/result.json"));
    assert_eq!(result["error"]["code"], "provider_error", "{result}");
    assert_eq!(result["turns"], 1, "{result}");
    assert_eq!(result["tool_calls"], 1, "{result}");
    assert_eq!(result["usage"]["prompt_tokens"], 100, "{result}");
    assert_eq!(result["usage"]["cost_estimate_complete"], false);
    let doc = read_json(&base.0.join("trajectory.json"));
    assert_eq!(doc["final_metrics"]["total_prompt_tokens"], 100, "{doc}");
}

/// The summary call of a compaction fails as any model call does.
#[tokio::test]
async fn a_failed_summary_call_is_a_provider_error() {
    let base = scratch("summary");
    let long = |id: &str, counted| {
        let mut long = echo(id);
        long.tool_calls[0].arguments = json!({"command": "seq 1 4000"});
        // What the provider counted for the request: near the window, the next one is compacted.
        long.prompt_tokens = counted;
        long
    };
    let model = Scripted::new(vec![
        Step::Reply(long("c1", 100)),
        Step::Reply(long("c2", 4000)),
        Step::Reply(long("c3", 30_000)),
        Step::Fail("Model API error (400): refused"),
        Step::Fail("Model API error (400): refused"),
    ]);
    let exit = bounded(run_with_model(
        options(&base.0, &["--context-window", "32768"]),
        Some(model.clone()),
        &env,
    ))
    .await;
    assert!(model.summary_calls.load(Ordering::SeqCst) > 0);
    let result = read_json(&base.0.join("logs/result.json"));
    assert_eq!(result["error"]["code"], "provider_error", "{result}");
    assert_eq!(exit, 3);
}

#[tokio::test]
async fn two_runs_in_one_process_get_their_own_session_ids() {
    let base = scratch("ids");
    let mut ids = Vec::new();
    for name in ["a.json", "b.json"] {
        let trajectory = base.0.join(name);
        let model = Scripted::new(vec![]);
        let exit = bounded(run_with_model(
            options(&base.0, &["--trajectory", &trajectory.to_string_lossy()]),
            Some(model),
            &env,
        ))
        .await;
        assert_eq!(exit, 0);
        ids.push(read_json(&trajectory)["session_id"].clone());
    }
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn a_run_given_no_config_folder_leaves_none_behind() {
    let base = scratch("config");
    // The run's fresh config folder is named from the run's key, as its session id is, and the
    // trajectory holds the session id from before the first model call.
    let trajectory = base.0.join("trajectory.json");
    let folder_of = move || {
        let session = read_json(&trajectory)["session_id"]
            .as_str()
            .expect("the trajectory names its session")
            .to_string();
        let key = session
            .strip_prefix("ish-")
            .expect("ish-<run key>")
            .to_string();
        std::env::temp_dir().join(format!("ish-config-{key}"))
    };
    let during = Arc::new(Mutex::new(None::<(PathBuf, bool)>));
    let seen = Arc::clone(&during);
    let look = folder_of.clone();
    let model = Scripted::new(vec![Step::Then(
        Box::new(move || {
            let folder = look();
            let there = folder.is_dir();
            *seen.lock().unwrap() = Some((folder, there));
        }),
        reply(Some("done"), vec![]),
    )]);
    let exit = bounded(run_with_model(options(&base.0, &[]), Some(model), &env)).await;
    assert_eq!(exit, 0);
    let (folder, there) = during
        .lock()
        .unwrap()
        .clone()
        .expect("the model was called");
    // This run's own folder: it was there while the run was going, and it is gone now.
    assert_eq!(folder, folder_of());
    assert!(
        there,
        "{} was not the run's config folder",
        folder.display()
    );
    assert!(!folder.exists(), "{} is still there", folder.display());
}

/// What could not be set up before the run is a configuration error whatever its message says: here the
/// workspace path holds the words another kind of failure is known by.
#[tokio::test]
async fn a_workspace_that_cannot_be_used_is_a_configuration_error_whatever_its_name() {
    let base = scratch("workspace-name");
    let not_a_folder = base.0.join("context_overflow");
    std::fs::write(&not_a_folder, b"a file").unwrap();
    let model = Scripted::new(vec![]);
    let exit = bounded(run_with_model(
        options(&base.0, &["--workspace", &not_a_folder.to_string_lossy()]),
        Some(model.clone()),
        &env,
    ))
    .await;
    let result = read_json(&base.0.join("logs/result.json"));
    assert_eq!(result["error"]["code"], "configuration_error", "{result}");
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("context_overflow"),
        "{result}"
    );
    assert_eq!(exit, 2);
    assert_eq!(result["exit_status"], 2);
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
}

/// A run that fails before it starts reports every field a run's result has, and what the set-up
/// warned about.
#[tokio::test]
async fn a_run_that_fails_before_it_starts_reports_the_whole_result() {
    let base = scratch("before-start");
    let not_a_folder = base.0.join("workspace-file");
    std::fs::write(&not_a_folder, b"a file").unwrap();
    // The folder for the stored tool outputs cannot be made either: a warning.
    std::fs::create_dir_all(base.0.join("logs")).unwrap();
    std::fs::write(base.0.join("logs/tool-output"), b"a file").unwrap();
    let exit = bounded(run_with_model(
        options(&base.0, &["--workspace", &not_a_folder.to_string_lossy()]),
        Some(Scripted::new(vec![])),
        &env,
    ))
    .await;
    assert_eq!(exit, 2);
    let result = read_json(&base.0.join("logs/result.json"));
    for field in [
        "answer",
        "stop_reason",
        "turns",
        "usage",
        "tool_calls",
        "background_jobs",
        "warnings",
        "duration_ms",
        "error",
        "exit_status",
        "version",
    ] {
        assert!(result.get(field).is_some(), "{field}: {result}");
    }
    for field in ["cost_is_estimate", "cost_estimate_complete"] {
        assert!(result["usage"].get(field).is_some(), "{field}: {result}");
    }
    assert!(
        result["warnings"][0]
            .as_str()
            .is_some_and(|warning| warning.contains("tool-output")),
        "{result}"
    );
}

#[tokio::test]
async fn a_trajectory_that_cannot_be_written_is_a_warning_of_the_result() {
    let base = scratch("unwritable");
    let folder = base.0.join("traj");
    let trajectory = folder.join("t.json");
    let blocked = folder.clone();
    // After the run starts, the trajectory's folder is replaced by a file: no later write works.
    let model = Scripted::new(vec![Step::Then(
        Box::new(move || {
            std::fs::remove_dir_all(&blocked).unwrap();
            std::fs::write(&blocked, b"not a folder").unwrap();
        }),
        echo("c1"),
    )]);
    let exit = bounded(run_with_model(
        options(&base.0, &["--trajectory", &trajectory.to_string_lossy()]),
        Some(model),
        &env,
    ))
    .await;
    assert_eq!(exit, 0);
    let result = read_json(&base.0.join("logs/result.json"));
    let warnings = result["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("the trajectory was not fully written")),
        "{result}"
    );
}

#[tokio::test]
async fn a_run_that_cannot_begin_leaves_no_task_waiting_for_its_signals() {
    let base = scratch("no-trajectory");
    std::fs::create_dir_all(base.0.join("trajectory.json")).unwrap();
    let alive = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = alive();
    let exit = bounded(run_with_model(
        options(&base.0, &[]),
        Some(Scripted::new(Vec::new())),
        &env,
    ))
    .await;
    assert_eq!(exit, 2);
    for _ in 0..1_000 {
        if alive() == before {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{} tasks more than before the run", alive() - before);
}

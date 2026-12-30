//! A headless run keeps its stored tool outputs where its logs go (the log folder, else beside the
//! trajectory file), so the paths in its trajectory name files that still exist after the run. A
//! place that cannot be used is skipped; with none the outputs go to a temp folder removed at the
//! end of the run, and the result then names none of its files.
//! The file modes and owners checked here are Unix's (the umask and owner checks are Unix-only).

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use ish_code::cli::parse_options_from;
use ish_code::headless::run_with_model;
use ish_data_plane::types::{ChatMessage, ModelResponse, ToolCall};
use ish_models::{MockModel, ModelBackend};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const KEY_VAR: &str = "ISH_TEST_HEADLESS_OUTPUT_KEY";
/// Set in the environment of the copy of this test binary that
/// `the_result_names_no_job_log_that_is_removed` starts.
const CHILD_VAR: &str = "ISH_TEST_HEADLESS_RESULT_CHILD";

/// The environment a run sees: the model key only, so a developer's own ISH_* variables never
/// redirect a test.
fn env(name: &str) -> Option<String> {
    (name == KEY_VAR).then(|| "fake-key-for-the-headless-test".into())
}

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

fn bash(command: &str) -> ModelResponse {
    reply(
        None,
        vec![ToolCall {
            id: "b1".into(),
            name: "bash".into(),
            arguments: json!({ "command": command }),
        }],
    )
}

/// A mock model that keeps, as JSON, every history it is asked to answer.
struct Recording {
    model: MockModel,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelBackend for Recording {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.seen
            .lock()
            .unwrap()
            .push(serde_json::to_string(history).unwrap());
        self.model.generate(history).await
    }
}

/// Removes a test's folder when the test ends, also when it panics.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A scratch folder with `workspace` and `logs` in it, removed when the test ends.
fn scratch(name: &str) -> RemoveOnDrop {
    let base = RemoveOnDrop(std::env::temp_dir().join(format!(
        "ish-code-headless-output-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    std::fs::create_dir_all(base.0.join("workspace")).unwrap();
    std::fs::create_dir_all(base.0.join("logs")).unwrap();
    base
}

/// Runs `ish code run` headless in `base` with `extra` arguments and a `bash` call whose output
/// is over the cap, and returns the file the capped result names ("full output: PATH").
async fn capped_run(base: &Path, extra: &[&Path], flags: &[&str]) -> PathBuf {
    let mut args = vec![
        "run".to_string(),
        "go".into(),
        "--api-key-env".into(),
        KEY_VAR.into(),
        "--workspace".into(),
        base.join("workspace").to_string_lossy().into_owned(),
    ];
    for (flag, path) in flags.iter().zip(extra) {
        args.push(flag.to_string());
        args.push(path.to_string_lossy().into_owned());
    }
    let options = parse_options_from(args.into_iter()).unwrap();
    let model = Arc::new(Recording {
        model: MockModel::new(vec![bash("seq 1 5000"), reply(Some("done"), vec![])]),
        seen: Mutex::new(Vec::new()),
    });
    let run = run_with_model(options, Some(model.clone()), &env);
    let exit = tokio::time::timeout(std::time::Duration::from_secs(120), run)
        .await
        .expect("the run did not end");
    assert_eq!(exit, 0);
    let seen = model.seen.lock().unwrap().clone();
    seen.iter()
        .find_map(|history| {
            let start = history.find("full output: ")? + "full output: ".len();
            let end = history[start..].find(" — use")?;
            // The history is JSON: a Windows path's backslashes are escaped in it.
            Some(PathBuf::from(
                history[start..start + end].replace("\\\\", "\\"),
            ))
        })
        .unwrap_or_else(|| panic!("no tool result named a stored output: {seen:?}"))
}

/// The path the trajectory names for the stored output (`raw_output_path`).
fn trajectory_path(trajectory: &Path) -> PathBuf {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(trajectory).unwrap()).unwrap();
    let path = doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|step| {
            step.pointer("/extra/raw_output_path")
                .and_then(|p| p.as_str())
        })
        .expect("no stored output named in the trajectory");
    PathBuf::from(path)
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The stored output lies in `folder`, holds the whole output, and follows the umask like the
/// trajectory.
fn assert_kept(path: &Path, folder: &Path, trajectory: &Path) {
    // Resolved on both sides: Windows may give the temp folder a short name (RUNNER~1).
    let resolved = path.canonicalize().expect("the stored output is gone");
    assert!(
        resolved.starts_with(folder.canonicalize().unwrap()),
        "{} is not in {}",
        path.display(),
        folder.display()
    );
    let stored = std::fs::read_to_string(path).expect("the stored output is gone");
    assert!(
        stored.contains("\n4999\n5000"),
        "{}",
        &stored[stored.len().saturating_sub(40)..]
    );
    #[cfg(unix)]
    assert_eq!(mode(path), mode(trajectory));
    #[cfg(not(unix))]
    let _ = trajectory;
}

/// A link at `link` to the folder `target`.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).unwrap();
}

fn trajectory_folder(base: &Path) -> PathBuf {
    base.join("logs").join(format!(
        "trajectory.json{}",
        ish_code::headless::KEPT_OUTPUT_SUFFIX
    ))
}

fn log_folder(base: &Path) -> PathBuf {
    base.join("logs")
        .join(ish_code::headless::TOOL_OUTPUT_FOLDER)
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

#[tokio::test]
async fn the_stored_output_of_a_capped_result_stays_in_the_log_folder() {
    let base = scratch("log");
    let (logs, trajectory) = (base.0.join("logs"), base.0.join("logs/trajectory.json"));
    let path = capped_run(
        &base.0,
        &[&trajectory, &logs],
        &["--trajectory", "--log-dir"],
    )
    .await;
    assert_eq!(trajectory_path(&trajectory), path);
    assert_kept(&path, &log_folder(&base.0), &trajectory);
}

#[tokio::test]
async fn without_a_log_folder_the_stored_output_stays_beside_the_trajectory() {
    let base = scratch("trajectory");
    let trajectory = base.0.join("logs/trajectory.json");
    let path = capped_run(&base.0, &[&trajectory], &["--trajectory"]).await;
    assert_eq!(trajectory_path(&trajectory), path);
    assert_kept(&path, &trajectory_folder(&base.0), &trajectory);
}

#[tokio::test]
async fn a_log_folder_that_cannot_be_made_falls_back_to_the_trajectory_folder() {
    let base = scratch("unusable");
    // The log folder lies under a regular file, so it cannot be created.
    std::fs::write(base.0.join("a-file"), "").unwrap();
    let logs = base.0.join("a-file/logs");
    let trajectory = base.0.join("logs/trajectory.json");
    let path = capped_run(
        &base.0,
        &[&trajectory, &logs],
        &["--trajectory", "--log-dir"],
    )
    .await;
    assert_kept(&path, &trajectory_folder(&base.0), &trajectory);
}

#[tokio::test]
async fn a_kept_folder_that_is_a_link_is_not_used() {
    let base = scratch("link");
    let elsewhere = base.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    link_folder(&elsewhere, &log_folder(&base.0));
    let (logs, trajectory) = (base.0.join("logs"), base.0.join("logs/trajectory.json"));
    let path = capped_run(
        &base.0,
        &[&trajectory, &logs],
        &["--trajectory", "--log-dir"],
    )
    .await;
    assert_kept(&path, &trajectory_folder(&base.0), &trajectory);
    assert!(
        is_empty(&elsewhere),
        "outputs were written through the link"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_kept_folder_of_another_user_is_not_used() {
    let sudo = |args: &[&str]| {
        std::process::Command::new("sudo")
            .arg("-n")
            .args(args)
            .status()
            .is_ok_and(|status| status.success())
    };
    // SAFETY: `geteuid` only reads the process's credentials.
    let root = unsafe { libc::geteuid() } == 0;
    if !root && !sudo(&["true"]) {
        let why = "needs root or passwordless sudo to make a folder another user owns";
        // A CI runner has one of them: a test that checks nothing there must not pass.
        assert!(std::env::var_os("CI").is_none(), "{why}");
        eprintln!("skipped: {why}");
        return;
    }
    let base = scratch("foreign");
    let foreign = log_folder(&base.0);
    let foreign_text = foreign.to_string_lossy().into_owned();
    if root {
        // Root owns what `sudo mkdir` makes, so the folder is given to another user instead.
        std::fs::create_dir(&foreign).unwrap();
        let path = std::ffi::CString::new(foreign_text.as_bytes()).unwrap();
        // SAFETY: `path` is a valid C string.
        assert_eq!(unsafe { libc::chown(path.as_ptr(), 65534, 65534) }, 0);
        std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o777)).unwrap();
    } else {
        assert!(sudo(&["mkdir", &foreign_text]));
        // Open to everyone, so only the owner check keeps the outputs out of it.
        assert!(sudo(&["chmod", "777", &foreign_text]));
    }
    let (logs, trajectory) = (base.0.join("logs"), base.0.join("logs/trajectory.json"));
    let path = capped_run(
        &base.0,
        &[&trajectory, &logs],
        &["--trajectory", "--log-dir"],
    )
    .await;
    assert_kept(&path, &trajectory_folder(&base.0), &trajectory);
    assert!(
        is_empty(&foreign),
        "outputs were written to another user's folder"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn modes_are_never_set_through_a_link_a_hard_link_or_on_a_special_file() {
    let base = scratch("modes");
    let folder = log_folder(&base.0);
    std::fs::create_dir(&folder).unwrap();
    // Private files outside, reachable from the kept folder by a link and a hard link.
    let (linked, hard) = (base.0.join("linked.txt"), base.0.join("hard.txt"));
    for file in [&linked, &hard] {
        std::fs::write(file, "private").unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::os::unix::fs::symlink(&linked, folder.join("link")).unwrap();
    std::fs::hard_link(&hard, folder.join("hard")).unwrap();
    // A FIFO, which a blocking open would wait on forever.
    let fifo = std::ffi::CString::new(folder.join("pipe").to_string_lossy().as_bytes()).unwrap();
    // SAFETY: `fifo` is a valid C string.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let (logs, trajectory) = (base.0.join("logs"), base.0.join("logs/trajectory.json"));
    let path = capped_run(
        &base.0,
        &[&trajectory, &logs],
        &["--trajectory", "--log-dir"],
    )
    .await;
    assert_kept(&path, &folder, &trajectory);
    assert_eq!(mode(&linked), 0o600, "the mode was set through a link");
    assert_eq!(mode(&hard), 0o600, "the mode was set on a hard-linked file");
}

#[cfg(unix)]
#[tokio::test]
async fn a_leftover_umask_probe_does_not_leave_the_outputs_private() {
    let base = scratch("probe");
    // What another process with the same id (in another container) may have left in the folder.
    std::fs::create_dir(
        base.0
            .join("logs")
            .join(format!(".ish-umask-{}", std::process::id())),
    )
    .unwrap();
    let (logs, trajectory) = (base.0.join("logs"), base.0.join("logs/trajectory.json"));
    let path = capped_run(
        &base.0,
        &[&trajectory, &logs],
        &["--trajectory", "--log-dir"],
    )
    .await;
    assert_kept(&path, &log_folder(&base.0), &trajectory);
}

#[tokio::test]
async fn without_a_kept_folder_the_stored_output_is_removed_at_the_end() {
    let base = scratch("temp");
    let path = capped_run(&base.0, &[], &[]).await;
    assert!(
        !path.starts_with(&base.0),
        "{} is in the scratch folder",
        path.display()
    );
    assert!(!path.exists(), "{} is still there", path.display());
    assert!(
        !path.parent().unwrap().exists(),
        "its folder is still there"
    );
}

#[tokio::test]
async fn the_result_names_no_job_log_that_is_removed() {
    let name = "the_result_names_no_job_log_that_is_removed";
    if std::env::var_os(CHILD_VAR).is_some() {
        // The copy started below: a JSON-mode run with no kept folder and a background job.
        let base = scratch("jobs");
        let options = parse_options_from(
            [
                "run",
                "go",
                "--api-key-env",
                KEY_VAR,
                "--output-format",
                "json",
                "--workspace",
                &base.0.join("workspace").to_string_lossy(),
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(vec![
            bash("sleep 60 > /dev/null 2>&1 &"),
            reply(Some("done"), vec![]),
        ]));
        assert_eq!(run_with_model(options, Some(model), &env).await, 0);
        return;
    }
    // The result goes to stdout, so the run happens in a copy of this binary whose stdout is read.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads", "1"])
        .env(CHILD_VAR, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = stdout
        .lines()
        .filter_map(|line| line.find('{').map(|start| &line[start..]))
        .find_map(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .filter(|v| v.get("background_jobs").is_some())
        })
        .unwrap_or_else(|| panic!("no result on stdout: {stdout}"));
    let jobs = result["background_jobs"].as_array().unwrap();
    assert!(!jobs.is_empty(), "no background job listed: {result}");
    for job in jobs {
        assert!(
            job["log_path"].is_null(),
            "a removed job log is named: {job}"
        );
    }
}

//! Output folders left behind are removed by a later process, and one a background job still writes to is not:
//! each step runs in a process of its own (this test program again), with a temporary folder of the test's own.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::{LocalSandbox, ToolSelection};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const STEP: &str = "ISH_TEST_OUTPUT_FOLDER_STEP";
const WORKSPACE: &str = "ISH_TEST_OUTPUT_FOLDER_WORKSPACE";

/// Runs `step` in a new process whose temp folder is `temp`, to its end; what it printed after `folder=`.
fn run(step: &str, temp: &Path, workspace: &Path) -> PathBuf {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", "a_step"])
        .env(STEP, step)
        .env(WORKSPACE, workspace)
        .env("TMPDIR", temp)
        .env("TEMP", temp)
        .env("TMP", temp)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{step}: {text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let folder = text
        .lines()
        .find_map(|line| line.split("folder=").nth(1))
        .unwrap_or_else(|| panic!("{step} named no folder: {text}"));
    PathBuf::from(folder)
}

/// Not a test of its own: one step of the tests below.
#[test]
fn a_step() {
    let Ok(step) = std::env::var(STEP) else {
        return;
    };
    let workspace = std::env::var(WORKSPACE).unwrap();
    let sandbox = LocalSandbox::new(&workspace);
    match step.as_str() {
        // Makes an output folder, which removes the ones nobody uses.
        "use" => {
            let folder = sandbox.output_folder().unwrap();
            assert!(folder.is_dir());
            println!("folder={}", folder.display());
        }
        // Dies without closing anything.
        "die" => {
            let folder = sandbox.output_folder().unwrap();
            std::fs::write(folder.join("left.out"), "left").unwrap();
            println!("folder={}", folder.display());
            std::process::exit(0);
        }
        // Leaves a background job behind, which runs until the workspace holds a file `stop`.
        "job" => {
            let sandbox = sandbox.with_isolated(true);
            let folder = sandbox.output_folder().unwrap();
            let tools = sandbox.coding_tools(&ToolSelection::default()).tools;
            let bash = tools.iter().find(|tool| tool.name() == "bash").unwrap();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let answer = runtime
                .block_on(bash.call(json!({
                    "command": "(while [ ! -e stop ]; do sleep 0.1; done) > /dev/null 2>&1 & echo started"
                })))
                .unwrap();
            let stored: Vec<_> = std::fs::read_dir(&folder)
                .unwrap()
                .flatten()
                .map(|entry| (entry.file_name(), std::fs::read(entry.path()).ok()))
                .collect();
            assert!(
                answer.contains("started"),
                "answer {answer:?}, stored {stored:?}"
            );
            println!("folder={}", folder.display());
            std::process::exit(0);
        }
        other => panic!("unknown step {other}"),
    }
}

#[test]
fn a_folder_left_by_a_process_that_died_is_removed_by_the_next_one() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let left = run("die", temp.path(), workspace.path());
    assert!(left.join("left.out").exists());
    let used = run("use", temp.path(), workspace.path());
    assert_ne!(left, used);
    assert!(!left.exists(), "nobody uses {}", left.display());
}

/// Lets the job end, also when the test panics.
struct Stop(PathBuf);
impl Drop for Stop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

#[test]
fn a_background_job_keeps_its_folder_after_the_process_that_started_it_ended() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let stop = Stop(workspace.path().join("stop"));
    let folder = run("job", temp.path(), workspace.path());
    run("use", temp.path(), workspace.path());
    let outputs = |folder: &Path| {
        std::fs::read_dir(folder)
            .map(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with("bash-"))
            })
            .unwrap_or(false)
    };
    assert!(outputs(&folder), "the job still uses {}", folder.display());

    // The job ends, its supervisor exits, and the folder is unused.
    drop(stop);
    let deadline = Instant::now() + Duration::from_secs(60);
    while folder.exists() {
        assert!(
            Instant::now() < deadline,
            "{} was never removed",
            folder.display()
        );
        run("use", temp.path(), workspace.path());
        std::thread::sleep(Duration::from_millis(100));
    }
}

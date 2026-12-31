//! Windows: what a call says of its shell when that shell cannot be ended, or its exit code cannot be read. Neither is
//! given a code: 259 (`STILL_ACTIVE`) and 0 would read as those of a command that ended. (Unix waits for its own child,
//! which gives both.) And the end of a supervisor whose accept loop has to be woken for it.
#![cfg(windows)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{procid, CallOutcome, CallRequest, JobController, JobsConfig};
use std::time::Duration;

/// Runs `command` for at most a second under a supervisor with the test switch `switch`.
async fn call(dir: &std::path::Path, switch: &str, command: &str) -> (JobController, CallOutcome) {
    let shell = ish_caps::shell::resolve_shell();
    assert!(shell.to_string_lossy().contains("bash"), "bash is missing");
    let mut config = JobsConfig::new(dir.join("jobs"), false);
    config.cache_dir = Some(dir.join("cache"));
    let hooks = &mut config.test_hooks;
    hooks.supervisor_env.push((switch.into(), "1".into()));
    let controller = JobController::new(config);
    let mut request = CallRequest::bash("c1", command, shell, dir, dir.join("c1.out"));
    request.timeout = Some(Duration::from_secs(if command == "exit 3" {
        60
    } else {
        1
    }));
    let outcome = controller.run_call(request).await.unwrap();
    (controller, outcome)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_that_outlives_the_kill_has_no_exit_code_and_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let switch = "ISH_SUPERVISOR_TEST_STOP_REFUSED";
    let (controller, out) = call(dir.path(), switch, "sleep 300; echo ended").await;
    assert!(out.timed_out);
    let left = out.warnings.iter().find_map(|(code, message)| {
        let pids = message.split(['[', ']']).nth(1)?;
        (code == "cleanup_incomplete").then(|| pids.parse::<u32>().unwrap())
    });
    let alive = left.and_then(procid::start_time);
    // ended before anything is checked: a test that fails leaves nothing running
    controller.end_all().await;
    assert_eq!(out.exit_code, None);
    assert!(
        left.is_some(),
        "nothing says that it runs: {:?}",
        out.warnings
    );
    assert!(alive.is_some(), "{left:?} is not a running process");
}

/// The connection that wakes the accept loop finds no free instance of the pipe at first: the supervisor still exits.
#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_whose_wake_up_is_missed_once_still_exits() {
    let dir = tempfile::tempdir().unwrap();
    let switch = "ISH_SUPERVISOR_TEST_WAKE_MISSED";
    let (controller, _) = call(dir.path(), switch, "sleep 300 > /dev/null 2>&1 &").await;
    let supervisor = controller.persisted().remove(0);
    let (pid, start) = (supervisor.supervisor_pid, supervisor.supervisor_start);
    assert_eq!(procid::start_time(pid), Some(start));
    controller.end_all().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while procid::start_time(pid) == Some(start) {
        if std::time::Instant::now() > deadline {
            procid::terminate_if_same(pid, start);
            panic!("the supervisor still runs");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exit_code_that_cannot_be_read_is_not_a_success() {
    let dir = tempfile::tempdir().unwrap();
    let switch = "ISH_SUPERVISOR_TEST_EXIT_UNREADABLE";
    let (_controller, out) = call(dir.path(), switch, "exit 3").await;
    assert_eq!((out.exit_code, out.timed_out), (None, false));
    let warned = |(code, _): &(String, String)| code == "cleanup_incomplete";
    assert!(!out.warnings.iter().any(warned), "{:?}", out.warnings);
}

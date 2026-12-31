//! The arguments of `ish` itself (`ish run`), end to end: help, usage errors and the task text.

mod support;

use support::*;

#[test]
fn no_arguments_prints_the_help_and_succeeds() {
    let dir = Scratch::new("ish-no-args");
    let output = ish(&dir.0).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let help = ish(&dir.0).arg("--help").output().unwrap();
    assert_eq!(status(&help), 0);
    assert!(text(&output.stdout).starts_with("ish — "), "{output:?}");
    assert_eq!(output.stdout, help.stdout);
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));
}

#[test]
fn a_task_that_reads_like_a_flag_is_the_task() {
    let dir = Scratch::new("ish-task-flag");
    // No key is set, so the run stops at the key check: after the arguments were read as a run
    // of the task `--help`, not as a request for the help.
    let output = ish(&dir.0)
        .args(["run", "--task", "--help"])
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert_eq!(status(&output), 1, "{output:?}");
    assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
    let error = text(&output.stderr);
    assert!(error.contains("OPENAI_API_KEY or AZURE_AI_KEY"), "{error}");
}

#[test]
fn an_unknown_argument_is_a_usage_error() {
    let dir = Scratch::new("ish-unknown");
    let output = ish(&dir.0).arg("--bogus").output().unwrap();
    assert_eq!(status(&output), 2);
    assert!(text(&output.stderr).contains("unknown argument: --bogus"));
}

#[test]
fn run_without_a_task_is_a_usage_error_like_any_other() {
    let dir = Scratch::new("ish-no-task");
    for args in [
        &["run"][..],
        &["run", "--task", "  "],
        &["run", "--task-file", "no-such-file"],
    ] {
        let output = ish(&dir.0).args(args).current_dir(&dir.0).output().unwrap();
        assert_eq!(status(&output), 2, "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
    }
}

#[test]
fn an_empty_key_variable_does_not_hide_the_other_one() {
    let stub = Stub::start(vec![Reply::Text("all done".into())]);
    let dir = Scratch::new("ish-empty-key");
    let output = ish(&dir.0)
        .args(["run", "--task", "say hi", "--model", "stub-model"])
        .current_dir(&dir.0)
        .env("OPENAI_API_KEY", "")
        .env("AZURE_AI_KEY", "fake-azure-key")
        .env("AZURE_AI_ENDPOINT", &stub.base_url)
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).trim(), "all done");
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer fake-azure-key")
    );
}

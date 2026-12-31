//! `ish code` on a machine that can confine nothing. A process of its own: what the machine can do is found out once.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

mod common_sandbox;
use common_sandbox::*;
use ish_caps::confine;

/// The session runs, unconfined, and says so once; no command fails for it.
#[tokio::test]
async fn a_session_runs_without_a_backend_and_warns() {
    assert!(confine::find_nothing_for_tests());
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let (text, warning) = bash(&["code"], &work, "echo x > in && echo done").await;
    let warning = warning.expect("a warning");
    assert!(warning.contains("not_enforced"), "{warning}");
    assert!(
        text.contains("done") && !text.contains("confined"),
        "{text}"
    );
    assert!(work.join("in").exists());
    let (_, warning) = bash(&["code", "--sandbox", "off"], &work, "true").await;
    assert_eq!(warning, None);
    // Nor does it say that commands are confined.
    assert_eq!(
        confine::notice(confine::SandboxMode::Workspace, "x", &[]),
        None
    );
}

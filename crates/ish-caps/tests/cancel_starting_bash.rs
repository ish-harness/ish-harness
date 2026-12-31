//! Windows: calls cancelled while their shells start leave the shells of other calls alone. The MSYS runtime's
//! mount table is built by the first shell and shared by all of them: a shell ended half-way through it made
//! every shell beside it wait 15 s and die (`src/jobs/runtime_hold.rs`).
//!
//! Alone in its test binary: any other running shell would have built the table already and hide the fault.
//! It depends on timing; `ending_holds_a_shell.rs` does not. To see it fail without the fix, set
//! `ISH_SUPERVISOR_TEST_NO_HOLD=1` (no shell is held then) and run it alone.
#![cfg(windows)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{CallRequest, JobController, JobsConfig};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const NO_HOLD: &str = "ISH_SUPERVISOR_TEST_NO_HOLD";
const ROUNDS: u64 = 60;
const CANCELLED: u64 = 3;
const OTHERS: u64 = 4;

fn controller(dir: &Path) -> JobController {
    let mut cfg = JobsConfig::new(dir.join("jobs"), false);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.join("cache"));
    if std::env::var_os(NO_HOLD).is_some() {
        cfg.test_hooks
            .supervisor_env
            .push((NO_HOLD.into(), "1".into()));
    }
    JobController::new(cfg)
}

fn request(dir: &Path, id: &str, command: &str) -> CallRequest {
    let mut r = CallRequest::bash(
        id,
        command,
        ish_caps::shell::resolve_shell(),
        dir,
        dir.join(format!("{id}.out")),
    );
    r.timeout = Some(Duration::from_secs(60));
    r
}

/// Runs `sleep` to its end in a call, which must work.
async fn other(dir: PathBuf, id: String) {
    let r = request(&dir, &id, "sleep 0.1 & wait $!; echo done");
    let out = controller(&dir).run_call(r).await.unwrap();
    let text = std::fs::read_to_string(&out.output_path).unwrap();
    assert_eq!((out.exit_code, text.trim()), (Some(0), "done"), "{id}");
}

/// Starts a call and drops it `after` its supervisor, which starts the shell at once, is there.
async fn cancelled(dir: PathBuf, id: String, after: Duration) {
    let c = controller(&dir);
    let call = tokio::spawn({
        let (c, r) = (c.clone(), request(&dir, &id, "sleep 7811"));
        async move { c.run_call(r).await }
    });
    let end = Instant::now() + Duration::from_secs(20);
    while c.supervisors().is_empty() {
        assert!(Instant::now() < end, "{id} never started");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(after).await;
    call.abort();
    // Nothing of it is left to hold the table for the next round.
    c.close_session().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_cancelled_while_their_shells_start_leave_other_calls_alone() {
    let shell = ish_caps::shell::resolve_shell();
    if !shell.to_string_lossy().contains("bash") {
        assert!(std::env::var_os("CI").is_none(), "bash is missing");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().to_path_buf();
    // The supervisor's program is in the cache folder from here on.
    other(dir.clone(), "first".into()).await;
    for round in 0..ROUNDS {
        // All at once, so any of them may be the one that builds the table while the others open it. A shell
        // takes about 50 ms to start: each round cancels at other moments of that.
        let mut calls = tokio::task::JoinSet::new();
        for n in 0..CANCELLED.max(OTHERS) {
            if n < CANCELLED {
                let after = Duration::from_millis((round + n * 13) % 40);
                calls.spawn(cancelled(dir.clone(), format!("c{round}-{n}"), after));
            }
            if n < OTHERS {
                calls.spawn(other(dir.clone(), format!("o{round}-{n}")));
            }
        }
        while let Some(done) = calls.join_next().await {
            done.unwrap_or_else(|e| panic!("round {round}: {e}"));
        }
    }
}

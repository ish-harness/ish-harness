//! A host that ignores `SIGCHLD` has its children reaped by the kernel. With process-group control ish then cannot
//! read the shell's status, but the call still returns with its output when the shell ends. A binary of its own:
//! the setting is the whole process's.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{CallRequest, JobController, JobsConfig};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_the_kernel_reaped_has_ended_with_an_unknown_status() {
    let shell = ish_caps::shell::resolve_shell();
    if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
        assert!(std::env::var_os("CI").is_none(), "bash is missing");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.cache_dir = Some(dir.path().join("cache"));
    cfg.test_hooks.supervisor_unexecutable = true;
    cfg.test_hooks.no_memfd = true;
    let c = JobController::new(cfg);
    let out = dir.path().join("c1.out");
    let mut req = CallRequest::bash("c1", "echo hi; exit 7", shell, dir.path(), out.clone());
    req.timeout = Some(Duration::from_secs(20));
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    let outcome = c.run_call(req).await;
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    let outcome = outcome.unwrap();
    assert_eq!((outcome.exit_code, outcome.signal), (None, None));
    assert!(!outcome.timed_out);
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "hi");
}

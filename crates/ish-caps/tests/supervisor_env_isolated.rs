//! An isolated run passes the host's environment to the shell. A supervisor test switch in that environment
//! (`ISH_SUPERVISOR_TEST_END_REFUSED`, which makes every end send nothing) must not reach the supervisor: only
//! the test hooks set those. Its own test binary, since it sets the process environment.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{procid, CallRequest, JobController, JobState, JobsConfig};
use std::ffi::OsString;
use std::time::Duration;

/// Ends the job's processes, by identity, if the test did not.
struct Cleanup(Vec<(u32, u64)>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for (pid, start) in &self.0 {
            #[cfg(unix)]
            if procid::start_time(*pid) == Some(*start) {
                unsafe { libc::kill(*pid as i32, libc::SIGKILL) };
            }
            #[cfg(windows)]
            let _ = procid::terminate_if_same(*pid, *start);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_test_switch_in_the_environment_of_an_isolated_run_has_no_effect() {
    // The only test in this process: nothing else reads the environment meanwhile.
    // Windows finds a name in any case, so a lower-case one must not get through there either.
    let switch = if cfg!(windows) {
        "ish_supervisor_test_end_refused"
    } else {
        "ISH_SUPERVISOR_TEST_END_REFUSED"
    };
    std::env::set_var(switch, "1");
    let shell = ish_caps::shell::resolve_shell();
    // Without bash the test fails and says so: returning would pass having checked nothing.
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "no bash was found for this test (looked up: {})",
        shell.display()
    );
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), true);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.path().join("cache"));
    #[cfg(unix)]
    {
        let short = std::path::PathBuf::from(format!("/tmp/ish-se-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&short);
        cfg.runtime_dir = Some(short);
    }
    let c = JobController::new(cfg);
    let mut req = CallRequest::bash(
        "c1",
        "sleep 300 > /dev/null 2>&1 &",
        shell,
        dir.path(),
        dir.path().join("c1.out"),
    );
    req.timeout = Some(Duration::from_secs(20));
    // The shell's environment as an isolated run builds it: the host's, switch included.
    let host = std::env::vars().collect();
    req.env = ish_caps::shell::shell_environment(&host, true, &[], &[])
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    assert!(req.env.iter().any(|(k, _)| k == switch));
    let out = c.run_call(req).await.unwrap();
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = out.jobs[0].clone();
    let _cleanup = Cleanup(job.procs.clone());
    let ended = c.end_job(&job.id).await;
    let ended = ended.unwrap_or_else(|e| panic!("the job was ended: {e}"));
    assert_eq!(ended.state, JobState::Exited, "{ended:?}");
    #[cfg(unix)]
    let _ = std::fs::remove_dir_all(format!("/tmp/ish-se-{}", std::process::id()));
}

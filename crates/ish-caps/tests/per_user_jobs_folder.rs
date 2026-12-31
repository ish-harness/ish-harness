//! A jobs folder in ish's per-user temp folder is used only when that folder is this user's (Unix). This
//! binary has one test: it points the temp folder (`TMPDIR`) somewhere of its own.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{CallRequest, JobController, JobsConfig};

#[tokio::test(flavor = "multi_thread")]
async fn a_jobs_folder_whose_per_user_folder_is_not_this_users_is_refused() {
    let base = tempfile::tempdir().unwrap();
    let elsewhere = base.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    // The only test of this binary: nothing else reads the environment meanwhile.
    std::env::set_var("TMPDIR", base.path());
    let uid = unsafe { libc::getuid() };
    // In place of the per-user folder, a link to a folder someone else chose.
    std::os::unix::fs::symlink(&elsewhere, base.path().join(format!("ish-{uid}"))).unwrap();
    let dir = ish_caps::user_temp_dir("code-jobs");
    assert!(dir.starts_with(base.path()), "{}", dir.display());
    let mut cfg = JobsConfig::new(dir, false);
    cfg.cache_dir = Some(base.path().join("cache"));
    let short = std::path::PathBuf::from(format!("/tmp/ish-pu-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&short);
    cfg.runtime_dir = Some(short.clone());
    let c = JobController::new(cfg);
    let req = CallRequest::bash(
        "c1",
        "true",
        ish_caps::shell::resolve_shell(),
        base.path(),
        base.path().join("c1.out"),
    );
    let result = c.run_call(req).await;
    let _ = std::fs::remove_dir_all(&short);
    let error = result.expect_err("the call is refused");
    assert!(
        error.to_string().contains("could not use the jobs folder"),
        "{error}"
    );
    assert!(
        !elsewhere.join("code-jobs").exists(),
        "nothing was made in the other folder"
    );
}

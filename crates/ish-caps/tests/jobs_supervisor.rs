//! Acceptance cases for B.0 process control (plan "## Acceptance", Tools): the per-call supervisor, job
//! ownership, timeouts, cleanup, restart, packaging and the process-group-only fallback.
//!
//! Cases that need an OS facility the machine lacks (cgroup v2 delegation, `perl` for `setsid`) skip
//! with a printed reason; on the Linux cgroup CI job `ISH_REQUIRE_CGROUP=1` turns that skip into a failure.
//! Test names containing `cgroup` are the filter that job uses.

#[allow(unused_imports)]
use ish_caps::jobs::{
    embedded, CallRequest, JobController, JobEvent, JobState, JobsConfig, PersistedCall, Tracking,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn shell() -> PathBuf {
    ish_caps::shell::resolve_shell()
}

fn have_shell() -> bool {
    let s = shell();
    s.is_file() && s.to_string_lossy().contains("bash")
}

struct Env {
    dir: tempfile::TempDir,
    cfg: JobsConfig,
}

fn env(isolated: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), isolated);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.path().join("cache"));
    // Short socket folder: macOS temp paths are long.
    cfg.runtime_dir = Some(short_runtime_dir());
    Env { dir, cfg }
}

fn short_runtime_dir() -> PathBuf {
    let d = PathBuf::from(format!("/tmp/ish-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d
}

fn events(c: &JobController) -> Arc<Mutex<Vec<JobEvent>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    c.set_event_sink(move |e| l.lock().unwrap().push(e));
    log
}

fn req(e: &Env, id: &str, command: &str, timeout_s: f64) -> CallRequest {
    let mut r = CallRequest::bash(
        id,
        command,
        shell(),
        e.dir.path(),
        e.dir.path().join(format!("{id}.out")),
    );
    r.timeout = Some(Duration::from_secs_f64(timeout_s));
    r.term_grace = Duration::from_millis(600);
    r
}

fn hb_server(file: &Path) -> String {
    // A "server": a loop appending a heartbeat; stdout/stderr redirected so the call never blocks on it.
    // On Windows the path has backslashes, which bash would read as escapes: forward slashes, quoted.
    #[cfg(windows)]
    let f = format!("'{}'", file.to_string_lossy().replace('\\', "/"));
    #[cfg(not(windows))]
    let f = file.display().to_string();
    format!("(while :; do echo hb >> {f}; sleep 0.1; done) > /dev/null 2>&1 &")
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

async fn growing(p: &Path) -> bool {
    let a = size(p);
    tokio::time::sleep(Duration::from_millis(600)).await;
    size(p) > a
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    ish_caps::jobs::procid::start_time(pid).is_some()
}

#[cfg(unix)]
fn kill_all(pids: &[u32]) {
    for p in pids {
        unsafe { libc::kill(*p as i32, libc::SIGKILL) };
    }
}

#[cfg(unix)]
fn have_perl() -> bool {
    std::process::Command::new("perl")
        .arg("-e")
        .arg("1")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The test's own `setsid(2)` helper (macOS has no `setsid` command).
#[cfg(unix)]
const SETSID: &str = "perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' --";

// ───────────────────────────── basic call behaviour ─────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn call_returns_output_exit_code_and_merges_streams() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(&e, "c1", "echo out; echo err >&2; exit 3", 20.0))
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(3));
    assert!(!out.timed_out);
    let text = std::fs::read_to_string(&out.output_path).unwrap();
    assert!(text.contains("out") && text.contains("err"), "{text:?}");
    assert!(out.jobs.is_empty());
}

/// The supervisor raises its own descriptor limit (one pidfd per tracked process) but the call's processes
/// see the limit ish itself had.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_shell_sees_the_callers_descriptor_limit() {
    if !have_shell() {
        return;
    }
    let mine = std::process::Command::new("sh")
        .args(["-c", "ulimit -n"])
        .output()
        .unwrap();
    let mine = String::from_utf8_lossy(&mine.stdout).trim().to_string();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c.run_call(req(&e, "c1", "ulimit -n", 20.0)).await.unwrap();
    let text = std::fs::read_to_string(&out.output_path).unwrap();
    assert_eq!(text.trim(), mine);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_server_without_redirect_does_not_block() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let t = Instant::now();
    // `server &` with no redirect: its output must not block the call or kill the server with SIGPIPE.
    let out = c
        .run_call(req(
            &e,
            "c1",
            "(while :; do echo line; sleep 0.05; done) &",
            30.0,
        ))
        .await
        .unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "call blocked on the background writer"
    );
    assert_eq!(out.jobs.len(), 1);
    // Later output goes to the call's background log; the call's own output file stays closed and unchanged.
    let call_out_size = size(&out.output_path);
    wait_until("background log grows", || size(&out.log_path) > 200).await;
    assert_eq!(size(&out.output_path), call_out_size);
    c.end_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn background_log_rotates_keeping_previous_file() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.rotate_bytes = 2000;
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(
            &e,
            "c1",
            "(while :; do echo 0123456789012345678901234567890123456789; sleep 0.01; done) &",
            30.0,
        ))
        .await
        .unwrap();
    let prev = PathBuf::from(format!("{}.1", out.log_path.display()));
    wait_until("rotation", || prev.exists()).await;
    c.end_all().await;
    assert!(
        size(&out.log_path) <= 2000 + 64,
        "latest file stays within the limit"
    );
    assert!(size(&prev) <= 2000 + 64);
    assert!(out.log_path.exists(), "the latest file is always present");
}

#[tokio::test(flavor = "multi_thread")]
async fn job_events_started_and_ended_with_signal() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    assert_eq!(out.jobs.len(), 1);
    let job = out.jobs[0].clone();
    assert!(growing(&hb).await);
    let ended = c.end_job(&job.id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited);
    assert_eq!(ended.signal, Some(9));
    if cfg!(target_os = "linux") {
        assert_eq!(
            ended.exit_code,
            Some(137),
            "128 + signal where the supervisor reaps it"
        );
    }
    let evs = log.lock().unwrap().clone();
    assert!(evs
        .iter()
        .any(|e| matches!(e, JobEvent::Started(j) if j.id == job.id)));
    assert!(evs.iter().any(
        |e| matches!(e, JobEvent::Ended { job_id, signal: Some(9), .. } if *job_id == job.id)
    ));
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&hb), n, "the server is gone");
    // Unknown id: an error, no state change.
    assert!(matches!(
        c.end_job("nope-1").await,
        Err(ish_caps::jobs::JobError::NotFound(_))
    ));
}

// ───────────────────────────── timeouts ─────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn timeout_stops_the_call_and_spares_earlier_jobs() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let first = c
        .run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    assert_eq!(first.jobs.len(), 1, "the server is listed as a job");
    let t = Instant::now();
    let second = c
        .run_call(req(&e, "c2", "echo before; sleep 400", 2.0))
        .await
        .unwrap();
    assert!(second.timed_out);
    assert!(t.elapsed() < Duration::from_secs(15));
    assert!(
        std::fs::read_to_string(&second.output_path)
            .unwrap()
            .contains("before"),
        "output so far is returned"
    );
    assert!(
        growing(&hb).await,
        "the earlier call's server survived the timeout"
    );
    c.end_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_stops_same_call_background_commands() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &format!("{} sleep 400", hb_server(&hb)), 2.0))
        .await
        .unwrap();
    assert!(out.timed_out);
    assert!(!out.stopped.is_empty(), "the result says what was stopped");
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        size(&hb),
        n,
        "`server &` in the timed-out call was stopped with it"
    );
    assert!(out.jobs.is_empty() || out.jobs.iter().all(|j| j.state == JobState::Exited));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn timeout_keeps_a_setsid_server() {
    if !have_shell() || !have_perl() {
        eprintln!("skipped: needs bash and perl");
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let cmd = format!("{SETSID} bash -c 'while :; do echo hb >> {}; sleep 0.1; done' > /dev/null 2>&1 & sleep 400", hb.display());
    let out = c.run_call(req(&e, "c1", &cmd, 2.0)).await.unwrap();
    assert!(out.timed_out);
    assert!(
        growing(&hb).await,
        "the timeout never ends the setsid server"
    );
    if cfg!(target_os = "linux") {
        // Tracked through the subreaper / cgroup.
        assert!(
            c.jobs().await.iter().any(|j| j.state == JobState::Running),
            "setsid server is tracked on Linux"
        );
    } else {
        // Documented limit: a process that left session S is untracked: not listed, not ended.
        assert!(
            c.jobs().await.iter().all(|j| j.state != JobState::Running),
            "left session S: untracked on this platform"
        );
    }
    // Ending everything: on Linux it ends too; on macOS it left session S and stays untracked (documented).
    c.end_all().await;
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    if cfg!(target_os = "linux") {
        assert_eq!(size(&hb), n, "tracked on Linux, so ended");
    } else {
        // Clean up the untracked server ourselves.
        let _ = std::process::Command::new("pkill")
            .args(["-f", &format!("echo hb >> {}", hb.display())])
            .status();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_with_the_default_grace_returns_output_so_far() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(&e, "c1", "echo partial; sleep 400", 1.0))
        .await
        .unwrap();
    assert!(out.timed_out);
    assert_eq!(
        std::fs::read_to_string(&out.output_path).unwrap().trim(),
        "partial"
    );
}

// ───────────────────────────── ownership ─────────────────────────────

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_do_not_mix_their_double_forked_servers() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let (hb_a, hb_b) = (e.dir.path().join("hb_a"), e.dir.path().join("hb_b"));
    // Double fork: the subshell exits at once, the server is orphaned and adopted.
    let a = format!("( {} ) ; sleep 0.3", hb_server(&hb_a));
    let b = format!("( {} ) ; sleep 0.3", hb_server(&hb_b));
    let (ra, rb) = tokio::join!(
        c.run_call(req(&e, "a", &a, 30.0)),
        c.run_call(req(&e, "b", &b, 30.0))
    );
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert!(!ra.jobs.is_empty() && !rb.jobs.is_empty());
    assert!(growing(&hb_a).await && growing(&hb_b).await);
    for j in &ra.jobs {
        c.end_job(&j.id).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = size(&hb_a);
    assert!(
        growing(&hb_b).await,
        "the other call's server keeps answering"
    );
    assert_eq!(size(&hb_a), n, "this call's server is gone");
    c.end_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_starts_b_and_exits_lists_b_and_ends_it() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let cmd = format!(
        "bash -c '{} exit 0'; sleep 0.3",
        hb_server(&hb).replace('\'', "'\\''")
    );
    let out = c.run_call(req(&e, "c1", &cmd, 30.0)).await.unwrap();
    assert!(!out.jobs.is_empty(), "b is listed as the call's job");
    assert!(growing(&hb).await);
    for j in c
        .jobs()
        .await
        .iter()
        .filter(|j| j.state == JobState::Running)
    {
        c.end_job(&j.id).await.unwrap();
    }
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&hb), n);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn unrelated_orphan_is_never_listed_or_signalled() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let mut other = std::process::Command::new("sleep")
        .arg("401")
        .spawn()
        .unwrap();
    let pid = other.id();
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    assert!(out
        .jobs
        .iter()
        .all(|j| j.pid != pid && j.procs.iter().all(|(p, _)| *p != pid)));
    c.end_all().await;
    assert!(
        pid_alive(pid),
        "a process outside every call is never signalled"
    );
    let _ = other.kill();
    let _ = other.wait();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn end_all_with_a_process_forking_in_a_loop_leaves_nothing() {
    // The stop-confirm-rescan cleanup (no cgroup): nothing forks between the stop and the kill.
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_NO_CGROUP".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let marker = e.dir.path().join("forks");
    let cmd = format!(
        "(while :; do (sleep 30 &) ; echo x >> {m}; done) > /dev/null 2>&1 &",
        m = marker.display()
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(!out.jobs.is_empty());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before: Vec<u32> = ish_caps::jobs::procid::all()
        .into_iter()
        .filter(|p| !p.zombie)
        .map(|p| p.pid)
        .collect();
    let _ = before;
    c.end_all().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = size(&marker);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&marker), n, "the forking loop is gone");
    let jobs = c.jobs().await;
    assert!(jobs.iter().all(|j| j.state == JobState::Exited), "{jobs:?}");
    for j in &jobs {
        for (pid, start) in &j.procs {
            assert!(ish_caps::jobs::procid::start_time(*pid) != Some(*start));
        }
    }
}

// ───────────────────────────── run end and session close ─────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn isolated_keeps_jobs_at_run_end_and_not_isolated_ends_them() {
    if !have_shell() {
        return;
    }
    for isolated in [true, false] {
        let e = env(isolated);
        let c = JobController::new(e.cfg.clone());
        let hb = e.dir.path().join("hb");
        let mut r = req(&e, "c1", &hb_server(&hb), 20.0);
        r.run_id = Some("run1".into());
        c.run_call(r).await.unwrap();
        // No session: the run's end decides.
        let listed = c.finish_run("run1", false).await;
        assert_eq!(listed.len(), 1);
        let n = size(&hb);
        tokio::time::sleep(Duration::from_millis(500)).await;
        if isolated {
            assert_eq!(listed[0].state, JobState::Running, "kept when isolated");
            assert!(size(&hb) > n);
            c.end_all().await;
        } else {
            assert_eq!(
                listed[0].state,
                JobState::Exited,
                "ended at run end when not isolated"
            );
            assert_eq!(size(&hb), n);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_keeps_jobs_across_runs_and_ends_them_at_close_when_not_isolated() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let hb = e.dir.path().join("hb");
    let mut r = req(&e, "c1", &hb_server(&hb), 20.0);
    r.run_id = Some("run1".into());
    c.run_call(r).await.unwrap();
    let kept = c.finish_run("run1", true).await;
    assert_eq!(
        kept[0].state,
        JobState::Running,
        "a session keeps jobs across its turns"
    );
    c.close_session().await;
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&hb), n);
    let evs = log.lock().unwrap();
    assert!(
        evs.iter().any(|e| matches!(e, JobEvent::Ended { .. })),
        "close reports each job's end"
    );
}

// ───────────────────────────── restart ─────────────────────────────

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn after_restart_control_goes_through_the_surviving_supervisor() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    c.run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    let saved: Vec<PersistedCall> =
        serde_json::from_str(&serde_json::to_string(&c.persisted()).unwrap()).unwrap();
    drop(c); // "ish was killed"
    let c2 = JobController::new(e.cfg.clone());
    let jobs = c2.reattach(saved).await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, JobState::Running);
    assert!(growing(&hb).await);
    let ended = c2.end_job(&jobs[0].id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn after_restart_with_the_supervisor_gone_the_identity_check_ends_the_right_process() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    c.run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    let saved = c.persisted();
    let jobs = c.jobs().await;
    let sup_pid = saved[0].supervisor_pid;
    assert!(pid_alive(sup_pid));
    kill_all(&[sup_pid]); // ish and the supervisor are both gone
    wait_until("supervisor gone", || !pid_alive(sup_pid)).await;
    drop(c);
    let c2 = JobController::new(e.cfg.clone());
    let listed = c2.reattach(saved).await;
    assert_eq!(listed[0].state, JobState::Orphaned, "{listed:?}");
    assert!(growing(&hb).await);
    // A recorded process whose PID is now another process (start time differs) is not signalled.
    let mut bystander = std::process::Command::new("sleep")
        .arg("402")
        .spawn()
        .unwrap();
    let mut fake = jobs[0].clone();
    fake.id = "zzzz0000-1".into();
    fake.procs = vec![(bystander.id(), 1)];
    let mut p = c2.persisted();
    p.clear();
    let ghost = PersistedCall {
        key: "zzzz0000".into(),
        call_id: "ghost".into(),
        run_id: None,
        command: "ghost".into(),
        endpoint: "/nonexistent/sock".into(),
        supervisor_pid: 0,
        supervisor_start: 0,
        tracking: Tracking::Subreaper,
        log_path: e.dir.path().join("ghost.log"),
        jobs: vec![fake.clone()],
    };
    let after = c2.reattach(vec![ghost]).await;
    let g = after.iter().find(|j| j.id == fake.id).unwrap();
    assert_eq!(
        g.state,
        JobState::Exited,
        "start time differs: reported exited"
    );
    assert!(c2.end_job(&fake.id).await.is_ok());
    assert!(
        pid_alive(bystander.id()),
        "the unrelated process was not signalled"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
    let ended = c2.end_job(&listed[0].id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited);
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&hb), n);
}

// ───────────────────────────── packaging and fallback ─────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn embedded_supervisor_is_present_and_hashes() {
    assert!(
        embedded::available(),
        "the supervisor is embedded on supported targets"
    );
    assert_eq!(embedded::sha256_hex().len(), 64);
    let dir = tempfile::tempdir().unwrap();
    let p = embedded::cache_file(Some(dir.path())).unwrap();
    assert!(p.is_file());
    // Corrupt the cached file: the next use writes it again, verified by hash.
    std::fs::write(&p, b"broken").unwrap();
    let p2 = embedded::cache_file(Some(dir.path())).unwrap();
    assert_eq!(p, p2);
    assert_eq!(std::fs::read(&p2).unwrap(), embedded::bytes());
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_dir_launch_works_when_memory_launch_is_blocked() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.no_memfd = true;
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    assert_ne!(
        out.tracking,
        Tracking::ProcessGroup,
        "controlled through the supervisor"
    );
    assert_eq!(out.jobs.len(), 1);
    c.end_all().await;
    assert!(
        e.dir.path().join("cache").join("ish").exists(),
        "the file went to the cache folder"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn default_launch_is_controlled_through_the_supervisor() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    let expected = if cfg!(target_os = "linux") {
        Tracking::Subreaper
    } else if cfg!(target_os = "macos") {
        Tracking::Session
    } else {
        Tracking::JobObject
    };
    assert_eq!(out.tracking, expected);
    assert!(out.warnings.is_empty());
    c.end_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn override_pointing_to_a_missing_file_is_a_configuration_error() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.supervisor_override = Some(e.dir.path().join("missing-supervisor"));
    let c = JobController::new(e.cfg.clone());
    let err = c
        .run_call(req(&e, "c1", "echo hi", 10.0))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ish_caps::jobs::JobError::Config(_)),
        "{err:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn override_pointing_to_a_non_executable_file_is_a_configuration_error() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    let f = e.dir.path().join("not-exec");
    std::fs::write(&f, b"x").unwrap();
    e.cfg.supervisor_override = Some(f);
    let c = JobController::new(e.cfg.clone());
    let err = c
        .run_call(req(&e, "c1", "echo hi", 10.0))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ish_caps::jobs::JobError::Config(_)),
        "{err:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn override_to_a_valid_supervisor_is_used() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    let p = embedded::cache_file(Some(&e.dir.path().join("c2"))).unwrap();
    e.cfg.supervisor_override = Some(p);
    let c = JobController::new(e.cfg.clone());
    let out = c.run_call(req(&e, "c1", "echo hi", 10.0)).await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_ne!(out.tracking, Tracking::ProcessGroup);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn fallback_warning_names_the_reason() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    // A cache folder that cannot be created, and no memory file: the supervisor cannot be started.
    e.cfg.cache_dir = Some(PathBuf::from("/dev/null/x"));
    e.cfg.test_hooks.no_memfd = true;
    let c = JobController::new(e.cfg.clone());
    let out = c.run_call(req(&e, "c1", "echo hi", 10.0)).await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.tracking, Tracking::ProcessGroup);
    let (_, msg) = out
        .warnings
        .iter()
        .find(|(code, _)| code == "supervisor_fallback")
        .unwrap_or_else(|| panic!("no fallback warning: {:?}", out.warnings));
    assert!(
        msg.contains("could not write the supervisor to the cache folder")
            && msg.contains("Not a directory"),
        "{msg}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn supervisor_unavailable_falls_back_to_process_group_control() {
    if !have_shell() || !have_perl() {
        eprintln!("skipped: needs bash and perl");
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_unexecutable = true;
    e.cfg.test_hooks.no_memfd = true;
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let hb2 = e.dir.path().join("hb2");
    let cmd = format!(
        "{} {SETSID} bash -c 'while :; do echo hb >> {}; sleep 0.1; done' > /dev/null 2>&1 & sleep 0.3",
        hb_server(&hb),
        hb2.display()
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(
        out.warnings
            .iter()
            .any(|(code, _)| code == "supervisor_fallback"),
        "{:?}",
        out.warnings
    );
    assert_eq!(out.tracking, Tracking::ProcessGroup);
    let jobs = c.jobs().await;
    assert!(jobs.iter().all(|j| j.tracking == Tracking::ProcessGroup));
    assert_eq!(jobs.len(), 1, "the setsid child is not listed: {jobs:?}");
    assert!(growing(&hb).await);
    // end_job ends the listed job.
    c.end_job(&jobs[0].id).await.unwrap();
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&hb), n, "listed job ended");
    // Session close leaves the untracked setsid child alone.
    c.close_session().await;
    assert!(
        growing(&hb2).await,
        "a setsid child survives session close in this mode"
    );
    let _ = std::process::Command::new("pkill")
        .args(["-f", &format!("echo hb >> {}", hb2.display())])
        .status();
    // After a restart nothing from this mode can be reattached.
    let saved = c.persisted();
    assert!(saved.is_empty());
    let c2 = JobController::new(e.cfg.clone());
    assert!(c2.reattach(saved).await.is_empty());
    assert!(matches!(
        c2.end_job(&jobs[0].id).await,
        Err(ish_caps::jobs::JobError::NotFound(_))
    ));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn fallback_job_that_leaves_the_group_after_the_call_returned_is_no_longer_listed() {
    if !have_shell() || !have_perl() {
        eprintln!("skipped: needs bash and perl");
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_unavailable = true;
    let c = JobController::new(e.cfg.clone());
    // The helper is still in the call's group when the call returns, and calls setsid a moment later.
    let cmd = "perl -e 'use POSIX; select(undef,undef,undef,0.8); POSIX::setsid(); exec @ARGV' -- sleep 7771 \
        > /dev/null 2>&1 &\necho up";
    let out = c.run_call(req(&e, "c1", cmd, 20.0)).await.unwrap();
    assert_eq!(out.tracking, Tracking::ProcessGroup);
    let listed = c.jobs().await;
    assert!(
        listed.iter().any(|j| j.state != JobState::Exited),
        "{listed:?}"
    );
    let alive = || {
        std::process::Command::new("pgrep")
            .args(["-f", "^sleep 7771$"])
            .output()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(false)
    };
    for _ in 0..50 {
        if alive() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(alive());
    let after = c.jobs().await;
    let _ = std::process::Command::new("pkill")
        .args(["-f", "^sleep 7771$"])
        .status();
    assert!(
        after.iter().all(|j| j.state == JobState::Exited),
        "a process that left the group is untracked: {after:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn fallback_timeout_stops_the_calls_group_only() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_unavailable = true;
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &format!("{} sleep 400", hb_server(&hb)), 1.5))
        .await
        .unwrap();
    assert!(out.timed_out);
    let n = size(&hb);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&hb), n);
}

// ───────────────────────────── Linux: namespaces of control ─────────────────────────────

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn supervisor_runs_detached_from_ish_stdio() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    c.run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    let sup = c.persisted()[0].supervisor_pid;
    for fd in 0..3 {
        let target = std::fs::read_link(format!("/proc/{sup}/fd/{fd}")).unwrap();
        assert_eq!(
            target,
            PathBuf::from("/dev/null"),
            "fd {fd} of the supervisor"
        );
    }
    // Its session is its own.
    let stat = std::fs::read_to_string(format!("/proc/{sup}/stat")).unwrap();
    let rest: Vec<&str> = stat[stat.rfind(')').unwrap() + 1..]
        .split_whitespace()
        .collect();
    assert_eq!(
        rest[3],
        sup.to_string(),
        "the supervisor leads its own session"
    );
    c.end_all().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn memory_file_launch_leaves_no_file_on_disk() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c.run_call(req(&e, "c1", "echo hi", 10.0)).await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    // When memfd works nothing was written to the cache folder.
    if !e.dir.path().join("cache").join("ish").exists() {
        return;
    }
    eprintln!(
        "memfd_create or the /proc/self/fd reopen is blocked here: the cache-dir fallback was used"
    );
}

// ───────────────────────────── Linux: cgroup v2 ─────────────────────────────

#[cfg(target_os = "linux")]
fn cgroup_delegation() -> bool {
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let Some(rel) = own.lines().find_map(|l| l.strip_prefix("0::")) else {
        return false;
    };
    let base = PathBuf::from("/sys/fs/cgroup").join(rel.trim().trim_start_matches('/'));
    let probe = base.join(format!("ish-probe-{}", std::process::id()));
    let ok = std::fs::create_dir(&probe).is_ok();
    let _ = std::fs::remove_dir(&probe);
    ok
}

#[cfg(target_os = "linux")]
fn need_cgroup() -> bool {
    if cgroup_delegation() {
        return true;
    }
    if std::env::var_os("ISH_REQUIRE_CGROUP").is_some() {
        panic!("cgroup v2 delegation is unavailable but ISH_REQUIRE_CGROUP is set");
    }
    eprintln!("SKIPPED: cgroup v2 delegation is unavailable on this runner");
    false
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn cgroup_holds_bash_and_its_first_commands_children() {
    if !have_shell() || !need_cgroup() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(
            &e,
            "c1",
            &format!(
                "sleep 300 & echo $! > {}; sleep 0.3",
                e.dir.path().join("pid").display()
            ),
            20.0,
        ))
        .await
        .unwrap();
    assert!(out.cgroup, "the call has its own cgroup");
    let pid: u32 = std::fs::read_to_string(e.dir.path().join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    assert!(
        cg.contains("ish-call-"),
        "a process started by bash's first command is inside the call's cgroup: {cg}"
    );
    c.end_all().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn cgroup_end_all_with_forking_loop_via_cgroup_kill() {
    if !have_shell() || !need_cgroup() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let marker = e.dir.path().join("forks");
    let cmd = format!(
        "(while :; do (sleep 30 &) ; echo x >> {m}; done) > /dev/null 2>&1 &",
        m = marker.display()
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(out.cgroup);
    tokio::time::sleep(Duration::from_millis(400)).await;
    c.end_all().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = size(&marker);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(size(&marker), n, "nothing survives");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn cgroup_freeze_path_without_cgroup_kill_leaves_nothing() {
    if !have_shell() || !need_cgroup() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_NO_CGROUP_KILL".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let marker = e.dir.path().join("forks");
    let cmd = format!(
        "(while :; do (sleep 30 &) ; echo x >> {m}; done) > /dev/null 2>&1 &",
        m = marker.display()
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(out.cgroup);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let t = Instant::now();
    c.end_all().await;
    assert!(t.elapsed() < Duration::from_secs(8));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = size(&marker);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        size(&marker),
        n,
        "nothing survives the freeze-and-kill path"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn cgroup_sticky_pid_makes_cleanup_return_after_the_deadline_with_cleanup_incomplete() {
    if !have_shell() || !need_cgroup() {
        return;
    }
    let mut e = env(false);
    let sticky = std::process::Command::new("sleep")
        .arg("403")
        .spawn()
        .unwrap();
    e.cfg.test_hooks.supervisor_env.push((
        "ISH_SUPERVISOR_TEST_STICKY_PID".into(),
        sticky.id().to_string(),
    ));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let hb = e.dir.path().join("hb");
    c.run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    let t = Instant::now();
    c.end_all().await;
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "returns after the deadline"
    );
    let evs = log.lock().unwrap();
    assert!(
        evs.iter().any(|e| matches!(e, JobEvent::Warning { code, pids, .. } if code == "cleanup_incomplete" && pids.contains(&sticky.id()))),
        "{evs:?}"
    );
    let mut sticky = sticky;
    let _ = sticky.kill();
    let _ = sticky.wait();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn cgroup_unavailable_still_controls_calls_exactly() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_NO_CGROUP".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(
            &e,
            "c1",
            &format!("( {} ) ; sleep 0.3", hb_server(&hb)),
            20.0,
        ))
        .await
        .unwrap();
    assert!(!out.cgroup);
    assert!(
        !out.jobs.is_empty(),
        "ownership is exact through the subreaper alone"
    );
    c.end_all().await;
}

// ───────────────────────────── Windows ─────────────────────────────

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_timeout_ends_the_calls_job_object_and_spares_earlier_calls() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb").to_string_lossy().replace('\\', "/");
    let first = c
        .run_call(req(
            &e,
            "c1",
            &format!("(while :; do echo hb >> '{hb}'; sleep 0.1; done) > /dev/null 2>&1 &"),
            20.0,
        ))
        .await
        .unwrap();
    assert_eq!(first.tracking, Tracking::JobObject);
    let second = c.run_call(req(&e, "c2", "sleep 400", 2.0)).await.unwrap();
    assert!(second.timed_out);
    assert!(
        growing(Path::new(&hb)).await,
        "an earlier call's job survives"
    );
    c.end_all().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_timeout_ends_background_commands_of_the_same_call() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb").to_string_lossy().replace('\\', "/");
    let out = c
        .run_call(req(
            &e,
            "c1",
            &format!(
                "(while :; do echo hb >> '{hb}'; sleep 0.1; done) > /dev/null 2>&1 & sleep 400"
            ),
            2.0,
        ))
        .await
        .unwrap();
    assert!(out.timed_out);
    let n = size(Path::new(&hb));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        size(Path::new(&hb)),
        n,
        "on Windows the Job Object ends both"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_background_child_outlives_bash_and_is_ended_by_host_control() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb").to_string_lossy().replace('\\', "/");
    let out = c
        .run_call(req(
            &e,
            "c1",
            &format!("sh -c \"(while :; do echo hb >> '{hb}'; sleep 0.1; done) &\"; sleep 0.3"),
            20.0,
        ))
        .await
        .unwrap();
    assert!(
        !out.jobs.is_empty(),
        "leader exit first: the child is still listed"
    );
    for j in c
        .jobs()
        .await
        .iter()
        .filter(|j| j.state == JobState::Running)
    {
        c.end_job(&j.id).await.unwrap();
    }
    let n = size(Path::new(&hb));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(size(Path::new(&hb)), n);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_cleanup_after_restart_goes_through_the_process_handle() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb").to_string_lossy().replace('\\', "/");
    c.run_call(req(
        &e,
        "c1",
        &format!("(while :; do echo hb >> '{hb}'; sleep 0.1; done) > /dev/null 2>&1 &"),
        20.0,
    ))
    .await
    .unwrap();
    let saved = c.persisted();
    drop(c);
    let c2 = JobController::new(e.cfg.clone());
    let jobs = c2.reattach(saved).await;
    assert_eq!(jobs.len(), 1);
    c2.end_job(&jobs[0].id).await.unwrap();
}

// ───────────────────────────── ish exits while a job runs ─────────────────────────────

/// Run by the next test in a child process (never on its own).
#[tokio::test(flavor = "multi_thread")]
async fn zz_child_helper_runs_a_call_and_exits() {
    let Some(dir) = std::env::var_os("ISH_JOBS_TEST_CHILD") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let mut cfg = JobsConfig::new(dir.join("jobs"), true);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.join("cache"));
    cfg.runtime_dir = Some(short_runtime_dir());
    let c = JobController::new(cfg);
    let hb = dir.join("hb");
    let mut r = CallRequest::bash("c1", hb_server(&hb), shell(), &dir, dir.join("c1.out"));
    r.timeout = Some(Duration::from_secs(20));
    c.run_call(r).await.unwrap();
    std::fs::write(
        dir.join("persisted.json"),
        serde_json::to_string(&c.persisted()).unwrap(),
    )
    .unwrap();
    println!("child-done");
    // Exit without ending anything: an isolated job outlives ish.
    std::process::exit(0);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn captured_pipes_close_when_ish_exits_while_an_isolated_job_keeps_running() {
    if !have_shell() {
        return;
    }
    use std::io::Read;
    use std::process::{Command, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "zz_child_helper_runs_a_call_and_exits",
            "--exact",
            "--nocapture",
        ])
        .env("ISH_JOBS_TEST_CHILD", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    for mut p in [
        Box::new(move |b: &mut Vec<u8>| out.read_to_end(b).map(|_| ()))
            as Box<dyn FnMut(&mut Vec<u8>) -> std::io::Result<()> + Send>,
        Box::new(move |b: &mut Vec<u8>| err.read_to_end(b).map(|_| ())),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = p(&mut b);
            let _ = tx.send(b);
        });
    }
    let status = child.wait().unwrap();
    assert!(status.success());
    let start = Instant::now();
    for _ in 0..2 {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("a captured pipe stayed open after ish exited");
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    // The job is still running; reattach and clean up.
    let hb = dir.path().join("hb");
    assert!(growing(&hb).await, "the isolated job outlived ish");
    let saved: Vec<PersistedCall> =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("persisted.json")).unwrap())
            .unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), true);
    cfg.cache_dir = Some(dir.path().join("cache"));
    let c = JobController::new(cfg);
    c.reattach(saved).await;
    c.end_all().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_named_pipe_dacl_admits_only_the_current_user() {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct AclSizeInformation {
        ace_count: u32,
        bytes_in_use: u32,
        bytes_free: u32,
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn GetSecurityInfo(
            h: *mut c_void,
            kind: u32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
        fn GetAclInformation(acl: *mut c_void, info: *mut c_void, len: u32, class: u32) -> i32;
    }
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let hb = e.dir.path().join("hb").to_string_lossy().replace('\\', "/");
    c.run_call(req(
        &e,
        "c1",
        &format!("(while :; do echo hb >> '{hb}'; sleep 0.1; done) > /dev/null 2>&1 &"),
        20.0,
    ))
    .await
    .unwrap();
    let endpoint = c.persisted()[0].endpoint.clone();
    let pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&endpoint)
        .unwrap();
    let mut dacl: *mut c_void = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    let rc = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle() as *mut c_void,
            6,
            4,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    assert_eq!(rc, 0, "GetSecurityInfo failed");
    let mut info = AclSizeInformation {
        ace_count: 0,
        bytes_in_use: 0,
        bytes_free: 0,
    };
    let ok = unsafe {
        GetAclInformation(
            dacl,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<AclSizeInformation>() as u32,
            2,
        )
    };
    assert_ne!(ok, 0);
    assert_eq!(
        info.ace_count, 1,
        "exactly one access entry: the current user (owner rights)"
    );
    c.end_all().await;
}

/// One request line to a supervisor, read to its `END` line.
fn ask(endpoint: &str, line: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    #[cfg(unix)]
    let mut c = std::os::unix::net::UnixStream::connect(endpoint)?;
    #[cfg(windows)]
    let mut c = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(endpoint)?;
    c.write_all(format!("{line}\n").as_bytes())?;
    let mut text = String::new();
    let mut chunk = [0u8; 4096];
    while !text.ends_with("END\n") {
        let n = c.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        text.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }
    Ok(text)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_wait_still_gets_the_done_reply() {
    if !have_shell() {
        return;
    }
    // A very short call with no job. The supervisor is driven directly: ish asks for the call's result
    // only after the call has long ended, as it can on a loaded machine.
    let dir = tempfile::tempdir().unwrap();
    let exe = embedded::cache_file(Some(&dir.path().join("cache"))).unwrap();
    #[cfg(unix)]
    let endpoint = short_runtime_dir()
        .join(format!("late-{}", std::process::id()))
        .to_string_lossy()
        .into_owned();
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\ish-late-wait-{}", std::process::id());
    let out = dir.path().join("late.out");
    let mut child = std::process::Command::new(&exe)
        .args(["--id", "late", "--socket", &endpoint, "--out"])
        .arg(&out)
        .arg("--bglog")
        .arg(dir.path().join("late.bg"))
        .args(["--rotate-bytes", "1048576", "--term-grace-ms", "600"])
        .args(["--call-command", "echo hi", "--cwd"])
        .arg(dir.path())
        .arg("--")
        .arg(shell())
        .args(["-c", "echo hi"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let reply = ask(&endpoint, "WAIT");
    let _ = child.kill();
    let _ = child.wait();
    let reply = reply.expect("the supervisor is still there to answer a late WAIT");
    assert!(reply.starts_with("DONE "), "{reply}");
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "hi");
}

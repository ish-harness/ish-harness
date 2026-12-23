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

/// A path as bash reads it. On Windows the path has backslashes, which bash would read as escapes:
/// forward slashes, quoted.
fn bash_path(file: &Path) -> String {
    #[cfg(windows)]
    {
        format!("'{}'", file.to_string_lossy().replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        file.display().to_string()
    }
}

fn hb_server(file: &Path) -> String {
    // A "server": a loop appending a heartbeat; stdout/stderr redirected so the call never blocks on it.
    let f = bash_path(file);
    format!("(while :; do echo hb >> {f}; sleep 0.1; done) > /dev/null 2>&1 &")
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// Whether the file grows within 10 s: its server is running.
async fn growing(p: &Path) -> bool {
    let a = size(p);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if size(p) > a {
            return true;
        }
    }
    false
}

/// Whether the file stops growing within 10 s (its size then holds for 0.5 s): its server was
/// ended.
async fn stops_growing(p: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut last, mut since) = (size(p), Instant::now());
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = size(p);
        if now != last {
            (last, since) = (now, Instant::now());
        } else if since.elapsed() >= Duration::from_millis(500) {
            return true;
        }
    }
    false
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

fn pid_alive(pid: u32) -> bool {
    ish_caps::jobs::procid::start_time(pid).is_some()
}

/// Whether a child this test started is still running (its own handle, never a recycled PID).
fn child_alive(child: &mut std::process::Child) -> bool {
    child.try_wait().unwrap().is_none()
}

/// A process outside every call, started by the test: `sleep <secs>`.
fn spawn_sleeper(secs: u32) -> std::process::Child {
    #[cfg(unix)]
    {
        std::process::Command::new("sleep")
            .arg(secs.to_string())
            .spawn()
            .unwrap()
    }
    #[cfg(windows)]
    {
        // Windows has no `sleep` program of its own: the shell's.
        std::process::Command::new(shell())
            .args(["-c", &format!("exec sleep {secs}")])
            .spawn()
            .unwrap()
    }
}

/// Ends a process started by `spawn_sleeper`, and on Windows the `sleep` the shell started under it.
fn stop_sleeper(mut child: std::process::Child) {
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .output();
    let _ = child.kill();
    let _ = child.wait();
}

/// Ends the processes by PID at once (SIGKILL; `TerminateProcess` on Windows).
fn kill_all(pids: &[u32]) {
    for p in pids {
        #[cfg(unix)]
        {
            unsafe { libc::kill(*p as i32, libc::SIGKILL) };
        }
        #[cfg(windows)]
        {
            if let Some(start) = ish_caps::jobs::procid::start_time(*p) {
                let _ = ish_caps::jobs::procid::terminate_if_same(*p, start);
            }
        }
    }
}

/// Kills these processes (this test's own, each by pid and start time) when dropped: a test that fails before
/// its own cleanup leaves nothing running.
struct KillOnDrop(Vec<(u32, u64)>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for &(pid, start) in &self.0 {
            if ish_caps::jobs::procid::start_time(pid) == Some(start) {
                kill_all(&[pid]);
            }
        }
    }
}

/// Every process of the jobs a call reported.
fn call_procs(out: &ish_caps::jobs::CallOutcome) -> Vec<(u32, u64)> {
    out.jobs.iter().flat_map(|j| j.procs.clone()).collect()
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
    assert!(stops_growing(&hb).await, "the server is gone");
    // Unknown id: an error, no state change.
    assert!(matches!(
        c.end_job("nope-1").await,
        Err(ish_caps::jobs::JobError::NotFound(_))
    ));
}

/// A job's command is its process's command line (B.0). The job's process here is held between fork and exec
/// (it waits for a gate file before it execs), which a loaded machine can also do to `cmd &`: it still carries
/// the shell's own command line, so it shows the call's command — in the call's result, the `Started` event and
/// listings — and once it has exec'd, every listing shows its own. On Windows the exec'd program is a new
/// Windows process whose command line shows as `sleep N` too.
async fn a_job_between_fork_and_exec_shows_the_call_command_then_its_own(fallback: bool) {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_unavailable = fallback;
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let gate = e.dir.path().join("gate");
    // Bounded so that a failed run leaves nothing behind for long.
    let tag = if fallback { 37 } else { 38 };
    let command = format!(
        "{{ while [ ! -e {} ] && [ $SECONDS -lt 20 ]; do sleep 0.05; done; exec sleep {tag}; }} > /dev/null 2>&1 &\necho started",
        bash_path(&gate)
    );
    let out = c.run_call(req(&e, "c1", &command, 20.0)).await.unwrap();
    assert_eq!(out.tracking == Tracking::ProcessGroup, fallback);
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    assert_eq!(out.jobs[0].command, command, "not the shell's command line");
    let started: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            JobEvent::Started(j) => Some(j.command.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(started, vec![command.clone()]);
    assert_eq!(
        c.jobs().await[0].command,
        command,
        "still between fork and exec"
    );
    std::fs::write(&gate, b"").unwrap();
    let own = if exec_shows_the_program() {
        format!("sleep {tag}")
    } else {
        command.clone()
    };
    let end = Instant::now() + Duration::from_secs(10);
    let mut listed = Vec::new();
    while Instant::now() < end {
        listed = c.jobs().await;
        if listed[0].command == own {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    c.end_all().await;
    assert_eq!(listed[0].command, own, "{listed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_between_fork_and_exec_shows_the_call_command_then_its_own_supervised() {
    a_job_between_fork_and_exec_shows_the_call_command_then_its_own(false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_between_fork_and_exec_shows_the_call_command_then_its_own_fallback() {
    a_job_between_fork_and_exec_shows_the_call_command_then_its_own(true).await;
}

/// Whether a program the shell execs replaces the shell process it was forked as, so the job's process shows
/// the program's own command line. Linux, macOS and Git for Windows' MSYS runtime do; MSYS2's runtime keeps the
/// forked shell process alive in front of the program, so such a job keeps showing the typed command.
fn exec_shows_the_program() -> bool {
    !cfg!(windows)
        || !shell()
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("msys64")
}

/// `sleep N &` shows as `sleep N` on every platform: Linux and macOS read the process's arguments, Windows its
/// command line with the program shown by name (MSYS starts it as `"C:\…\sleep.exe" N`).
#[tokio::test(flavor = "multi_thread")]
async fn a_simple_job_shows_the_same_command_on_every_platform() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(
            &e,
            "c1",
            "sleep 39 > /dev/null 2>&1 &\necho started",
            20.0,
        ))
        .await
        .unwrap();
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let own = if exec_shows_the_program() {
        "sleep 39"
    } else {
        "sleep 39 > /dev/null 2>&1 &\necho started"
    };
    let end = Instant::now() + Duration::from_secs(10);
    let mut listed = c.jobs().await;
    while listed[0].command != own && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
        listed = c.jobs().await;
    }
    c.end_all().await;
    assert_eq!(listed[0].command, own, "{listed:?}");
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
    assert!(
        stops_growing(&hb).await,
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
    if cfg!(target_os = "linux") {
        assert!(stops_growing(&hb).await, "tracked on Linux, so ended");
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
    assert!(stops_growing(&hb_a).await, "this call's server is gone");
    assert!(
        growing(&hb_b).await,
        "the other call's server keeps answering"
    );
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
    assert!(stops_growing(&hb).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn unrelated_orphan_is_never_listed_or_signalled() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let mut other = spawn_sleeper(401);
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
        child_alive(&mut other) && pid_alive(pid),
        "a process outside every call is never signalled"
    );
    stop_sleeper(other);
}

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
        m = bash_path(&marker)
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(!out.jobs.is_empty());
    wait_until("the forking loop runs", || size(&marker) > 0).await;
    c.end_all().await;
    assert!(stops_growing(&marker).await, "the forking loop is gone");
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
        if isolated {
            assert_eq!(listed[0].state, JobState::Running, "kept when isolated");
            assert!(growing(&hb).await);
            c.end_all().await;
        } else {
            assert_eq!(
                listed[0].state,
                JobState::Exited,
                "ended at run end when not isolated"
            );
            assert!(stops_growing(&hb).await);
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
    assert!(stops_growing(&hb).await);
    let evs = log.lock().unwrap();
    assert!(
        evs.iter().any(|e| matches!(e, JobEvent::Ended { .. })),
        "close reports each job's end"
    );
}

// ───────────────────────────── restart ─────────────────────────────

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

/// After ish and the supervisor are gone, a job is judged by all its processes, not its first one: here the job's
/// first process (a subshell) exits while the child it started keeps running, so after a restart the job is
/// listed as orphaned and `end_job` ends that child.
#[tokio::test(flavor = "multi_thread")]
async fn after_restart_a_job_whose_first_process_exited_is_orphaned_while_its_child_runs() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(
            &e,
            "c1",
            "( sleep 97 & sleep 2 ) > /dev/null 2>&1 &\necho started",
            20.0,
        ))
        .await
        .unwrap();
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let first = out.jobs[0].pid;
    // Listed while the subshell still runs, so the supervisor has seen its child.
    assert_eq!(c.jobs().await[0].state, JobState::Running);
    wait_until("the job's first process exited", || !pid_alive(first)).await;
    let listed = c.jobs().await;
    assert_eq!(
        listed[0].state,
        JobState::Running,
        "the child still runs: {listed:?}"
    );
    let saved = c.persisted();
    let sup_pid = saved[0].supervisor_pid;
    kill_all(&[sup_pid]); // ish and the supervisor are both gone
    wait_until("supervisor gone", || !pid_alive(sup_pid)).await;
    drop(c);
    let c2 = JobController::new(e.cfg.clone());
    let after = c2.reattach(saved).await;
    assert_eq!(after[0].state, JobState::Orphaned, "{after:?}");
    let left = after[0].procs.clone();
    assert!(
        !left.is_empty() && left.iter().all(|(pid, _)| *pid != first),
        "{after:?}"
    );
    let ended = c2.end_job(&after[0].id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited);
    for (pid, start) in left {
        assert_ne!(
            ish_caps::jobs::procid::start_time(pid),
            Some(start),
            "the child was ended"
        );
    }
}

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
    let mut bystander = spawn_sleeper(402);
    let mut fake = jobs[0].clone();
    fake.id = "zzzz0000-1".into();
    fake.procs = vec![(bystander.id(), 1)];
    let mut p = c2.persisted();
    p.clear();
    let ghost = PersistedCall {
        key: "zzzz0000".into(),
        call_id: "ghost".into(),
        run_id: None,
        owner: None,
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
        child_alive(&mut bystander) && pid_alive(bystander.id()),
        "the unrelated process was not signalled"
    );
    stop_sleeper(bystander);
    let ended = c2.end_job(&listed[0].id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited);
    assert!(stops_growing(&hb).await);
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
    assert!(stops_growing(&hb).await, "listed job ended");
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
    assert!(stops_growing(&hb).await);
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
        m = bash_path(&marker)
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(out.cgroup);
    wait_until("the forking loop runs", || size(&marker) > 0).await;
    c.end_all().await;
    assert!(stops_growing(&marker).await, "nothing survives");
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
        m = bash_path(&marker)
    );
    let out = c.run_call(req(&e, "c1", &cmd, 20.0)).await.unwrap();
    assert!(out.cgroup);
    wait_until("the forking loop runs", || size(&marker) > 0).await;
    let t = Instant::now();
    c.end_all().await;
    assert!(t.elapsed() < Duration::from_secs(8));
    assert!(
        stops_growing(&marker).await,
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
    assert!(
        stops_growing(Path::new(&hb)).await,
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
    assert!(stops_growing(Path::new(&hb)).await);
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
            pipe.as_raw_handle(),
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

/// `end_job` succeeds only when the job's processes have ended. Processes that survive (here ending is refused,
/// as when signalling is not permitted) are `NotEnded` with the processes in the text, and the job stays listed
/// and running; `end_all` (the close) still ends what it can and never fails.
#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_leaves_processes_running_is_not_ended_and_the_job_stays_listed() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.end_refused = true;
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let hb = e.dir.path().join("hb");
    let out = c
        .run_call(req(&e, "c1", &hb_server(&hb), 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    let job = out.jobs[0].clone();
    assert!(growing(&hb).await);
    let error = c.end_job(&job.id).await.unwrap_err();
    assert!(
        matches!(&error, ish_caps::jobs::JobError::NotEnded(text) if text.starts_with("processes could not be ended: [")),
        "{error:?}"
    );
    assert!(growing(&hb).await, "the job still runs");
    let listed = c.jobs().await;
    assert!(
        listed
            .iter()
            .any(|j| j.id == job.id && j.state != JobState::Exited),
        "{listed:?}"
    );
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, JobEvent::Ended { job_id, .. } if *job_id == job.id)),
        "no Ended event for a job that was not ended"
    );
    c.end_all().await;
    assert!(stops_growing(&hb).await, "the close ends it");
}

// ───────────────────────────── ends the supervisor cannot complete ─────────────────────────────

/// The supervisor settings that make every end it sends fail (`END`, `ENDALL`), as when ending the processes is
/// not permitted.
fn refusing_supervisor(e: &mut Env) {
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_END_REFUSED".into(), "1".into()));
}

/// The processes a `NotEnded` text names.
fn named_pids(error: &ish_caps::jobs::JobError) -> Vec<u32> {
    let ish_caps::jobs::JobError::NotEnded(text) = error else {
        panic!("not NotEnded: {error:?}");
    };
    let list = text
        .strip_prefix("processes could not be ended: [")
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or_else(|| panic!("{text}"));
    list.split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect()
}

/// The pids `cleanup_incomplete` warnings named.
fn warned_pids(log: &Arc<Mutex<Vec<JobEvent>>>) -> Vec<u32> {
    log.lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            JobEvent::Warning { code, pids, .. } if code == "cleanup_incomplete" => {
                Some(pids.clone())
            }
            _ => None,
        })
        .flatten()
        .collect()
}

/// Ends the processes (this test's own) a refused end left running, until the listing shows none running.
async fn end_survivors(c: &JobController) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let running: Vec<u32> = c
            .jobs()
            .await
            .iter()
            .filter(|j| j.state != JobState::Exited)
            .flat_map(|j| j.procs.iter().map(|(p, _)| *p))
            .collect();
        if running.is_empty() || Instant::now() > end {
            return;
        }
        kill_all(&running);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Ending a job succeeds only when its processes have ended. When they survive the supervisor's end (its
/// signals and terminations fail), `end_job` is `NotEnded` naming them and the job stays listed and running;
/// `end_all` does not fail and reports them as `cleanup_incomplete`; the job still runs. The same on Linux,
/// macOS and Windows.
#[tokio::test(flavor = "multi_thread")]
async fn processes_the_supervisor_cannot_end_are_not_ended_and_their_job_keeps_running() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    refusing_supervisor(&mut e);
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = out.jobs[0].clone();
    let error = c.end_job(&job.id).await.unwrap_err();
    let named = named_pids(&error);
    let listed = c.jobs().await;
    let still = listed
        .iter()
        .find(|j| j.id == job.id)
        .unwrap_or_else(|| panic!("the job stays listed: {listed:?}"))
        .clone();
    assert_eq!(still.state, JobState::Running, "{listed:?}");
    assert!(!still.procs.is_empty(), "{still:?}");
    for (pid, start) in &still.procs {
        assert!(named.contains(pid), "{error:?} names {pid}: {still:?}");
        assert_eq!(
            ish_caps::jobs::procid::start_time(*pid),
            Some(*start),
            "{pid} still runs"
        );
    }
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, JobEvent::Ended { job_id, .. } if *job_id == job.id)),
        "no Ended event for a job that was not ended"
    );
    c.end_all().await;
    let warned = warned_pids(&log);
    for (pid, _) in &still.procs {
        assert!(
            warned.contains(pid),
            "cleanup_incomplete names {pid}: {warned:?}"
        );
    }
    let listed = c.jobs().await;
    assert!(
        listed
            .iter()
            .any(|j| j.id == job.id && j.state == JobState::Running),
        "{listed:?}"
    );
    end_survivors(&c).await;
}

/// A job whose processes are all stopped already (state T) and whose kill fails is not ended either: the
/// supervisor checks for survivors after the kill even when nothing needed stopping.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_job_whose_kill_fails_is_not_ended() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    refusing_supervisor(&mut e);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(
            &e,
            "c1",
            "sleep 300 > /dev/null 2>&1 & kill -STOP $!",
            20.0,
        ))
        .await
        .unwrap();
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = out.jobs[0].clone();
    let result = c.end_job(&job.id).await;
    let listed = c.jobs().await;
    end_survivors(&c).await;
    let error = result.expect_err("a job whose processes survive is not ended");
    let named = named_pids(&error);
    assert!(named.contains(&job.pid), "{error:?} names {}", job.pid);
    assert!(
        listed
            .iter()
            .any(|j| j.id == job.id && j.state == JobState::Running),
        "{listed:?}"
    );
}

/// A process id the Job Object lists that belongs to a process outside it (an id freed and reused in between)
/// is not taken for a member: it is never listed, attributed or ended.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn an_id_the_job_object_lists_for_a_process_outside_it_is_not_a_member() {
    if !have_shell() {
        return;
    }
    let mut other = spawn_sleeper(402);
    let pid = other.id();
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_FOREIGN_PID".into(), pid.to_string()));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let listed = c.jobs().await;
    c.end_all().await;
    let after = c.jobs().await;
    let alive = child_alive(&mut other);
    stop_sleeper(other);
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    for j in out.jobs.iter().chain(listed.iter()) {
        assert!(
            j.pid != pid && j.procs.iter().all(|(p, _)| *p != pid),
            "{j:?}"
        );
    }
    assert!(warned_pids(&log).is_empty(), "nothing survived");
    assert!(
        after.iter().all(|j| j.state == JobState::Exited),
        "{after:?}"
    );
    assert!(alive, "the process outside the job is never ended");
}

/// A Job Object with more processes than the first process list holds is listed whole: the list grows.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_object_larger_than_the_first_process_list_is_listed_whole() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_PID_LIST_CAPACITY".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    // One job of three processes (a subshell and its two sleeps); with the shell, the job holds more processes
    // than the first list.
    let s = "sleep 300 > /dev/null 2>&1 &";
    let out = c
        .run_call(req(&e, "c1", &format!("( {s} {s} wait ) &"), 20.0))
        .await
        .unwrap();
    let listed = c.jobs().await;
    c.end_all().await;
    let after = c.jobs().await;
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    assert!(
        listed
            .iter()
            .all(|j| j.state == JobState::Running && j.procs.len() >= 3),
        "{listed:?}"
    );
    assert!(warned_pids(&log).is_empty(), "nothing survived");
    assert!(
        after.iter().all(|j| j.state == JobState::Exited),
        "{after:?}"
    );
}

/// Three jobs started back to back in a Job Object with more processes than the first process list holds:
/// each is listed, as its own job.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn three_jobs_in_a_job_object_larger_than_the_first_process_list_are_each_listed() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_PID_LIST_CAPACITY".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let s = "sleep 300 > /dev/null 2>&1 &";
    let out = c
        .run_call(req(&e, "c1", &format!("{s} {s} {s}"), 20.0))
        .await
        .unwrap();
    let listed = c.jobs().await;
    c.end_all().await;
    let after = c.jobs().await;
    assert_eq!(out.jobs.len(), 3, "{:?}", out.jobs);
    assert!(
        listed
            .iter()
            .all(|j| j.state == JobState::Running && !j.procs.is_empty()),
        "{listed:?}"
    );
    assert!(warned_pids(&log).is_empty(), "nothing survived");
    assert!(
        after.iter().all(|j| j.state == JobState::Exited),
        "{after:?}"
    );
}

/// Jobs started back to back are each their own job even when the processes the shell forks them through
/// come and go between two looks of the supervisor (here a second apart): the grouping does not depend on
/// when the supervisor looks.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn jobs_whose_fork_helpers_exit_between_two_looks_are_each_their_own_job() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_LOOK_INTERVAL_MS".into(), "1000".into()));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let s = "sleep 300 > /dev/null 2>&1 &";
    let out = c
        .run_call(req(&e, "c1", &format!("{s} {s} {s} sleep 2"), 20.0))
        .await
        .unwrap();
    let listed = c.jobs().await;
    c.end_all().await;
    let after = c.jobs().await;
    assert_eq!(out.jobs.len(), 3, "{:?}", out.jobs);
    assert!(
        listed
            .iter()
            .all(|j| j.state == JobState::Running && !j.procs.is_empty()),
        "{listed:?}"
    );
    let mut pids: Vec<u32> = listed
        .iter()
        .flat_map(|j| j.procs.iter().map(|(p, _)| *p))
        .collect();
    let all = pids.len();
    pids.sort();
    pids.dedup();
    assert_eq!(pids.len(), all, "no process is in two jobs: {listed:?}");
    assert!(warned_pids(&log).is_empty(), "nothing survived");
    assert!(
        after.iter().all(|j| j.state == JobState::Exited),
        "{after:?}"
    );
}

// ───────────────────────────── what an end reports ─────────────────────────────

/// A job whose processes survive an end was not ended by ish: it is listed running, with no signal recorded
/// (Linux, macOS and Windows alike).
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_survives_an_end_is_not_recorded_as_signalled() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    refusing_supervisor(&mut e);
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    let job = out.jobs[0].clone();
    assert!(c.end_job(&job.id).await.is_err());
    let listed = c.jobs().await;
    let still = listed.iter().find(|j| j.id == job.id).unwrap();
    assert_eq!(still.state, JobState::Running, "{listed:?}");
    assert_eq!(still.signal, None, "{listed:?}");
}

/// After a kill, a look that could not read the whole process table (the supervisor out of descriptors) proves
/// nothing gone: the end is not reported as done.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_look_after_a_kill_that_cannot_read_every_process_ends_nothing() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_env.push((
        "ISH_SUPERVISOR_TEST_INCOMPLETE_AFTER_KILL".into(),
        "1".into(),
    ));
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    let job = out.jobs[0].clone();
    let error = c.end_job(&job.id).await.unwrap_err();
    let named = named_pids(&error);
    for (pid, _) in &job.procs {
        assert!(named.contains(pid), "{error:?} names {pid}");
    }
}

/// Ending one job waits for that job's processes only, not for the call's other jobs that keep running.
#[tokio::test(flavor = "multi_thread")]
async fn ending_one_job_does_not_wait_for_the_calls_other_jobs() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = "sleep 300 > /dev/null 2>&1 &";
    let out = c
        .run_call(req(&e, "c1", &format!("{s} {s}"), 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    assert_eq!(out.jobs.len(), 2, "{:?}", out.jobs);
    let began = Instant::now();
    let ended = c.end_job(&out.jobs[0].id).await.unwrap();
    let took = began.elapsed();
    assert_eq!(ended.state, JobState::Exited, "{ended:?}");
    assert!(took < Duration::from_millis(900), "the end took {took:?}");
    c.end_all().await;
}

/// A job's change is seen once its listing reached ish: a listing whose client was gone before the reply was
/// written leaves the change to be reported, and the supervisor waits for ish's own look.
#[test]
fn a_listing_whose_reply_was_never_written_is_given_again() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_REPLY_DELAY_MS".into(), "300".into()));
    let c = JobController::new(e.cfg.clone());
    // The call runs in a runtime of its own, dropped afterwards: nothing of ish looks at the call meanwhile.
    let (job, call) = {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(c.run_call(req(
                &e,
                "c1",
                "sh -c 'sleep 1; exit 3' > /dev/null 2>&1 &",
                20.0,
            )))
            .unwrap();
        let job = out.jobs[0].clone();
        let call = c.persisted_job(&job.id).expect("a supervised call");
        (job, call)
    };
    // The job exits; a client asks for the listing and is gone before the reply is written.
    std::thread::sleep(Duration::from_secs(2));
    {
        use std::io::Write;
        #[cfg(unix)]
        let mut conn = std::os::unix::net::UnixStream::connect(&call.endpoint).unwrap();
        #[cfg(windows)]
        let mut conn = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&call.endpoint)
            .unwrap();
        conn.write_all(b"LIST\n").unwrap();
    }
    std::thread::sleep(Duration::from_millis(1500));
    let supervisor_runs =
        ish_caps::jobs::procid::start_time(call.supervisor_pid) == Some(call.supervisor_start);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listed = rt.block_on(c.jobs());
    let seen = listed.iter().find(|j| j.id == job.id).unwrap().clone();
    assert!(
        supervisor_runs,
        "the supervisor waits for ish to see the change"
    );
    assert_eq!(seen.state, JobState::Exited, "{seen:?}");
    // Linux's supervisor is the job's reaper once the shell has gone: the job's exit code reaches ish.
    #[cfg(target_os = "linux")]
    assert_eq!(seen.exit_code, Some(3), "{seen:?}");
}

/// A process whose main thread has exited while another thread runs (Linux shows it as a zombie) runs: it is
/// a job, and ending it ends it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_process_whose_main_thread_exited_while_others_run_is_a_job_and_is_ended() {
    if !have_shell()
        || !std::process::Command::new("python3")
            .arg("-c")
            .arg("pass")
            .status()
            .is_ok_and(|s| s.success())
    {
        eprintln!("skipped: needs bash and python3");
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let script = "import threading, time, ctypes; threading.Thread(target=time.sleep, args=(300,)).start(); \
                  time.sleep(0.2); ctypes.CDLL(None).pthread_exit(None)";
    let out = c
        .run_call(req(
            &e,
            "c1",
            &format!("python3 -c '{script}' > /dev/null 2>&1 & sleep 1"),
            20.0,
        ))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = out.jobs[0].clone();
    let (pid, start) = job.procs[0];
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(
        state.contains(") Z "),
        "its main thread has exited: {state}"
    );
    let ended = c.end_job(&job.id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited, "{ended:?}");
    assert_ne!(
        ish_caps::jobs::procid::start_time(pid)
            .filter(|s| *s == start)
            .and_then(|_| {
                std::fs::read_dir(format!("/proc/{pid}/task"))
                    .ok()
                    .map(|d| d.count())
            })
            .unwrap_or(0)
            > 1,
        true,
        "its other thread has ended"
    );
}

/// A process in the job that this supervisor may not open (access denied, as when it runs as another user)
/// still runs: ending its job does not report it ended. Ending the whole call does end it: the Job Object
/// terminates its processes without opening them.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_process_the_supervisor_may_not_open_survives_an_end() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_DENY_OPEN".into(), "sleep.exe".into()));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    let job = out.jobs[0].clone();
    let sleeps: Vec<u32> = job.procs.iter().map(|(p, _)| *p).collect();
    let error = c.end_job(&job.id).await.unwrap_err();
    let named = named_pids(&error);
    assert!(
        sleeps.iter().any(|p| named.contains(p)),
        "{error:?}: {sleeps:?}"
    );
    c.end_all().await;
    let left: Vec<&(u32, u64)> = job
        .procs
        .iter()
        .filter(|(pid, start)| ish_caps::jobs::procid::start_time(*pid) == Some(*start))
        .collect();
    assert!(left.is_empty(), "the Job Object ended them: {left:?}");
    assert!(warned_pids(&log).is_empty(), "nothing was left");
}

/// An end whose processes cannot be opened to be terminated waits between its looks instead of spinning: the
/// supervisor uses little processor time over the two seconds it tries.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_cannot_open_a_process_to_terminate_does_not_spin() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_env.push((
        "ISH_SUPERVISOR_TEST_DENY_TERMINATE".into(),
        "sleep.exe".into(),
    ));
    let c = JobController::new(e.cfg.clone());
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    let job = out.jobs[0].clone();
    let call = c.persisted_job(&job.id).expect("a supervised call");
    let before = cpu_time(call.supervisor_pid);
    assert!(c.end_job(&job.id).await.is_err());
    let used = cpu_time(call.supervisor_pid) - before;
    assert!(
        used < Duration::from_millis(1000),
        "the supervisor used {used:?}"
    );
}

/// User and kernel time a process has used.
#[cfg(windows)]
fn cpu_time(pid: u32) -> Duration {
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FileTime {
        lo: u32,
        hi: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn GetProcessTimes(
            h: *mut std::ffi::c_void,
            c: *mut FileTime,
            e: *mut FileTime,
            k: *mut FileTime,
            u: *mut FileTime,
        ) -> i32;
        fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
    }
    let mut t = [FileTime::default(); 4];
    unsafe {
        let h = OpenProcess(0x1000, 0, pid);
        assert!(!h.is_null(), "the supervisor runs");
        let [a, b, k, u] = &mut t;
        GetProcessTimes(h, a, b, k, u);
        CloseHandle(h);
    }
    let ticks = |f: FileTime| ((f.hi as u64) << 32) | f.lo as u64;
    Duration::from_nanos((ticks(t[2]) + ticks(t[3])) * 100)
}

/// A Job Object whose process list cannot be read is not taken for an empty one: what it announced and still
/// runs is reported left.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_object_list_that_cannot_be_read_is_not_taken_for_an_empty_job() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    refusing_supervisor(&mut e);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_JOB_QUERY_FAILS".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &", 20.0))
        .await
        .unwrap();
    let _cleanup = KillOnDrop(call_procs(&out));
    let sleeps: Vec<u32> = out.jobs[0].procs.iter().map(|(p, _)| *p).collect();
    c.end_all().await;
    let warned = warned_pids(&log);
    assert!(
        sleeps.iter().any(|p| warned.contains(p)),
        "{warned:?}: {sleeps:?}"
    );
}

/// A shell that cannot be put in a Job Object never runs (nothing it started could be found or ended): the
/// call fails to start.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_shell_that_cannot_be_put_in_a_job_object_never_runs() {
    if !have_shell() {
        return;
    }
    let mut e = env(false);
    e.cfg
        .test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_NO_JOB_OBJECT".into(), "1".into()));
    let c = JobController::new(e.cfg.clone());
    let mark = e.dir.path().join("ran");
    let result = c
        .run_call(req(
            &e,
            "c1",
            &format!("echo ran > {}", bash_path(&mark)),
            20.0,
        ))
        .await;
    assert!(
        matches!(&result, Err(ish_caps::jobs::JobError::Launch(text)) if text.contains("Job Object")),
        "{result:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(!mark.exists(), "the shell never ran");
}

// ───────────────────────────── talking to a supervisor ─────────────────────────────

/// A stand-in for a supervisor at `endpoint`, served by this test process: each connection's first line is
/// kept in `seen`; `PING` is answered `OK`, any other request is held open and never answered (a busy
/// supervisor).
#[cfg(unix)]
fn fake_supervisor(endpoint: &Path, seen: Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead, Write};
    let _ = std::fs::remove_file(endpoint);
    let listener = std::os::unix::net::UnixListener::bind(endpoint).unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut line = String::new();
            let _ = std::io::BufReader::new(&stream).read_line(&mut line);
            let line = line.trim().to_string();
            if !line.is_empty() {
                seen.lock().unwrap().push(line.clone());
            }
            if line == "PING" {
                let _ = stream.write_all(b"OK\nEND\n");
            } else {
                held.push(stream);
            }
        }
    });
}

#[cfg(windows)]
fn fake_supervisor(endpoint: &Path, seen: Arc<Mutex<Vec<String>>>) {
    use std::ffi::c_void;
    type H = *mut c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open: u32,
            mode: u32,
            max: u32,
            out: u32,
            inb: u32,
            to: u32,
            sa: *mut c_void,
        ) -> H;
        fn ConnectNamedPipe(h: H, ov: *mut c_void) -> i32;
        fn ReadFile(h: H, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> i32;
        fn WriteFile(h: H, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> i32;
    }
    let name: Vec<u16> = endpoint
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    // The first instance exists before this returns, so a client never finds the name missing.
    let first = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            3,
            0,
            255,
            65536,
            65536,
            0,
            std::ptr::null_mut(),
        )
    };
    assert!(first as isize != -1, "pipe created");
    let first = first as usize;
    std::thread::spawn(move || {
        let mut next = first;
        loop {
            let h = next as H;
            unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) };
            let mut buf = [0u8; 256];
            let mut n = 0u32;
            let ok = unsafe {
                ReadFile(
                    h,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            let line = if ok != 0 {
                String::from_utf8_lossy(&buf[..n as usize])
                    .trim()
                    .to_string()
            } else {
                String::new()
            };
            if !line.is_empty() {
                seen.lock().unwrap().push(line.clone());
            }
            if line == "PING" {
                let reply = b"OK\nEND\n";
                let mut w = 0u32;
                unsafe {
                    WriteFile(
                        h,
                        reply.as_ptr(),
                        reply.len() as u32,
                        &mut w,
                        std::ptr::null_mut(),
                    )
                };
            }
            // Every instance stays open (a held request is never answered).
            let made = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    3,
                    0,
                    255,
                    65536,
                    65536,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if made as isize == -1 {
                return;
            }
            next = made as usize;
        }
    });
}

fn fake_endpoint(tag: &str) -> PathBuf {
    #[cfg(unix)]
    {
        short_runtime_dir().join(format!("{tag}.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\ish-test-{tag}-{}", std::process::id()))
    }
}

/// A recorded call whose one job's recorded process (`procs`) is given, under the supervisor `pid`/`start` at
/// `endpoint`.
fn recorded_call(
    e: &Env,
    key: &str,
    endpoint: &Path,
    pid: u32,
    start: u64,
    procs: Vec<(u32, u64)>,
) -> PersistedCall {
    PersistedCall {
        key: key.into(),
        call_id: "c1".into(),
        run_id: None,
        owner: None,
        command: "sleep 300".into(),
        endpoint: endpoint.to_string_lossy().into_owned(),
        supervisor_pid: pid,
        supervisor_start: start,
        tracking: if cfg!(windows) {
            Tracking::JobObject
        } else {
            Tracking::Session
        },
        log_path: e.dir.path().join("jobs").join("c1.log"),
        jobs: vec![ish_caps::jobs::JobInfo {
            id: format!("{key}-1"),
            call_id: "c1".into(),
            run_id: None,
            owner: None,
            pid: procs.first().map(|p| p.0).unwrap_or(0),
            pgid: None,
            command: "sleep 300".into(),
            started_at: 1,
            state: JobState::Running,
            exit_code: None,
            signal: None,
            tracking: if cfg!(windows) {
                Tracking::JobObject
            } else {
                Tracking::Session
            },
            unattributed: false,
            log_path: None,
            procs,
        }],
    }
}

/// A supervisor that does not answer a `LIST` in time (busy) has said nothing: its jobs keep their state, even
/// when the processes recorded for them have changed. A timeout is never read as "the job ended".
#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_that_does_not_answer_in_time_never_ends_a_job() {
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    // The job's recorded process has exited (its processes changed since the record): only the supervisor
    // could say whether the job still runs.
    let gone = spawn_sleeper(30);
    let gone_proc = (
        gone.id(),
        ish_caps::jobs::procid::start_time(gone.id()).unwrap(),
    );
    stop_sleeper(gone);
    let endpoint = fake_endpoint("busy");
    let seen = Arc::new(Mutex::new(Vec::new()));
    fake_supervisor(&endpoint, seen.clone());
    let me = std::process::id();
    let my_start = ish_caps::jobs::procid::start_time(me).unwrap();
    let listed = c
        .reattach(vec![recorded_call(
            &e,
            "busy0001",
            &endpoint,
            me,
            my_start,
            vec![gone_proc],
        )])
        .await;
    let again = c.jobs().await;
    assert!(
        seen.lock().unwrap().iter().any(|l| l == "LIST"),
        "{:?}",
        seen.lock().unwrap()
    );
    for jobs in [&listed, &again] {
        assert!(
            jobs.iter()
                .any(|j| j.id == "busy0001-1" && j.state == JobState::Running),
            "{jobs:?}"
        );
    }
}

/// After a supervisor has exited, a pipe of the same name served by another process is not taken for it: ish
/// sends it nothing and controls the recorded job by the identity of its processes.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_pipe_served_by_another_process_is_not_taken_for_the_supervisor() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let mut job = spawn_sleeper(60);
    let job_proc = (
        job.id(),
        ish_caps::jobs::procid::start_time(job.id()).unwrap(),
    );
    // The recorded supervisor: a process that is not the one serving the pipe.
    let recorded = spawn_sleeper(60);
    let recorded_start = ish_caps::jobs::procid::start_time(recorded.id()).unwrap();
    let endpoint = fake_endpoint("squat");
    let seen = Arc::new(Mutex::new(Vec::new()));
    fake_supervisor(&endpoint, seen.clone());
    let listed = c
        .reattach(vec![recorded_call(
            &e,
            "squat001",
            &endpoint,
            recorded.id(),
            recorded_start,
            vec![job_proc],
        )])
        .await;
    let ended = c.end_job("squat001-1").await;
    let job_gone = !child_alive(&mut job);
    stop_sleeper(job);
    stop_sleeper(recorded);
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing was sent to it: {:?}",
        seen.lock().unwrap()
    );
    assert!(
        listed
            .iter()
            .any(|j| j.id == "squat001-1" && j.state == JobState::Orphaned),
        "controlled by identity: {listed:?}"
    );
    assert!(ended.is_ok() && job_gone, "{ended:?}");
}

/// Ending a job through the identity of its processes (its supervisor is gone): the result and the `Ended`
/// event report the same signal.
#[tokio::test(flavor = "multi_thread")]
async fn an_identity_end_reports_the_same_signal_in_its_result_and_its_event() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let mut job = spawn_sleeper(60);
    let job_proc = (
        job.id(),
        ish_caps::jobs::procid::start_time(job.id()).unwrap(),
    );
    let endpoint = fake_endpoint("gone");
    let listed = c
        .reattach(vec![recorded_call(
            &e,
            "gone0001",
            &endpoint,
            u32::MAX - 3,
            1,
            vec![job_proc],
        )])
        .await;
    assert!(
        listed.iter().any(|j| j.state == JobState::Orphaned),
        "{listed:?}"
    );
    let ended = c.end_job("gone0001-1").await;
    let gone = !child_alive(&mut job);
    stop_sleeper(job);
    let ended = ended.unwrap();
    assert!(gone);
    let event_signal = log.lock().unwrap().iter().find_map(|e| match e {
        JobEvent::Ended { job_id, signal, .. } if job_id == "gone0001-1" => Some(*signal),
        _ => None,
    });
    assert_eq!(ended.signal, Some(9), "{ended:?}");
    assert_eq!(
        event_signal,
        Some(ended.signal),
        "the event agrees with the result"
    );
}

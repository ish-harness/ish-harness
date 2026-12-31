//! A `bash` call whose future is dropped before it returns (the run was cancelled, the caller's own timeout, a
//! panic) is cancelled at its supervisor as a timeout would cancel it: the call's own process group (its
//! foreground command and its `&` commands) is stopped; a process that left the group survives as a job that
//! is listed and can be ended (Linux; on macOS such a process is untracked, on Windows the call's Job Object
//! ends every process). End-all, a run's end and session close also reach a call that never returned.
//!
//! Every process a case starts is checked by pid and start time and killed by the case's guard if a failure
//! leaves it behind.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[cfg(target_os = "linux")]
use ish_caps::jobs::JobEvent;
use ish_caps::jobs::{procid, CallRequest, JobController, JobState, JobsConfig};
use std::future::Future;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn shell() -> PathBuf {
    ish_caps::shell::resolve_shell()
}

/// CI always has bash: a missing one fails there instead of skipping.
fn have_shell() -> bool {
    let s = shell();
    let found = s.is_file() && s.to_string_lossy().contains("bash");
    assert!(found || std::env::var_os("CI").is_none(), "bash is missing");
    found
}

/// Linux CI always has perl (for `setsid(2)`): a missing one fails there instead of skipping.
#[cfg(target_os = "linux")]
fn have_perl() -> bool {
    let found = std::process::Command::new("perl")
        .args(["-e", "1"])
        .status()
        .is_ok_and(|s| s.success());
    assert!(found || std::env::var_os("CI").is_none(), "perl is missing");
    found
}

struct Env {
    /// The supervisors' sockets: in /tmp, since a socket's path has to be short and macOS temp paths are long.
    #[cfg(unix)]
    _short: tempfile::TempDir,
    dir: tempfile::TempDir,
    cfg: JobsConfig,
}

fn env(isolated: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), isolated);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.path().join("cache"));
    #[cfg(unix)]
    let short = tempfile::Builder::new()
        .prefix("ish-cb-")
        .tempdir_in("/tmp")
        .unwrap();
    #[cfg(unix)]
    {
        cfg.runtime_dir = Some(short.path().to_path_buf());
    }
    #[cfg(windows)]
    {
        cfg.runtime_dir = Some(dir.path().join("run"));
    }
    Env {
        #[cfg(unix)]
        _short: short,
        dir,
        cfg,
    }
}

#[cfg(target_os = "linux")]
fn events(c: &JobController) -> Arc<Mutex<Vec<JobEvent>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    c.set_event_sink(move |e| l.lock().unwrap().push(e));
    log
}

/// A path as bash reads it (forward slashes, quoted, on Windows).
fn bash_path(file: &Path) -> String {
    format!("'{}'", file.to_string_lossy().replace('\\', "/"))
}

/// The processes of one case, by role: `own` are the call's own (stopped by a cancel), `left` the one that
/// left the call's group with `setsid` (Linux only).
struct Script {
    command: String,
    own: PathBuf,
    left: PathBuf,
    beat: PathBuf,
}

/// A call that starts a "server" (a heartbeat loop) with `&`, optionally a `setsid` process, then runs a
/// foreground `sleep`; it writes each process's OS pid as it starts it.
fn script(dir: &Path, with_setsid: bool) -> Script {
    let (own, left, beat) = (
        dir.join("own.pids"),
        dir.join("left.pids"),
        dir.join("beat"),
    );
    // `$!` is bash's own pid on Windows (MSYS); the OS pid is in /proc/<pid>/winpid.
    let mut command = String::from(
        "wp() { if [ -r /proc/$1/winpid ]; then cat /proc/$1/winpid; else echo $1; fi; }\n",
    );
    command.push_str(&format!(
        "(while :; do echo hb >> {}; sleep 0.1; done) > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {}\n",
        bash_path(&beat),
        bash_path(&own)
    ));
    if with_setsid {
        command.push_str(&format!(
            "perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' -- sleep 7781 > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {}\n",
            bash_path(&left)
        ));
    }
    command.push_str(&format!(
        "sleep 7782 &\nfg=$!\necho \"$(wp $fg)\" >> {}\nwait $fg\n",
        bash_path(&own)
    ));
    Script {
        command,
        own,
        left,
        beat,
    }
}

fn req(e: &Env, id: &str, command: &str) -> CallRequest {
    let mut r = CallRequest::bash(
        id,
        command,
        shell(),
        e.dir.path(),
        e.dir.path().join(format!("{id}.out")),
    );
    // Far longer than any case: only the cancel can stop the call in time.
    r.timeout = Some(Duration::from_secs(120));
    r.term_grace = Duration::from_millis(600);
    r.run_id = Some("run1".into());
    r
}

fn alive(pid: u32, start: u64) -> bool {
    #[cfg(unix)]
    {
        procid::info(pid).is_some_and(|p| p.start == start && !p.zombie)
    }
    #[cfg(windows)]
    {
        procid::start_time(pid) == Some(start)
    }
}

/// Kills the case's processes that are still the recorded ones when the case ends, a failure included.
#[derive(Default)]
struct Reap(Mutex<Vec<(u32, u64)>>);

impl Reap {
    fn add(&self, procs: &[(u32, u64)]) {
        self.0.lock().unwrap().extend_from_slice(procs);
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        for (pid, start) in self.0.lock().unwrap().iter() {
            #[cfg(unix)]
            let _ = procid::signal_if_same(*pid, *start, 9);
            #[cfg(windows)]
            let _ = procid::terminate_if_same(*pid, *start);
        }
    }
}

/// What the calls of a case printed (their output files in `dir`), for a failure's message.
fn outputs(dir: &Path) -> String {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|x| x == "out"))
        .map(|p| {
            let text = String::from_utf8_lossy(&std::fs::read(&p).unwrap_or_default()).into_owned();
            format!("{} printed {text:?}; ", p.display())
        })
        .collect()
}

/// The pids written to `file` once it holds `n`, each with its start time; they go into `reap` at once.
async fn pids(file: &Path, n: usize, reap: &Reap) -> Vec<(u32, u64)> {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let read: Vec<u32> = std::fs::read_to_string(file)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        if read.len() >= n {
            let procs: Vec<(u32, u64)> = read
                .iter()
                .filter_map(|p| procid::start_time(*p).map(|s| (*p, s)))
                .collect();
            reap.add(&procs);
            assert_eq!(procs.len(), read.len(), "a process exited early: {read:?}");
            return procs;
        }
        assert!(
            Instant::now() < end,
            "the call never started {n} processes ({file:?}); {}",
            outputs(file.parent().unwrap())
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A process's command line, as `ps` gives it.
#[cfg(unix)]
fn command_of(pid: u32) -> String {
    let out = std::process::Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Waits until the `setsid` helper has left the call's group: it execs `sleep` only after `setsid`.
async fn left_group(procs: Vec<(u32, u64)>) -> Vec<(u32, u64)> {
    #[cfg(unix)]
    {
        let end = Instant::now() + Duration::from_secs(10);
        while !procs
            .iter()
            .all(|(p, _)| command_of(*p).starts_with("sleep"))
        {
            assert!(
                Instant::now() < end,
                "the setsid helper never ran its command"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    procs
}

async fn gone(what: &str, procs: &[(u32, u64)]) {
    let end = Instant::now() + Duration::from_secs(10);
    while procs.iter().any(|(p, s)| alive(*p, *s)) {
        assert!(
            Instant::now() < end,
            "{what}: still running: {:?}",
            procs
                .iter()
                .filter(|(p, s)| alive(*p, *s))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// The heartbeat file stops growing (its loop was stopped) within 10 s.
async fn stops_beating(p: &Path) {
    let end = Instant::now() + Duration::from_secs(10);
    let (mut last, mut since) = (size(p), Instant::now());
    while since.elapsed() < Duration::from_millis(600) {
        assert!(Instant::now() < end, "the server keeps writing");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = size(p);
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
}

/// Starts the call on its own task, waits until all its processes run, then drops the call's future.
async fn start_then_drop(
    c: &JobController,
    e: &Env,
    s: &Script,
    with_setsid: bool,
    reap: &Reap,
) -> (Vec<(u32, u64)>, Vec<(u32, u64)>) {
    let call = tokio::spawn({
        let (c, r) = (c.clone(), req(e, "c1", &s.command));
        async move { c.run_call(r).await }
    });
    let own = pids(&s.own, 2, reap).await;
    let left = if with_setsid {
        left_group(pids(&s.left, 1, reap).await).await
    } else {
        Vec::new()
    };
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    (own, left)
}

/// No call record is left: the call ended and left no job.
async fn no_record(c: &JobController) {
    let end = Instant::now() + Duration::from_secs(10);
    while c.recorded_calls() != 0 {
        assert!(
            Instant::now() < end,
            "a call record is left: {:?}",
            c.jobs_now()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Unix: no supervisor of this test's calls runs (its command line names the call's output file in `dir`).
async fn no_supervisor(dir: &Path) {
    #[cfg(unix)]
    {
        let out = format!("--out {}", dir.display());
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left: Vec<u32> = procid::all()
                .into_iter()
                .filter(|p| !p.zombie)
                .filter(|p| command_of(p.pid).contains(&out))
                .map(|p| p.pid)
                .collect();
            if left.is_empty() {
                break;
            }
            assert!(Instant::now() < end, "a supervisor still runs: {left:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    #[cfg(windows)]
    let _ = dir;
}

fn running(jobs: &[ish_caps::jobs::JobInfo]) -> Vec<&ish_caps::jobs::JobInfo> {
    jobs.iter()
        .filter(|j| j.state != JobState::Exited)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_call_mid_command_stops_its_own_processes() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), false);
    let (own, _) = start_then_drop(&c, &e, &s, false, &reap).await;
    gone("the call's foreground and `&` processes", &own).await;
    stops_beating(&s.beat).await;
    let jobs = c.jobs().await;
    assert!(running(&jobs).is_empty(), "{jobs:?}");
    no_record(&c).await;
    no_supervisor(e.dir.path()).await;
    c.close_session().await;
}

/// Linux: the process that left the call's group survives the cancel as a job: announced, listed, endable.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_call_lists_and_ends_what_survives_it() {
    if !have_shell() || !have_perl() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let log = events(&c);
    let s = script(e.dir.path(), true);
    let (own, left) = start_then_drop(&c, &e, &s, true, &reap).await;
    gone("the call's foreground and `&` processes", &own).await;
    assert!(
        alive(left[0].0, left[0].1),
        "the setsid process was ended by the cancel"
    );
    let jobs = c.jobs().await;
    let live = running(&jobs);
    assert_eq!(live.len(), 1, "{jobs:?}");
    assert!(live[0].procs.contains(&left[0]), "{jobs:?}");
    let id = live[0].id.clone();
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|ev| matches!(ev, JobEvent::Started(j) if j.id == id)),
        "no Started event for {id}"
    );
    assert!(
        c.persisted_job(&id).is_some(),
        "no persisted record for {id}"
    );
    let ended = c.end_job(&id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited);
    gone("the ended job", &left).await;
    assert!(running(&c.jobs().await).is_empty());
}

/// End-all at once after the drop, before the cancelled call has returned: every process of it ends.
#[tokio::test(flavor = "multi_thread")]
async fn end_all_right_after_a_drop_ends_every_process_of_the_call() {
    if !have_shell() {
        return;
    }
    let with_setsid = cfg!(target_os = "linux");
    #[cfg(target_os = "linux")]
    if !have_perl() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), with_setsid);
    let (own, left) = start_then_drop(&c, &e, &s, with_setsid, &reap).await;
    let jobs = c.end_all().await;
    gone("the call's own processes", &own).await;
    gone("the process that left the group", &left).await;
    stops_beating(&s.beat).await;
    assert!(running(&jobs).is_empty(), "{jobs:?}");
    assert!(running(&c.jobs().await).is_empty());
}

/// A run without a session ends with its calls: one dropped mid-command included.
#[tokio::test(flavor = "multi_thread")]
async fn finish_run_after_a_drop_ends_the_runs_call() {
    if !have_shell() {
        return;
    }
    let with_setsid = cfg!(target_os = "linux");
    #[cfg(target_os = "linux")]
    if !have_perl() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), with_setsid);
    let (own, left) = start_then_drop(&c, &e, &s, with_setsid, &reap).await;
    let jobs = c.finish_run("run1", false).await.jobs;
    gone("the call's own processes", &own).await;
    gone("the process that left the group", &left).await;
    assert!(running(&jobs).is_empty(), "{jobs:?}");
}

/// Session close while a call is still awaited by its caller: the call ends (every process of it), its caller
/// gets its result, and nothing of it is left running.
#[tokio::test(flavor = "multi_thread")]
async fn close_session_during_a_call_ends_every_process_of_it() {
    if !have_shell() {
        return;
    }
    let with_setsid = cfg!(target_os = "linux");
    #[cfg(target_os = "linux")]
    if !have_perl() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), with_setsid);
    let call = tokio::spawn({
        let (c, r) = (c.clone(), req(&e, "c1", &s.command));
        async move { c.run_call(r).await }
    });
    let own = pids(&s.own, 2, &reap).await;
    let left = if with_setsid {
        left_group(pids(&s.left, 1, &reap).await).await
    } else {
        Vec::new()
    };
    let jobs = c.close_session().await;
    gone("the call's own processes", &own).await;
    gone("the process that left the group", &left).await;
    assert!(running(&jobs).is_empty(), "{jobs:?}");
    let out = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call returns once the close ended it")
        .unwrap()
        .unwrap();
    assert!(out.jobs.is_empty(), "{:?}", out.jobs);
}

/// The future is dropped while the supervisor is still starting: the call is cancelled as soon as it is
/// recorded, and none of its processes keeps running.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_call_while_it_launches_cancels_it() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), false);
    {
        let mut call = Box::pin(c.run_call(req(&e, "c1", &s.command)));
        let waker = std::task::Waker::noop();
        let polled = call
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        assert!(polled.is_pending());
    }
    // Whatever the call started before the cancel reached it is gone, and nothing more starts.
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let started: Vec<(u32, u64)> = std::fs::read_to_string(&s.own)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .filter_map(|p| procid::start_time(p).map(|t| (p, t)))
            .collect();
        reap.add(&started);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started = reap.0.lock().unwrap().clone();
    gone("the call's processes", &started).await;
    stops_beating(&s.beat).await;
    assert!(running(&c.jobs().await).is_empty());
    no_record(&c).await;
    no_supervisor(e.dir.path()).await;
}

/// Process-group-only control (no supervisor): the dropped call's group is stopped.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_group_only_call_stops_its_group() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let mut e = env(false);
    e.cfg.test_hooks.supervisor_unavailable = true;
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), false);
    let (own, _) = start_then_drop(&c, &e, &s, false, &reap).await;
    gone("the call's group", &own).await;
    stops_beating(&s.beat).await;
    let jobs = c.jobs().await;
    assert!(running(&jobs).is_empty(), "{jobs:?}");
    no_record(&c).await;
}

/// A job the supervisor finds only after the call returned (a daemon whose parent exited before any scan saw
/// it, as a double fork leaves it) is listed, and end-all ends it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_found_after_the_call_returned_is_listed_and_ended() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let file = e.dir.path().join("daemon.pids");
    let f = bash_path(&file);
    // The daemon starts a second later, from a parent that exits at once.
    let command = format!(
        "( sleep 1; sh -c 'sleep 7798 > /dev/null 2>&1 & echo $! > {f}' ) > /dev/null 2>&1 &\necho ok"
    );
    let r = c.run_call(req(&e, "c1", &command)).await.unwrap();
    assert_eq!(running(&r.jobs).len(), 1, "{:?}", r.jobs);
    let daemon = pids(&file, 1, &reap).await;
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let jobs = c.jobs().await;
        if running(&jobs)
            .iter()
            .any(|j| j.procs.iter().any(|p| p.0 == daemon[0].0))
        {
            break;
        }
        assert!(
            Instant::now() < end,
            "the daemon {daemon:?} is not listed: {jobs:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let jobs = c.end_all().await;
    gone("the daemon", &daemon).await;
    assert!(running(&jobs).is_empty(), "{jobs:?}");
}

/// End-all records a signal only on the jobs it ended: a job that had exited by itself has none.
#[tokio::test(flavor = "multi_thread")]
async fn end_all_does_not_mark_a_job_that_exited_by_itself_as_killed() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let file = e.dir.path().join("long.pids");
    let f = bash_path(&file);
    // Two calls: on Windows the background processes of one call are one job.
    let short = c
        .run_call(req(
            &e,
            "c1",
            "( sleep 1; exit 0 ) > /dev/null 2>&1 &\necho ok",
        ))
        .await
        .unwrap();
    assert_eq!(running(&short.jobs).len(), 1, "{:?}", short.jobs);
    let short = short.jobs[0].id.clone();
    let command = format!(
        "wp() {{ if [ -r /proc/$1/winpid ]; then cat /proc/$1/winpid; else echo $1; fi; }}\n\
         sleep 7799 > /dev/null 2>&1 &\necho \"$(wp $!)\" > {f}\necho ok"
    );
    let r = c.run_call(req(&e, "c2", &command)).await.unwrap();
    let long = pids(&file, 1, &reap).await;
    assert_eq!(running(&r.jobs).len(), 1, "{:?}", r.jobs);
    let end = Instant::now() + Duration::from_secs(10);
    while c
        .jobs()
        .await
        .iter()
        .any(|j| j.id == short && j.state != JobState::Exited)
    {
        assert!(
            Instant::now() < end,
            "the short job never exited: {:?}",
            c.jobs_now()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let jobs = c.end_all().await;
    gone("the long job", &long).await;
    let s = jobs.iter().find(|j| j.id == short).unwrap();
    // Its exit code is not known (its parent, not the supervisor, reaped it), and it was not signalled.
    assert_eq!(s.signal, None, "{s:?}");
    let l = jobs.iter().find(|j| j.id != short).unwrap();
    assert_eq!(l.state, JobState::Exited, "{l:?}");
    assert!(l.signal.is_some() || l.exit_code.is_some(), "{l:?}");
}

/// A command that runs until it is stopped, its two processes' pids in `file` (the OS pids on Windows).
fn long_command(file: &Path) -> String {
    let f = bash_path(file);
    format!(
        "wp() {{ if [ -r /proc/$1/winpid ]; then cat /proc/$1/winpid; else echo $1; fi; }}\n\
         sleep 7805 > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {f}\n\
         sleep 7806 &\nfg=$!\necho \"$(wp $fg)\" >> {f}\nwait $fg\n"
    )
}

/// The supervisor of the one call `c` runs.
async fn supervisor_of(c: &JobController, reap: &Reap) -> (u32, u64) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = c.supervisors().first().copied() {
            reap.add(&[s]);
            return s;
        }
        assert!(Instant::now() < end, "no supervisor is recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A supervisor that dies during a call: the call fails at once, its command is ended, nothing is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_supervisor_dies_ends_its_command_and_is_forgotten() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let file = e.dir.path().join("long.pids");
    let call = tokio::spawn({
        let (c, r) = (c.clone(), req(&e, "c1", &long_command(&file)));
        async move { c.run_call(r).await }
    });
    let procs = pids(&file, 2, &reap).await;
    let (pid, start) = supervisor_of(&c, &reap).await;
    #[cfg(unix)]
    procid::signal_if_same(pid, start, 9);
    #[cfg(windows)]
    procid::terminate_if_same(pid, start);
    let result = tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .expect("the call never returned")
        .unwrap();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("lost the job supervisor"), "{error}");
    gone(
        &format!("the command of the lost supervisor ({error})"),
        &procs,
    )
    .await;
    no_record(&c).await;
}

/// Unix: a supervisor that stops answering (stopped) during a call: the call returns past its own timeout, the
/// supervisor and the command are ended, nothing is recorded.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_supervisor_stops_answering_returns_and_ends_its_command() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let file = e.dir.path().join("long.pids");
    let mut r = req(&e, "c1", &long_command(&file));
    r.timeout = Some(Duration::from_secs(1));
    r.term_grace = Duration::from_millis(300);
    let call = tokio::spawn({
        let c = c.clone();
        async move { c.run_call(r).await }
    });
    let procs = pids(&file, 2, &reap).await;
    let (pid, start) = supervisor_of(&c, &reap).await;
    procid::signal_if_same(pid, start, libc::SIGSTOP);
    let result = tokio::time::timeout(Duration::from_secs(40), call)
        .await
        .expect("the call never returned")
        .unwrap();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("lost the job supervisor"), "{error}");
    gone("the command of the stopped supervisor", &procs).await;
    gone("the stopped supervisor", &[(pid, start)]).await;
    no_record(&c).await;
}

/// Unix: dropping a call whose supervisor is stopped ends it long before the call's own timeout (120 s): the
/// supervisor that leaves the cancel unanswered is ended, and the command with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_call_whose_supervisor_is_stopped_ends_its_command() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let file = e.dir.path().join("long.pids");
    let call = tokio::spawn({
        let (c, r) = (c.clone(), req(&e, "c1", &long_command(&file)));
        async move { c.run_call(r).await }
    });
    let procs = pids(&file, 2, &reap).await;
    let (pid, start) = supervisor_of(&c, &reap).await;
    procid::signal_if_same(pid, start, libc::SIGSTOP);
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    // Two cancels of 5 s each go unanswered first.
    let end = Instant::now() + Duration::from_secs(30);
    while procs.iter().any(|(p, s)| alive(*p, *s)) && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gone("the command of the stopped supervisor", &procs).await;
    gone("the stopped supervisor", &[(pid, start)]).await;
    no_record(&c).await;
}

/// A close right after a call was dropped while it launched waits for that call: once closed, none of its
/// processes runs and no record of it is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_close_right_after_a_drop_while_launching_waits_for_the_call() {
    if !have_shell() {
        return;
    }
    let reap = Reap::default();
    let e = env(false);
    let c = JobController::new(e.cfg.clone());
    let s = script(e.dir.path(), false);
    {
        let mut call = Box::pin(c.run_call(req(&e, "c1", &s.command)));
        let waker = std::task::Waker::noop();
        assert!(call
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker))
            .is_pending());
    }
    c.close_session().await;
    assert_eq!(c.recorded_calls(), 0, "the closed call is still recorded");
    // Nothing of the call starts after the close either.
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let started: Vec<(u32, u64)> = std::fs::read_to_string(&s.own)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .filter_map(|p| procid::start_time(p).map(|t| (p, t)))
            .collect();
        reap.add(&started);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started = reap.0.lock().unwrap().clone();
    gone("the call's processes", &started).await;
    stops_beating(&s.beat).await;
    no_supervisor(e.dir.path()).await;
}

/// Two runs use one controller: the end of one ends its own jobs only, on every platform.
#[tokio::test(flavor = "multi_thread")]
async fn a_runs_end_leaves_the_jobs_of_another_run() {
    if !have_shell() {
        return;
    }
    let e = env(false);
    let reap = Reap::default();
    let c = JobController::new(e.cfg.clone());
    let mut jobs = Vec::new();
    for run in ["run1", "run2"] {
        // Windows: after a second the job's process is `sleep` itself, no longer the shell's fork.
        let mut r = req(&e, run, "sleep 7784 > /dev/null 2>&1 & sleep 1");
        r.run_id = Some(run.into());
        let out = c.run_call(r).await.unwrap();
        assert_eq!(
            out.jobs.len(),
            1,
            "{:?}; {}",
            out.jobs,
            outputs(e.dir.path())
        );
        reap.add(&out.jobs[0].procs);
        jobs.push(out.jobs[0].clone());
    }
    let end = c.finish_run("run1", false).await;
    assert!(end.left.is_empty(), "{:?}", end.left);
    assert_eq!(end.jobs.len(), 1, "{:?}", end.jobs);
    assert_eq!(end.jobs[0].id, jobs[0].id);
    gone("run1's job", &jobs[0].procs).await;
    let listed = c.jobs().await;
    let other = listed.iter().find(|j| j.id == jobs[1].id);
    assert!(
        other.is_some_and(|j| j.state == JobState::Running)
            && jobs[1].procs.iter().all(|(pid, start)| alive(*pid, *start)),
        "run1's end ended run2's job: {:?}, now {other:?}",
        jobs[1]
    );
    c.finish_run("run2", false).await;
    gone("run2's job", &jobs[1].procs).await;
}

//! Session jobs under the job supervisor, across a process death: a session's `bash` call leaves a job whose
//! first process exits while its child runs; the process hosting the session dies (its host is dropped without
//! closing); a new host loads the session, lists the job as orphaned and ends it — through the surviving
//! supervisor, or, with the supervisor killed too, through each recorded process's identity — and every process
//! of the job is gone. A recorded pid that now belongs to an unrelated process is never signalled.

use super::super::fork::ForkPoint;
use super::super::tests::{call, response, text, ScriptModel, TestFactory};
use super::*;
use crate::session::{SessionHost, SessionHostConfig, SessionStore};
use ish_caps::jobs::{procid, SupervisorLauncher};
use ish_data_plane::events::SessionOptions;
use std::time::{Duration, Instant};

/// These tests need bash. Without one they fail and say so: a test that returned would pass having checked
/// nothing.
fn have_bash() -> bool {
    let shell = ish_caps::shell::resolve_shell();
    assert!(
        shell.is_file() && shell.to_string_lossy().contains("bash"),
        "no bash was found for this test (looked up: {})",
        shell.display()
    );
    true
}

/// One test's folder. On Unix the supervisor's sockets go to a short folder in /tmp named after it (a socket
/// path is limited to about 100 bytes), the same in each process of the test; both are removed when the test
/// ends, also on a panic.
struct TestDir(tempfile::TempDir);

impl TestDir {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &std::path::Path {
        self.0.path()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_dir_all(socket_folder(self.0.path()));
    }
}

/// The short socket folder of the test folder `dir`.
#[cfg(unix)]
fn socket_folder(dir: &std::path::Path) -> std::path::PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dir.hash(&mut hasher);
    let short = std::path::PathBuf::from(format!("/tmp/ish-sj-{:016x}", hasher.finish()));
    let _ = std::fs::create_dir_all(&short);
    short
}

/// A controller whose supervisor files and sockets live under `dir` (short socket folder on Unix).
fn controller(dir: &std::path::Path) -> JobController {
    let mut cfg = JobsConfig::new(dir.join("jobs"), false);
    cfg.cache_dir = Some(dir.join("cache"));
    #[cfg(unix)]
    {
        cfg.runtime_dir = Some(socket_folder(dir));
    }
    JobController::new(cfg)
}

/// A session host whose turns run one `bash` call (`command`) through `controller`, then answer "done".
fn host(
    store: &std::path::Path,
    workspace: &std::path::Path,
    controller: &JobController,
    command: &str,
) -> (SessionHost, Arc<SupervisedJobs>) {
    let sandbox = ish_caps::LocalSandbox::new(&workspace.to_string_lossy()).with_shell_launcher(
        Arc::new(SupervisorLauncher::from_controller(controller.clone())),
    );
    let bash = sandbox
        .coding_tools(&ish_caps::coding_tools::ToolSelection {
            read_only_mode: false,
            ls: false,
            eval_code: false,
            delete: false,
            grep: false,
            glob: false,
        })
        .tools
        .into_iter()
        .find(|tool| tool.name() == "bash")
        .expect("bash tool");
    let model = ScriptModel::new(vec![
        response(
            None,
            vec![call("c1", "bash", serde_json::json!({"command": command}))],
        ),
        response(Some("done"), vec![]),
    ]);
    let jobs = SupervisedJobs::new();
    jobs.attach(controller);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(store).unwrap()),
        factory: TestFactory::new(model, vec![bash]),
        jobs: jobs.clone(),
    });
    (host, jobs)
}

async fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn alive(pid: u32, start: u64) -> bool {
    procid::start_time(pid) == Some(start)
}

fn kill(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(windows)]
    if let Some(start) = procid::start_time(pid) {
        let _ = procid::terminate_if_same(pid, start);
    }
}

/// The job's recorded supervisor record in the store.
fn recorded(store: &std::path::Path, id: &str) -> Option<PersistedCall> {
    let state = SessionStore::open(store).ok()?.load_state(id).ok()??;
    let job = state.jobs.first()?;
    serde_json::from_value(job.control.clone()?).ok()
}

/// The first process's life: a session whose turn's `bash` call leaves a job whose first process (a subshell)
/// exits after 2 s while its child keeps running. Returns once the session's record names that child. The
/// caller then lets this process "die" (drops everything without closing, or is killed).
async fn start_a_job_and_wait_until_its_record_follows_it(
    dir: &std::path::Path,
    tag: u32,
) -> (String, PersistedCall) {
    start_a_job_with(dir, tag, "").await
}

/// [`start_a_job_and_wait_until_its_record_follows_it`], with `comment` at the end of the call's command.
async fn start_a_job_with(
    dir: &std::path::Path,
    tag: u32,
    comment: &str,
) -> (String, PersistedCall) {
    let store = dir.join("sessions.db");
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let command = format!("( sleep {tag} & sleep 2 ) > /dev/null 2>&1 &\necho started{comment}");
    let c1 = controller(dir);
    let (h1, _jobs) = host(&store, &workspace, &c1, &command);
    let session = h1.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while turn.next().await.is_some() {}
    wait_for("the job is listed", Duration::from_secs(10), || {
        session.jobs().len() == 1
    })
    .await;
    let listed = session.jobs();
    assert_eq!(listed[0].state, "running", "{listed:?}");
    let first = listed[0].pid as u32;
    // The record follows the job: once its first process is gone, it names the child that still runs.
    wait_for(
        "the record names the job's running child",
        Duration::from_secs(15),
        || {
            recorded(&store, &id).is_some_and(|call| {
                let procs = &call.jobs[0].procs;
                !procs.is_empty() && procs.iter().all(|(pid, _)| *pid != first)
            })
        },
    )
    .await;
    let saved = recorded(&store, &id).unwrap();
    (id, saved)
}

/// The next process's life: load the session, see the job orphaned, end it, see every recorded process gone.
async fn load_and_end_the_whole_job(
    dir: &std::path::Path,
    id: &str,
    saved: &PersistedCall,
    kill_supervisor: bool,
) {
    let store = dir.join("sessions.db");
    let procs = saved.jobs[0].procs.clone();
    assert!(
        procs.iter().all(|(pid, start)| alive(*pid, *start)),
        "{procs:?}"
    );
    if kill_supervisor {
        kill(saved.supervisor_pid);
        wait_for("the supervisor is gone", Duration::from_secs(10), || {
            !alive(saved.supervisor_pid, saved.supervisor_start)
        })
        .await;
    }
    let c2 = controller(dir);
    let (h2, _jobs) = host(&store, &dir.join("ws"), &c2, "true");
    let loaded = h2.load_session(id, None).await.unwrap();
    let listed = loaded.session.jobs();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].state, "orphaned", "{listed:?}");
    assert!(listed[0].log_path.is_some(), "{listed:?}");
    assert!(!listed[0].command.is_empty());
    assert!(!listed[0].command.contains(SECRET), "{listed:?}");
    let end = loaded.session.end_job(&listed[0].job_id).await.unwrap();
    // How a job ended by ish is reported does not depend on who controls it, or on which of its processes still ran.
    let killed = if cfg!(windows) {
        (Some(1), Some("TERMINATE"))
    } else {
        (Some(137), Some("SIGKILL"))
    };
    assert_eq!((end.exit_code, end.signal.as_deref()), killed, "{end:?}");
    wait_for(
        "every process of the job is gone",
        Duration::from_secs(10),
        || procs.iter().all(|(pid, start)| !alive(*pid, *start)),
    )
    .await;
    assert!(loaded.session.jobs().is_empty());
    let state = SessionStore::open(&store)
        .unwrap()
        .load_state(id)
        .unwrap()
        .unwrap();
    assert_eq!(state.jobs[0].state, "exited");
    loaded.session.close().await;
}

async fn restart_takes_over_the_whole_job(kill_supervisor: bool) {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    let tag = if kill_supervisor { 91 } else { 92 };
    // The process hosting the session dies here: its host and controller are dropped without closing.
    let (id, saved) = start_a_job_and_wait_until_its_record_follows_it(dir.path(), tag).await;
    load_and_end_the_whole_job(dir.path(), &id, &saved, kill_supervisor).await;
}

const CHILD_DIR: &str = "ISH_SESSION_JOBS_CHILD_DIR";

/// Run only as the child of [`a_killed_host_process_leaves_jobs_the_next_process_takes_over`]: hosts a session in
/// this process, starts the job, reports the session, then waits to be killed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "the child half of a two-process test"]
async fn child_hosting_a_session_until_killed() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let (id, saved) = start_a_job_and_wait_until_its_record_follows_it(&dir, 93).await;
    std::fs::write(
        dir.join("ready.tmp"),
        serde_json::to_vec(&(id, saved)).unwrap(),
    )
    .unwrap();
    std::fs::rename(dir.join("ready.tmp"), dir.join("ready")).unwrap();
    tokio::time::sleep(Duration::from_secs(120)).await;
}

/// Two real processes: a child process hosts the session and is killed while its job runs; this process loads
/// the session, takes the job over through the surviving supervisor and ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_host_process_leaves_jobs_the_next_process_takes_over() {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::supervised_jobs::tests::child_hosting_a_session_until_killed",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = dir.path().join("ready");
    wait_for(
        "the child hosts the session and its job",
        Duration::from_secs(60),
        || ready.exists() || child.try_wait().ok().flatten().is_some(),
    )
    .await;
    assert!(
        ready.exists(),
        "the child process failed: {:?}",
        child.try_wait()
    );
    let (id, saved): (String, PersistedCall) =
        serde_json::from_slice(&std::fs::read(&ready).unwrap()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    load_and_end_the_whole_job(dir.path(), &id, &saved, false).await;
}

/// Made up; it has the form of a key.
const SECRET: &str = "sk-madeUpForTestOnly0123456789";

/// Neither the session file, nor its log of writes, nor a file kept beside them holds `SECRET`.
fn assert_not_stored(dir: &std::path::Path) {
    // SQLite removes its log and index files when the last connection closes, which may be one that
    // is still being closed: with one of its own open, every file that is listed can be read.
    let held = rusqlite::Connection::open(dir.join("sessions.db")).unwrap();
    held.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .unwrap();
    let mut folders = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().map(Result::unwrap) {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                let bytes = std::fs::read(entry.path()).unwrap();
                let held = bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes());
                assert!(!held, "the secret is in {:?}", entry.path());
                seen += 1;
            }
        }
    }
    assert!(seen > 0);
}

/// A secret in a job's command is stored nowhere, and the job is taken over all the same.
async fn a_job_with_a_secret_in_its_command(tag: u32, kill_supervisor: bool) {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    let comment = format!(" # {SECRET}");
    let (id, saved) = start_a_job_with(dir.path(), tag, &comment).await;
    assert_not_stored(dir.path());
    load_and_end_the_whole_job(dir.path(), &id, &saved, kill_supervisor).await;
    assert_not_stored(dir.path());
    SessionStore::open(&dir.path().join("sessions.db"))
        .unwrap()
        .fork(&id, "copy", ForkPoint::Whole)
        .unwrap();
    assert_not_stored(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_in_a_job_command_is_not_stored_and_the_supervisor_takes_the_job_over() {
    a_job_with_a_secret_in_its_command(95, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_in_a_job_command_is_not_stored_and_identity_takes_the_job_over() {
    a_job_with_a_secret_in_its_command(96, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_process_death_the_surviving_supervisor_ends_the_whole_job() {
    restart_takes_over_the_whole_job(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_process_death_with_the_supervisor_gone_identity_ends_the_whole_job() {
    restart_takes_over_the_whole_job(true).await;
}

/// A recorded process whose pid now belongs to another process (its start time differs), under a supervisor that
/// is gone: the job loads as exited and the other process is never signalled.
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_pid_reused_by_an_unrelated_process_is_never_signalled() {
    let dir = TestDir::new();
    let store = dir.path().join("sessions.db");
    let mut bystander = if cfg!(windows) {
        std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    } else {
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap()
    };
    let pid = bystander.id();
    let start = procid::start_time(pid).unwrap();
    let id = "reused-pid-session";
    let control = PersistedCall {
        key: "gone0000".into(),
        call_id: "c1".into(),
        run_id: None,
        owner: Some(id.into()),
        command: "sleep 60".into(),
        endpoint: dir.path().join("no-such-socket").display().to_string(),
        supervisor_pid: 0,
        supervisor_start: 0,
        tracking: if cfg!(windows) {
            Tracking::JobObject
        } else {
            Tracking::Session
        },
        log_path: dir.path().join("c1.log"),
        shell_line: None,
        jobs: vec![CapsJob {
            id: "gone0000-1".into(),
            call_id: "c1".into(),
            run_id: None,
            owner: Some(id.into()),
            pid,
            pgid: Some(pid),
            command: "sleep 60".into(),
            started_at: 1,
            state: JobState::Running,
            exit_code: None,
            signal: None,
            tracking: Tracking::Session,
            unattributed: false,
            log_path: None,
            // The pid is the bystander's; the start time is another process's.
            procs: vec![(pid, start.wrapping_add(1))],
        }],
    };
    {
        let s = SessionStore::open(&store).unwrap();
        let mut state = crate::session::SessionState::default();
        state.jobs.push(JobRecord {
            job_id: "gone0000-1".into(),
            pid: pid as i64,
            command: "sleep 60".into(),
            started_at: 1,
            start_token: None,
            state: "running".into(),
            exit_code: None,
            signal: None,
            tracking: None,
            control: Some(serde_json::to_value(&control).unwrap()),
            procs: Vec::new(),
            log_path: None,
        });
        s.create_session(id, &state).unwrap();
    }
    let c = controller(dir.path());
    let (h, _jobs) = host(&store, dir.path(), &c, "true");
    let loaded = h.load_session(id, None).await.unwrap();
    assert!(loaded.session.jobs().is_empty());
    let state = SessionStore::open(&store)
        .unwrap()
        .load_state(id)
        .unwrap()
        .unwrap();
    assert_eq!(state.jobs[0].state, "exited");
    assert!(matches!(
        loaded.session.end_job("gone0000-1").await.unwrap_err().code,
        UiErrorCode::JobNotFound
    ));
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "the unrelated process was not signalled"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
}

#[test]
fn an_end_the_controller_refuses_is_job_not_found_or_job_not_ended() {
    use ish_caps::jobs::JobError;
    let missing = end_error("j-1", JobError::NotFound("j-1".into()));
    assert_eq!(missing.code, UiErrorCode::JobNotFound);
    let refused = end_error("j-1", JobError::Launch("supervisor did not answer".into()));
    assert_eq!(refused.code, UiErrorCode::JobNotEnded);
    assert_eq!(refused.details, serde_json::json!({"job_id": "j-1"}));
    assert_eq!(refused.message, "supervisor did not answer");
}

/// A session's `end_job` whose processes survive is `job_not_ended`, with the reason in its message and the
/// job still listed; closing the session still ends it without failing.
#[tokio::test(flavor = "multi_thread")]
async fn ending_a_job_whose_processes_survive_is_job_not_ended_and_keeps_it_listed() {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    let store = dir.path().join("sessions.db");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.cache_dir = Some(dir.path().join("cache"));
    #[cfg(unix)]
    {
        cfg.runtime_dir = Some(socket_folder(dir.path()));
    }
    cfg.test_hooks.end_refused = true;
    let c = JobController::new(cfg);
    let (h, _jobs) = host(
        &store,
        &workspace,
        &c,
        "( sleep 30 ) > /dev/null 2>&1 &\necho started",
    );
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while turn.next().await.is_some() {}
    wait_for("the job is listed", Duration::from_secs(10), || {
        session.jobs().len() == 1
    })
    .await;
    let id = session.jobs()[0].job_id.clone();
    let error = session.end_job(&id).await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::JobNotEnded, "{error:?}");
    assert!(
        error.message.starts_with("processes could not be ended: ["),
        "{}",
        error.message
    );
    assert_eq!(error.details, serde_json::json!({"job_id": id}));
    let listed = session.jobs();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].state, "running", "{listed:?}");
    c.end_all().await;
}

// ───────────────────────────── after a restart ─────────────────────────────

/// After a restart, a job under process-group control (no supervisor record) is checked by the identities its
/// record keeps: while any of its processes still runs (its first may have exited) → `orphaned`; all gone, or
/// their pids now other processes → `exited`.
#[test]
fn a_restarted_session_checks_process_group_jobs_by_their_recorded_identity() {
    if !have_bash() {
        return;
    }
    let mut alive = std::process::Command::new(ish_caps::shell::resolve_shell())
        .args(["-c", "sleep 30"])
        .spawn()
        .unwrap();
    let pid = alive.id();
    let start = procid::start_time(pid).expect("the test's own process");
    // A process that has exited, with the identity it had.
    let mut gone = std::process::Command::new(ish_caps::shell::resolve_shell())
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let gone_pid = gone.id();
    let gone_start = procid::start_time(gone_pid).unwrap_or(1);
    gone.wait().unwrap();
    let record = |id: &str, root: u32, procs: Vec<(u32, u64)>| JobRecord {
        job_id: id.into(),
        pid: root as i64,
        command: "sleep 30".into(),
        started_at: 1,
        start_token: None,
        state: "running".into(),
        exit_code: None,
        signal: None,
        tracking: Some("process_group".into()),
        control: None,
        procs,
        log_path: None,
    };
    let jobs = SupervisedJobs::new();
    let checked = jobs.adopt(
        "s",
        &[
            record("a-1", pid, vec![(pid, start)]),
            record("a-2", pid, vec![(pid, start + 1)]),
            record("a-3", u32::MAX - 7, vec![(u32::MAX - 7, 1)]),
            // Its first process has exited; its child still runs.
            record("a-4", gone_pid, vec![(gone_pid, gone_start), (pid, start)]),
        ],
    );
    let _ = alive.kill();
    let _ = alive.wait();
    let states: Vec<&str> = checked.iter().map(|r| r.state.as_str()).collect();
    assert_eq!(
        states,
        ["orphaned", "exited", "exited", "orphaned"],
        "{checked:?}"
    );
}

/// A job under process-group control is recorded with each of its processes by pid and start time, as the
/// controller knows them, so a restarted ish can check it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_process_group_jobs_record_keeps_its_processes_identities() {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    let store = dir.path().join("sessions.db");
    std::fs::create_dir_all(dir.path().join("ws")).unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.cache_dir = Some(dir.path().join("cache"));
    cfg.runtime_dir = Some(socket_folder(dir.path()));
    cfg.test_hooks.supervisor_unavailable = true;
    let c = JobController::new(cfg);
    let (h, _jobs) = host(
        &store,
        &dir.path().join("ws"),
        &c,
        "sleep 30 > /dev/null 2>&1 &",
    );
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while turn.next().await.is_some() {}
    wait_for("the job is listed", Duration::from_secs(10), || {
        session.jobs().len() == 1
    })
    .await;
    let job = c.jobs_now().into_iter().next().unwrap();
    let stored = || {
        SessionStore::open(&store)
            .ok()
            .and_then(|s| s.load_state(&id).ok().flatten())
            .map(|state| state.jobs)
            .unwrap_or_default()
    };
    wait_for("the job is recorded", Duration::from_secs(10), || {
        !stored().is_empty()
    })
    .await;
    let saved = stored();
    for (pid, _) in &job.procs {
        kill(*pid);
    }
    assert_eq!(job.tracking, Tracking::ProcessGroup, "{job:?}");
    assert!(saved[0].control.is_none(), "{saved:?}");
    assert!(!job.procs.is_empty(), "{job:?}");
    assert_eq!(saved[0].procs, job.procs, "{saved:?}");
    session.close().await;
}

/// The host's own jobs folder is this user's: `<temp>/ish-<uid>/session-jobs` on Unix (the effective uid),
/// `<temp>/ish-session-jobs` on Windows, whose temp folder is per-user.
#[test]
fn the_hosts_own_jobs_folder_is_in_the_per_user_temp_folder() {
    let dir = own_jobs_dir();
    #[cfg(unix)]
    let expected = std::env::temp_dir()
        .join(format!("ish-{}", unsafe { libc::geteuid() }))
        .join("session-jobs");
    #[cfg(windows)]
    let expected = std::env::temp_dir().join("ish-session-jobs");
    assert_eq!(dir, expected);
}

/// An `Ended` event becomes its session's notice from the owner the event carries, even when the job's call is
/// no longer known to the controller (a concurrent look forgot it before the event was delivered).
#[test]
fn an_ended_job_whose_call_is_already_forgotten_still_reaches_its_session() {
    let jobs = SupervisedJobs::new();
    let dir = tempfile::tempdir().unwrap();
    let c = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
    jobs.attach(&c);
    let mut notices = jobs.subscribe();
    assert!(c.jobs_now().is_empty());
    jobs.shared.forward(
        &c,
        JobEvent::Ended {
            job_id: "forgotten0000001-1".into(),
            owner: Some("session-1".into()),
            exit_code: None,
            signal: Some(9),
        },
    );
    match notices.try_recv() {
        Ok(JobNotice::Ended {
            session_id, job_id, ..
        }) => {
            assert_eq!(session_id, "session-1");
            assert_eq!(job_id, "forgotten0000001-1");
        }
        other => panic!("no Ended notice: {other:?}"),
    }
}

/// Processes that a call's lost supervisor left running are a warning event of the call's session; without a
/// session there is nobody to tell.
#[tokio::test(flavor = "multi_thread")]
async fn processes_that_could_not_be_ended_are_a_warning_of_their_session() {
    let dir = TestDir::new();
    let c = controller(dir.path());
    let store = dir.path().join("sessions.db");
    let (h, jobs) = host(&store, dir.path(), &c, "true");
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    for (owner, pid) in [(None, 6), (Some(id.clone()), 7)] {
        jobs.shared.forward(
            &c,
            JobEvent::Warning {
                code: "cleanup_incomplete".into(),
                message: format!("processes could not be ended: [{pid}]"),
                pids: vec![pid],
                owner,
            },
        );
    }
    let warnings = || -> Vec<serde_json::Value> {
        let events = h.stored_events(&id, 0).unwrap();
        let warnings = events.into_iter().filter(|e| e.kind == "warning");
        warnings.map(|e| e.payload).collect()
    };
    wait_for("the warning", Duration::from_secs(10), || {
        !warnings().is_empty()
    })
    .await;
    session.close().await;
    let warnings = warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["code"], "cleanup_incomplete");
    assert_eq!(warnings[0]["pids"], serde_json::json!([7]));
}

// ───────────── a `bash` call cancelled or closed while it runs ─────────────

/// Kills the recorded processes that are still the recorded ones when a case ends, a failure included.
#[derive(Default)]
struct Reap(std::sync::Mutex<Vec<(u32, u64)>>);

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

fn running(pid: u32, start: u64) -> bool {
    #[cfg(unix)]
    {
        procid::info(pid).is_some_and(|p| p.start == start && !p.zombie)
    }
    #[cfg(windows)]
    {
        alive(pid, start)
    }
}

/// A `bash` command that starts a "server" with `&`, on Linux a process that leaves the call's group with
/// `setsid`, then runs a foreground `sleep`; each process's OS pid goes to `own.pids` / `left.pids` in `dir`.
fn long_call(dir: &std::path::Path, with_setsid: bool) -> String {
    let path = |name: &str| format!("'{}'", dir.join(name).to_string_lossy().replace('\\', "/"));
    let mut command = String::from(
        "wp() { if [ -r /proc/$1/winpid ]; then cat /proc/$1/winpid; else echo $1; fi; }\n",
    );
    command.push_str(&format!(
        "(while :; do sleep 0.1; done) > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {}\n",
        path("own.pids")
    ));
    if with_setsid {
        command.push_str(&format!(
            "perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' -- sleep 7791 > /dev/null 2>&1 &\necho \"$(wp $!)\" >> {}\n",
            path("left.pids")
        ));
    }
    command.push_str(&format!(
        "sleep 7792 &\nfg=$!\necho \"$(wp $fg)\" >> {}\nwait $fg\n",
        path("own.pids")
    ));
    command
}

async fn started(file: &std::path::Path, n: usize, reap: &Reap) -> Vec<(u32, u64)> {
    let mut procs = Vec::new();
    wait_for(
        "the call starts its processes",
        Duration::from_secs(20),
        || {
            let read: Vec<u32> = std::fs::read_to_string(file)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.trim().parse().ok())
                .collect();
            if read.len() < n {
                return false;
            }
            procs = read
                .iter()
                .filter_map(|p| procid::start_time(*p).map(|s| (*p, s)))
                .collect();
            true
        },
    )
    .await;
    reap.0.lock().unwrap().extend_from_slice(&procs);
    assert_eq!(procs.len(), n, "a process exited early");
    procs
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
    wait_for(
        "the setsid helper runs its command",
        Duration::from_secs(10),
        || {
            procs
                .iter()
                .all(|(p, _)| command_of(*p).starts_with("sleep"))
        },
    )
    .await;
    procs
}

async fn all_gone(what: &str, procs: &[(u32, u64)], limit: Duration) {
    wait_for(what, limit, || !procs.iter().any(|(p, s)| running(*p, *s))).await;
}

fn setsid_case() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let found = std::process::Command::new("perl")
        .args(["-e", "1"])
        .status()
        .is_ok_and(|s| s.success());
    assert!(found || std::env::var_os("CI").is_none(), "perl is missing");
    found
}

/// Cancelling a turn while its `bash` call runs: the turn ends `cancelled`, the call's own processes are
/// stopped, a process that left its group (Linux) is listed as the session's job and can be ended, and the
/// close leaves nothing running.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_turn_during_bash_stops_the_call_and_lists_what_survives() {
    if !have_bash() {
        return;
    }
    let with_setsid = setsid_case();
    let reap = Reap::default();
    let dir = TestDir::new();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let c = controller(dir.path());
    let (h, _jobs) = host(
        &dir.path().join("sessions.db"),
        &workspace,
        &c,
        &long_call(&workspace, with_setsid),
    );
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let turn = session.prompt(text("go")).await.unwrap();
    let own = started(&workspace.join("own.pids"), 2, &reap).await;
    let left = if with_setsid {
        left_group(started(&workspace.join("left.pids"), 1, &reap).await).await
    } else {
        Vec::new()
    };
    session.cancel();
    let end = tokio::time::timeout(Duration::from_secs(20), turn.finish())
        .await
        .expect("the turn ends")
        .expect("a turn_end event");
    assert_eq!(end.payload["stop_reason"], "cancelled", "{end:?}");
    all_gone("the call's own processes", &own, Duration::from_secs(10)).await;
    let listed = session.jobs();
    if with_setsid {
        assert!(
            running(left[0].0, left[0].1),
            "the cancel ended the setsid process"
        );
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].pid as u32, left[0].0, "{listed:?}");
        assert_eq!(listed[0].state, "running", "{listed:?}");
        session.end_job(&listed[0].job_id).await.unwrap();
        all_gone("the ended job", &left, Duration::from_secs(10)).await;
    }
    assert!(session.jobs().is_empty(), "{:?}", session.jobs());
    session.close().await;
    let mut all = own.clone();
    all.extend(left);
    all_gone("after close", &all, Duration::from_secs(1)).await;
}

/// Closing a session while its turn's `bash` call runs ends every process of the call before the close
/// returns.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_session_during_bash_ends_every_process_of_the_call() {
    if !have_bash() {
        return;
    }
    let with_setsid = setsid_case();
    let reap = Reap::default();
    let dir = TestDir::new();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let c = controller(dir.path());
    let (h, _jobs) = host(
        &dir.path().join("sessions.db"),
        &workspace,
        &c,
        &long_call(&workspace, with_setsid),
    );
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let _turn = session.prompt(text("go")).await.unwrap();
    let mut all = started(&workspace.join("own.pids"), 2, &reap).await;
    if with_setsid {
        all.extend(left_group(started(&workspace.join("left.pids"), 1, &reap).await).await);
    }
    tokio::time::timeout(Duration::from_secs(30), session.close())
        .await
        .expect("the close returns");
    all_gone("after close", &all, Duration::from_secs(1)).await;
    assert!(c.jobs().await.iter().all(|j| j.state == JobState::Exited));
}

/// A close that leaves a job's processes running says so: a `warning {cleanup_incomplete, pids}` event naming
/// them, after the ended jobs and before `session_closed`.
#[tokio::test(flavor = "multi_thread")]
async fn a_close_that_leaves_processes_running_reports_cleanup_incomplete() {
    if !have_bash() {
        return;
    }
    let reap = Reap::default();
    let dir = TestDir::new();
    let store = dir.path().join("sessions.db");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.cache_dir = Some(dir.path().join("cache"));
    #[cfg(unix)]
    {
        cfg.runtime_dir = Some(socket_folder(dir.path()));
    }
    // Ending sends nothing, as when ending the processes is not permitted: they all survive.
    cfg.test_hooks.end_refused = true;
    cfg.test_hooks
        .supervisor_env
        .push(("ISH_SUPERVISOR_TEST_END_REFUSED".into(), "1".into()));
    let c = JobController::new(cfg);
    let (h, _jobs) = host(
        &store,
        &workspace,
        &c,
        "( sleep 7797 ) > /dev/null 2>&1 &\necho started",
    );
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while turn.next().await.is_some() {}
    wait_for("the job is listed", Duration::from_secs(10), || {
        session.jobs().len() == 1
    })
    .await;
    let job = c
        .jobs_now()
        .into_iter()
        .find(|j| j.state != JobState::Exited)
        .unwrap();
    reap.0.lock().unwrap().extend_from_slice(&job.procs);
    session.close().await;
    let events = h.stored_events(&id, 0).unwrap();
    let last = events.last().unwrap();
    assert_eq!(last.kind, "session_closed", "{last:?}");
    let warning = events
        .iter()
        .find(|e| e.kind == "warning" && e.payload["code"] == "cleanup_incomplete")
        .unwrap_or_else(|| panic!("no cleanup_incomplete warning: {events:?}"));
    let pids: Vec<u32> = warning.payload["pids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_u64().unwrap() as u32)
        .collect();
    assert!(
        job.procs.iter().all(|(pid, _)| pids.contains(pid)),
        "{pids:?} does not name {:?}",
        job.procs
    );
    // The test's own cleanup is `reap`: the supervisor refuses every end.
}

/// Session close ends every process of the session's calls, a process the call's supervisor found only after
/// the call returned (a daemon whose parent exited before any look saw it) included.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_session_ends_a_process_found_after_its_call_returned() {
    if !have_bash() {
        return;
    }
    let reap = Reap::default();
    let dir = TestDir::new();
    let store = dir.path().join("sessions.db");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.cache_dir = Some(dir.path().join("cache"));
    cfg.runtime_dir = Some(socket_folder(dir.path()));
    let c = JobController::new(cfg);
    let pid_file = workspace.join("daemon.pid");
    let (h, _jobs) = host(
        &store,
        &workspace,
        &c,
        "( sleep 1; sh -c 'echo $$ > parent.pid; sleep 7783 > /dev/null 2>&1 & echo $! > daemon.pid' ) > /dev/null 2>&1 &\necho started",
    );
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while turn.next().await.is_some() {}
    let end = std::time::Instant::now() + Duration::from_secs(20);
    let daemon = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok())
        {
            if let Some(start) = ish_caps::jobs::procid::start_time(pid) {
                break (pid, start);
            }
        }
        assert!(std::time::Instant::now() < end, "the daemon never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    reap.0.lock().unwrap().push(daemon);
    // Once its parent is gone too, only the supervisor knows of it.
    let parent: u32 = std::fs::read_to_string(workspace.join("parent.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    while ish_caps::jobs::procid::info(daemon.0).is_some_and(|p| p.ppid == parent) {
        assert!(
            std::time::Instant::now() < end,
            "the daemon's parent never exited"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    session.close().await;
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while ish_caps::jobs::procid::info(daemon.0).is_some_and(|p| p.start == daemon.1 && !p.zombie) {
        assert!(
            std::time::Instant::now() < end,
            "the daemon outlived the session's close"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The test factory for sessions that keep their jobs on close (an isolated run's).
struct KeepsJobs(Arc<TestFactory>);

impl crate::session::SessionFactory for KeepsJobs {
    fn config_options(
        &self,
        context: &crate::session::SessionContext,
    ) -> Vec<crate::session::ConfigOption> {
        self.0.config_options(context)
    }
    fn build_turn(
        &self,
        build: &crate::session::TurnBuild<'_>,
    ) -> Result<crate::session::TurnAgent, crate::session::UiError> {
        self.0.build_turn(build)
    }
    fn end_jobs_on_close(&self) -> bool {
        false
    }
}

/// Closing an isolated session ends the `bash` call that is running and keeps the job an earlier call left. So does a
/// call of the session that its turn no longer waits for.
#[tokio::test(flavor = "multi_thread")]
async fn closing_an_isolated_session_during_bash_ends_the_call_and_keeps_its_jobs() {
    if !have_bash() {
        return;
    }
    let reap = Reap::default();
    let dir = TestDir::new();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), true);
    cfg.cache_dir = Some(dir.path().join("cache"));
    #[cfg(unix)]
    {
        cfg.runtime_dir = Some(socket_folder(dir.path()));
    }
    let c = JobController::new(cfg);
    let sandbox = ish_caps::LocalSandbox::new(&workspace.to_string_lossy())
        .with_shell_launcher(Arc::new(SupervisorLauncher::from_controller(c.clone())));
    let tools = sandbox
        .coding_tools(&ish_caps::coding_tools::ToolSelection {
            read_only_mode: false,
            ls: false,
            eval_code: false,
            delete: false,
            grep: false,
            glob: false,
        })
        .tools;
    let bash = |id: &str, command: &str| {
        response(
            None,
            vec![call(id, "bash", serde_json::json!({"command": command}))],
        )
    };
    let model = ScriptModel::new(vec![
        bash("c1", "sleep 7793 > /dev/null 2>&1 & sleep 1"),
        response(Some("done"), vec![]),
        bash("c2", &long_call(&workspace, false)),
        response(Some("done"), vec![]),
    ]);
    let jobs = SupervisedJobs::new();
    jobs.attach(&c);
    let h = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&dir.path().join("sessions.db")).unwrap()),
        factory: Arc::new(KeepsJobs(TestFactory::new(model, tools))),
        jobs,
    });
    let session = h.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("start")).await.unwrap();
    while turn.next().await.is_some() {}
    let kept = c
        .jobs()
        .await
        .into_iter()
        .find(|j| j.state != JobState::Exited)
        .expect("the first call's job runs");
    reap.0.lock().unwrap().extend_from_slice(&kept.procs);
    let _turn = session.prompt(text("go")).await.unwrap();
    let mut own = started(&workspace.join("own.pids"), 2, &reap).await;
    let beside = dir.path().join("beside");
    std::fs::create_dir_all(&beside).unwrap();
    let mut request = ish_caps::jobs::CallRequest::bash(
        "c3",
        long_call(&beside, false),
        ish_caps::shell::resolve_shell(),
        &beside,
        beside.join("c3.out"),
    );
    request.owner = Some(session.id().to_string());
    let left_behind = tokio::spawn({
        let c = c.clone();
        async move { c.run_call(request).await }
    });
    own.extend(started(&beside.join("own.pids"), 2, &reap).await);
    tokio::time::timeout(Duration::from_secs(30), session.close())
        .await
        .expect("the close returns");
    all_gone(
        "the running calls after close",
        &own,
        Duration::from_secs(1),
    )
    .await;
    assert!(left_behind.await.unwrap().unwrap().cancelled);
    assert!(
        kept.procs.iter().all(|(pid, start)| running(*pid, *start)),
        "the close ended the kept job: {kept:?}"
    );
    c.end_job(&kept.id).await.unwrap();
}

/// A job that ended while no ish looked, and whose supervisor still runs when the session is loaded, is `exited`
/// with the exit code the supervisor kept (Linux's supervisor reaps the job once its shell has gone, so it has
/// the code; elsewhere it is unknown).
#[test]
fn a_job_that_ended_while_ish_was_away_keeps_its_exit_code() {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    // The first process: starts the job, then is gone without having seen it end.
    let first = tokio::runtime::Runtime::new().unwrap();
    let c = controller(dir.path());
    let req = ish_caps::jobs::CallRequest::bash(
        "c1",
        "(sleep 1; exit 7) > /dev/null 2>&1 &",
        ish_caps::shell::resolve_shell(),
        dir.path(),
        dir.path().join("c1.out"),
    );
    let out = first.block_on(c.run_call(req)).unwrap();
    let saved = c.persisted();
    drop(first);
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = &out.jobs[0];
    let waited_long = Instant::now() + Duration::from_secs(60);
    while job.procs.iter().any(|&(pid, start)| alive(pid, start)) {
        assert!(
            Instant::now() < waited_long,
            "the job did not end within 60 s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let record = JobRecord {
        job_id: job.id.clone(),
        pid: job.pid as i64,
        command: job.command.clone(),
        started_at: job.started_at as i64,
        start_token: None,
        state: "running".into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: Some(serde_json::to_value(&saved[0]).unwrap()),
        procs: Vec::new(),
        log_path: None,
    };
    let checked = SupervisedJobs::new().adopt("s", &[record]);
    assert_eq!(checked[0].state, "exited", "{checked:?}");
    #[cfg(target_os = "linux")]
    assert_eq!(checked[0].exit_code, Some(7), "{checked:?}");
}

/// Ends these processes (each by pid and start time) when dropped: a test that fails leaves nothing running.
struct EndOnDrop(Vec<(u32, u64)>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        for &(pid, start) in &self.0 {
            if alive(pid, start) {
                kill(pid);
            }
        }
    }
}

/// A job started in this process is still its session's running job when the session is closed and loaded again
/// here: `orphaned` is a job found alive from an earlier process. A job taken over from an earlier process
/// stays `orphaned` however often its session is loaded.
#[test]
fn a_job_of_this_process_is_running_when_its_session_is_loaded_again() {
    if !have_bash() {
        return;
    }
    let dir = TestDir::new();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let c = controller(dir.path());
    let jobs = SupervisedJobs::new();
    jobs.attach(&c);
    let mut req = ish_caps::jobs::CallRequest::bash(
        "c1",
        "sleep 300 > /dev/null 2>&1 &",
        ish_caps::shell::resolve_shell(),
        dir.path(),
        dir.path().join("c1.out"),
    );
    req.owner = Some("s".into());
    let out = runtime.block_on(c.run_call(req)).unwrap();
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = &out.jobs[0];
    let control = c.persisted_job(&job.id).unwrap();
    let mut started = job.procs.clone();
    started.push((control.supervisor_pid, control.supervisor_start));
    let _end = EndOnDrop(started);
    let record = JobRecord {
        job_id: job.id.clone(),
        pid: job.pid as i64,
        command: job.command.clone(),
        started_at: job.started_at as i64,
        start_token: None,
        state: "running".into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: Some(serde_json::to_value(control).unwrap()),
        procs: Vec::new(),
        log_path: None,
    };
    let states = |host: &SupervisedJobs| {
        let checked = host.adopt("s", std::slice::from_ref(&record));
        let listed = host.list("s");
        assert_eq!(listed.len(), 1, "{listed:?}");
        (checked[0].state.clone(), listed[0].state.clone())
    };
    assert_eq!(states(&jobs), ("running".into(), "running".into()));
    // A later process: another host with its own controller takes the job over.
    let later = SupervisedJobs::new();
    later.attach(&controller(dir.path()));
    assert_eq!(states(&later), ("orphaned".into(), "orphaned".into()));
    assert_eq!(states(&later), ("orphaned".into(), "orphaned".into()));
    later.end("s", &job.id).unwrap();
    assert!(job.procs.iter().all(|&(pid, start)| !alive(pid, start)));
}

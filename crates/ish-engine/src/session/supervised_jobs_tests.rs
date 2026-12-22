//! Session jobs under the job supervisor, across a process death: a session's `bash` call leaves a job whose
//! first process exits while its child runs; the process hosting the session dies (its host is dropped without
//! closing); a new host loads the session, lists the job as orphaned and ends it — through the surviving
//! supervisor, or, with the supervisor killed too, through each recorded process's identity — and every process
//! of the job is gone. A recorded pid that now belongs to an unrelated process is never signalled.

use super::super::tests::{call, response, text, ScriptModel, TestFactory};
use super::*;
use crate::session::{SessionHost, SessionHostConfig, SessionStore};
use ish_caps::jobs::{procid, SupervisorLauncher};
use ish_data_plane::events::SessionOptions;
use std::time::{Duration, Instant};

fn have_bash() -> bool {
    let shell = ish_caps::shell::resolve_shell();
    shell.is_file() && shell.to_string_lossy().contains("bash")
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
    let store = dir.join("sessions.db");
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let command = format!("( sleep {tag} & sleep 2 ) > /dev/null 2>&1 &\necho started");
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
    let end = loaded.session.end_job(&listed[0].job_id).unwrap();
    assert!(end.signal.is_some(), "{end:?}");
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
            tracking: None,
            control: Some(serde_json::to_value(&control).unwrap()),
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
        loaded.session.end_job("gone0000-1").unwrap_err().code,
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
    let error = session.end_job(&id).unwrap_err();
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

/// After a restart, a job under process-group control (no supervisor record) is checked by the identity its
/// record keeps: still running → `orphaned`; gone, or its pid now another process → `exited`.
#[test]
fn a_restarted_session_checks_process_group_jobs_by_their_recorded_identity() {
    let mut alive = std::process::Command::new(ish_caps::shell::resolve_shell())
        .args(["-c", "sleep 30"])
        .spawn()
        .unwrap();
    let pid = alive.id();
    let start = procid::start_time(pid).expect("the test's own process");
    let record = |id: &str, pid: u32, token: Option<String>| JobRecord {
        job_id: id.into(),
        pid: pid as i64,
        command: "sleep 30".into(),
        started_at: 1,
        start_token: token,
        state: "running".into(),
        exit_code: None,
        tracking: Some("process_group".into()),
        control: None,
    };
    let jobs = SupervisedJobs::new();
    let checked = jobs.adopt(
        "s",
        &[
            record("a-1", pid, Some(start.to_string())),
            record("a-2", pid, Some((start + 1).to_string())),
            record("a-3", u32::MAX - 7, Some("1".into())),
        ],
    );
    let _ = alive.kill();
    let _ = alive.wait();
    let states: Vec<&str> = checked.iter().map(|r| r.state.as_str()).collect();
    assert_eq!(states, ["orphaned", "exited", "exited"], "{checked:?}");
}

/// The host's own jobs folder is this user's: `<temp>/ish-<uid>/…` on Unix (Windows' temp folder is per-user).
#[test]
fn the_hosts_own_jobs_folder_is_in_the_per_user_temp_folder() {
    let dir = own_jobs_dir();
    #[cfg(unix)]
    {
        let uid = unsafe { libc::getuid() };
        assert!(
            dir.starts_with(std::env::temp_dir().join(format!("ish-{uid}"))),
            "{}",
            dir.display()
        );
    }
    #[cfg(windows)]
    assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
    assert_eq!(dir, ish_caps::user_temp_dir("session-jobs"));
}

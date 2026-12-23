//! Process control for the `bash` tool (plan B.0): per-call job supervisor, background jobs, timeouts that
//! stop the call's own process group, host controls and job events.
//!
//! API for the shell tool: build a [`JobController`] once per sandbox/session, then
//! [`JobController::run_call`] for every `bash` call. [`JobController::jobs`], [`end_job`](JobController::end_job),
//! [`end_all`](JobController::end_all), [`finish_run`](JobController::finish_run) and
//! [`close_session`](JobController::close_session) are the host controls; events go to the sink set with
//! [`JobController::set_event_sink`]. Cross-restart state is [`JobController::persisted`] /
//! [`JobController::reattach`].
//!
//! Platform behaviour (stated once, tested per OS):
//! * Linux: the supervisor is a child subreaper, so every descendant of the call is adopted by it; pidfds make
//!   every signal identity-safe; cgroup v2 is used for end-all when delegation is available.
//! * macOS: the supervisor is the parent of bash only; tracked processes are bash's descendants and the members of
//!   session S. A process that called `setsid` is tracked only while its parent lives. Exit codes of jobs are
//!   unknown (`None`) because the job belongs to PID 1.
//! * Windows: one Job Object per call; `end_job` ends the job's process and descendants found by parent id.
//! * Without a runnable supervisor: process-group-only control (see `fallback`).

mod client;
pub mod embedded;
#[cfg(unix)]
mod fallback;
mod launch;
mod launcher;
pub mod procid;
pub use launcher::SupervisorLauncher;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

// ───────────────────────────────── types ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Exited,
    /// Found running after an ish restart, with no supervisor left to ask: controlled through its recorded identity.
    Orphaned,
}

/// How a job's processes are tracked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tracking {
    /// Linux supervisor: child subreaper plus `/proc` scan.
    Subreaper,
    /// macOS supervisor: bash's descendants and session S.
    Session,
    /// Windows supervisor: the call's Job Object.
    JobObject,
    /// No supervisor: the call's process group only.
    ProcessGroup,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub call_id: String,
    pub run_id: Option<String>,
    /// Who started the job (a session id), from [`with_job_owner`] around the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub pid: u32,
    pub pgid: Option<u32>,
    pub command: String,
    /// Milliseconds since the Unix epoch.
    pub started_at: u64,
    pub state: JobState,
    pub exit_code: Option<i32>,
    /// The signal ish sent to end the job, if it did.
    pub signal: Option<i32>,
    pub tracking: Tracking,
    /// The supervisor could not tell which job these processes belong to, so they are a job of their own.
    pub unattributed: bool,
    /// The call's background log (`jobs/<call_id>.log`), where output written after the call returned goes.
    pub log_path: Option<PathBuf>,
    /// Live processes of the job as (pid, start time).
    pub procs: Vec<(u32, u64)>,
}

impl JobInfo {
    /// The job as the public `Job` type reports it: no process list or owner, and the signal by name
    /// ([`signal_name`]).
    pub fn public_json(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.remove("procs");
            object.remove("owner");
            object.insert(
                "signal".into(),
                self.signal
                    .map(signal_name)
                    .map_or(serde_json::Value::Null, Into::into),
            );
        }
        value
    }
}

/// The name of the signal ish sent to end a job, as every job report gives it: `SIGTERM`, `SIGKILL` (`SIG<n>` for
/// any other number); on Windows, which has no signals, `TERMINATE` (the process was ended with `TerminateProcess`).
pub fn signal_name(signal: i32) -> String {
    if cfg!(windows) {
        return "TERMINATE".to_string();
    }
    match signal {
        9 => "SIGKILL".to_string(),
        15 => "SIGTERM".to_string(),
        other => format!("SIG{other}"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobEvent {
    Started(JobInfo),
    /// A running job's processes or command changed (a child started or ended, the program exec'd): what a
    /// store keeps to find the job again after a restart ([`JobController::persisted_job`]) changed with it.
    Updated(JobInfo),
    Ended {
        job_id: String,
        /// The job's owner ([`JobInfo::owner`]), carried so a consumer never has to look the job up: its call may
        /// be forgotten by the time the event arrives.
        owner: Option<String>,
        exit_code: Option<i32>,
        signal: Option<i32>,
    },
    /// `supervisor_fallback` (process-group-only control is in use) or `cleanup_incomplete` (`pids` could not be ended).
    Warning {
        code: String,
        message: String,
        pids: Vec<u32>,
    },
}

#[derive(Clone, Debug)]
pub enum JobError {
    /// `job_not_found`.
    NotFound(String),
    /// `job_not_ended`: processes of the job survived the end (after the grace period and the forced kill);
    /// the job stays listed. The text names them.
    NotEnded(String),
    /// A configuration error (`ISH_JOB_SUPERVISOR` unusable, no bash): never falls back.
    Config(String),
    Launch(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobError::NotFound(id) => write!(f, "job not found: {id}"),
            JobError::Config(m) | JobError::Launch(m) | JobError::NotEnded(m) => f.write_str(m),
        }
    }
}
impl std::error::Error for JobError {}

/// Switches for tests; all off in normal use.
#[derive(Clone, Debug, Default)]
pub struct TestHooks {
    /// Skip the memory-file launch (as when `memfd_create` is blocked).
    pub no_memfd: bool,
    /// The cache-dir file cannot be executed (as on a `noexec` mount).
    pub supervisor_unexecutable: bool,
    /// No supervisor at all.
    pub supervisor_unavailable: bool,
    /// Extra environment for the supervisor itself (`ISH_SUPERVISOR_NO_CGROUP`, `ISH_SUPERVISOR_TEST_NO_CGROUP_KILL`,
    /// `ISH_SUPERVISOR_TEST_STICKY_PID`, `ISH_SUPERVISOR_STDERR`).
    pub supervisor_env: Vec<(String, String)>,
    /// `end_job` sends nothing, as when ending the job's processes is not permitted: they all survive.
    pub end_refused: bool,
}

#[derive(Clone, Debug)]
pub struct JobsConfig {
    /// The host's statement that this process runs in a container or VM that exists for the task.
    pub isolated: bool,
    /// Where `jobs/<call_id>.log` background logs go.
    pub jobs_dir: PathBuf,
    /// Override for the supervisor's socket folder.
    pub runtime_dir: Option<PathBuf>,
    /// Override for the cache folder (default: the platform cache dir; `ISH_CACHE_DIR`).
    pub cache_dir: Option<PathBuf>,
    /// `ISH_JOB_SUPERVISOR` (read from the environment by `JobsConfig::new`).
    pub supervisor_override: Option<PathBuf>,
    /// Rotate the background log past this many bytes (10 MB).
    pub rotate_bytes: u64,
    pub test_hooks: TestHooks,
}

impl JobsConfig {
    pub fn new(jobs_dir: impl Into<PathBuf>, isolated: bool) -> Self {
        JobsConfig {
            isolated,
            jobs_dir: jobs_dir.into(),
            runtime_dir: None,
            cache_dir: None,
            supervisor_override: std::env::var_os("ISH_JOB_SUPERVISOR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            rotate_bytes: 10 * 1024 * 1024,
            test_hooks: TestHooks::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CallRequest {
    /// The tool call's id; names `jobs/<call_id>.log`.
    pub call_id: String,
    /// The run this call belongs to (for `background_jobs` in the run's result).
    pub run_id: Option<String>,
    /// Who the call's jobs belong to (a session id); [`with_job_owner`] sets it for the launcher's calls.
    pub owner: Option<String>,
    /// The command line as the model wrote it (job display text when the OS cannot give one).
    pub command: String,
    pub shell: PathBuf,
    /// Arguments after the shell path, for example `["-c", command]`.
    pub shell_args: Vec<OsString>,
    pub cwd: PathBuf,
    /// The complete environment bash starts with (the supervisor adds nothing).
    pub env: Vec<(OsString, OsString)>,
    pub timeout: Option<Duration>,
    /// The call's full-output file: every byte stdout and stderr receive until the call returns.
    pub output_path: PathBuf,
    /// SIGTERM-to-SIGKILL delay on timeout (5 s).
    pub term_grace: Duration,
    /// Resource limits applied to the shell and everything it starts (Unix `setrlimit`).
    pub cpu_seconds: Option<u64>,
    pub memory_bytes: Option<u64>,
    /// A limit that cannot be applied fails the call instead of being skipped.
    pub strict_limits: bool,
}

impl CallRequest {
    pub fn bash(
        call_id: impl Into<String>,
        command: impl Into<String>,
        shell: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
        output_path: impl Into<PathBuf>,
    ) -> Self {
        let command = command.into();
        CallRequest {
            call_id: call_id.into(),
            run_id: None,
            owner: current_job_owner(),
            shell_args: vec!["-c".into(), command.clone().into()],
            command,
            shell: shell.into(),
            cwd: cwd.into(),
            env: std::env::vars_os().collect(),
            timeout: Some(Duration::from_secs(300)),
            output_path: output_path.into(),
            term_grace: Duration::from_secs(5),
            cpu_seconds: None,
            memory_bytes: None,
            strict_limits: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StoppedProcess {
    pub pid: u32,
    pub command: String,
}

#[derive(Clone, Debug)]
pub struct CallOutcome {
    pub call_id: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub output_path: PathBuf,
    /// The call's background log, where later output of its jobs goes.
    pub log_path: PathBuf,
    /// Processes a timeout or cancel stopped (the call's own group).
    pub stopped: Vec<StoppedProcess>,
    /// Jobs left running when the call returned (also listed by `jobs()`).
    pub jobs: Vec<JobInfo>,
    pub tracking: Tracking,
    pub cgroup: bool,
    pub warnings: Vec<(String, String)>,
}

/// What a session store keeps so a later process can find the call's jobs again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedCall {
    pub key: String,
    pub call_id: String,
    pub run_id: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    pub command: String,
    pub endpoint: String,
    pub supervisor_pid: u32,
    pub supervisor_start: u64,
    pub tracking: Tracking,
    pub log_path: PathBuf,
    pub jobs: Vec<JobInfo>,
}

// ─────────────────────────────── owner ───────────────────────────────

tokio::task_local! {
    static JOB_OWNER: String;
}

/// Runs `future` with `owner` (a session id) as the owner of the jobs its shell calls start: a
/// [`CallRequest`] made inside takes it, so the session's job host finds them, lists them and can find them
/// again after a restart. `None` runs `future` as it is.
pub async fn with_job_owner<F: std::future::Future>(owner: Option<String>, future: F) -> F::Output {
    match owner {
        Some(owner) => JOB_OWNER.scope(owner, future).await,
        None => future.await,
    }
}

/// The owner [`with_job_owner`] set for the running task, if any. Code that moves work to another task or
/// thread reads it first and sets it again there.
pub fn current_job_owner() -> Option<String> {
    JOB_OWNER.try_with(|owner| owner.clone()).ok()
}

/// A [`JobController`] handle that does not keep it alive.
#[derive(Clone)]
pub struct WeakJobController(std::sync::Weak<Inner>);

impl WeakJobController {
    pub fn upgrade(&self) -> Option<JobController> {
        self.0.upgrade().map(|inner| JobController { inner })
    }
}

// ─────────────────────────────── controller ───────────────────────────────

/// An event sink; one that returns `false` is removed.
type Sink = Arc<dyn Fn(JobEvent) -> bool + Send + Sync>;

/// One call snapshot for `end_all`: (call key, supervisor, (pid, start) pairs).
type EndAllCall = (String, Option<client::Server>, Vec<(u32, u64)>);

enum Backend {
    Supervisor {
        endpoint: String,
        pid: u32,
        start: u64,
    },
    /// `shell_line`: the shell's own command line, which a process it forked keeps until it execs.
    #[cfg(unix)]
    Group { pgid: u32, shell_line: String },
    /// Found after a restart with no supervisor: controlled per recorded process.
    Identity,
}

impl Backend {
    /// The supervisor to ask, for a supervised call.
    fn server(&self) -> Option<client::Server> {
        match self {
            Backend::Supervisor {
                endpoint,
                pid,
                start,
            } => Some(client::Server {
                endpoint: endpoint.clone(),
                pid: *pid,
                start: *start,
            }),
            _ => None,
        }
    }
}

struct CallRec {
    key: String,
    call_id: String,
    run_id: Option<String>,
    owner: Option<String>,
    command: String,
    backend: Backend,
    tracking: Tracking,
    log_path: PathBuf,
    jobs: Vec<JobInfo>,
    started_announced: bool,
    cancel: Arc<AtomicU8>,
}

struct Inner {
    cfg: JobsConfig,
    calls: parking_lot::Mutex<HashMap<String, CallRec>>,
    sinks: parking_lot::Mutex<Vec<Sink>>,
    poller: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// When each finished call's jobs had all ended (an increasing count): the oldest ends are forgotten first.
    ended_order: parking_lot::Mutex<(u64, HashMap<String, u64>)>,
}

#[derive(Clone)]
pub struct JobController {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for JobController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobController")
            .field("isolated", &self.inner.cfg.isolated)
            .finish()
    }
}

fn sanitize(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if t.is_empty() {
        "call".into()
    } else {
        t
    }
}

/// A call key: 64 random bits (part of job ids, socket and pipe names).
fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// Finished calls whose jobs have all ended that are kept (for `jobs()` and run results); older ones are dropped.
const KEPT_FINISHED_CALLS: usize = 256;

impl JobController {
    pub fn new(cfg: JobsConfig) -> Self {
        JobController {
            inner: Arc::new(Inner {
                cfg,
                calls: Default::default(),
                sinks: Default::default(),
                poller: Default::default(),
                ended_order: Default::default(),
            }),
        }
    }

    pub fn isolated(&self) -> bool {
        self.inner.cfg.isolated
    }

    /// Replaces every event sink with `sink`.
    pub fn set_event_sink(&self, sink: impl Fn(JobEvent) + Send + Sync + 'static) {
        *self.inner.sinks.lock() = vec![Arc::new(move |ev| {
            sink(ev);
            true
        })];
    }

    /// Adds an event sink; the others keep receiving events. The sink stays while it returns `true`: one that
    /// returns `false` (its receiver is gone) is removed.
    pub fn add_event_sink(&self, sink: impl Fn(JobEvent) -> bool + Send + Sync + 'static) {
        self.inner.sinks.lock().push(Arc::new(sink));
    }

    fn emit(&self, ev: JobEvent) {
        let sinks = self.inner.sinks.lock().clone();
        let gone: Vec<Sink> = sinks.into_iter().filter(|s| !s(ev.clone())).collect();
        if !gone.is_empty() {
            self.inner
                .sinks
                .lock()
                .retain(|s| !gone.iter().any(|g| Arc::ptr_eq(g, s)));
        }
    }

    /// Whether `other` is a handle to this same controller.
    pub fn same(&self, other: &JobController) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// A handle that does not keep the controller alive (for an event sink that needs to call back).
    pub fn downgrade(&self) -> WeakJobController {
        WeakJobController(Arc::downgrade(&self.inner))
    }

    /// Runs one shell call under its own supervisor and returns when the call returns (the shell exited, the
    /// timeout stopped its group, or [`cancel_call`](Self::cancel_call) did). Jobs the call left running stay
    /// under the supervisor.
    pub async fn run_call(&self, req: CallRequest) -> Result<CallOutcome, JobError> {
        let log_path = self
            .inner
            .cfg
            .jobs_dir
            .join(format!("{}.log", sanitize(&req.call_id)));
        self.run_call_with_log(req, log_path).await
    }

    /// As [`run_call`](Self::run_call) with the background log at a path the caller chose.
    pub async fn run_call_with_log(
        &self,
        req: CallRequest,
        log_path: PathBuf,
    ) -> Result<CallOutcome, JobError> {
        let key = {
            let calls = self.inner.calls.lock();
            loop {
                let key = short_id();
                if !calls.contains_key(&key) {
                    break key;
                }
            }
        };
        if let Some(d) = log_path.parent() {
            // A folder in ish's per-user temp folder is used only when that folder is this user's.
            crate::os_sandbox::ensure_user_temp_root(d).map_err(|e| {
                JobError::Launch(format!(
                    "could not use the jobs folder '{}': {e}",
                    d.display()
                ))
            })?;
            let _ = crate::private::create_dir_all(d);
        }
        if let Some(d) = req.output_path.parent() {
            let _ = crate::private::create_dir_all(d);
        }
        let cfg = self.inner.cfg.clone();
        let rotate = cfg.rotate_bytes;
        let req2 = req.clone();
        let (key2, log2) = (key.clone(), log_path.clone());
        let launched =
            tokio::task::spawn_blocking(move || launch::start(&cfg, &req2, &key2, &log2, rotate))
                .await
                .map_err(|e| JobError::Launch(e.to_string()))?;
        match launched {
            Ok(l) => self.run_supervised(req, key, log_path, l).await,
            Err(launch::LaunchError::Fatal(e)) => Err(e),
            Err(launch::LaunchError::Unavailable(why)) => {
                #[cfg(unix)]
                {
                    self.run_group_only(req, key, log_path, why).await
                }
                #[cfg(not(unix))]
                {
                    Err(JobError::Launch(format!(
                        "the job supervisor could not be started: {why}"
                    )))
                }
            }
        }
    }

    async fn run_supervised(
        &self,
        req: CallRequest,
        key: String,
        log_path: PathBuf,
        l: launch::Launched,
    ) -> Result<CallOutcome, JobError> {
        let sup_start = l.start;
        let cancel = Arc::new(AtomicU8::new(0));
        self.inner.calls.lock().insert(
            key.clone(),
            CallRec {
                key: key.clone(),
                call_id: req.call_id.clone(),
                run_id: req.run_id.clone(),
                owner: req.owner.clone(),
                command: req.command.clone(),
                backend: Backend::Supervisor {
                    endpoint: l.endpoint.clone(),
                    pid: l.pid,
                    start: sup_start,
                },
                tracking: Tracking::ProcessGroup,
                log_path: log_path.clone(),
                jobs: Vec::new(),
                started_announced: false,
                cancel,
            },
        );
        let server = client::Server {
            endpoint: l.endpoint.clone(),
            pid: l.pid,
            start: sup_start,
        };
        let reply = tokio::task::spawn_blocking(move || client::request(&server, "WAIT", None))
            .await
            .map_err(|e| JobError::Launch(e.to_string()))?
            .map_err(|e| JobError::Launch(format!("lost the job supervisor: {e}")))?;
        let parsed = self.parse_reply(&key, &reply);
        let head = reply.first().cloned().unwrap_or_default();
        let kv = client::kv(&head);
        if let Some(err) = kv.get("spawn_error").filter(|v| **v != "-") {
            self.inner.calls.lock().remove(&key);
            return Err(JobError::Launch(client::unhex(err)));
        }
        let tracking = parse_tracking(kv.get("tracking").copied());
        let mut stopped = Vec::new();
        let mut warnings = Vec::new();
        for line in &reply {
            if line.starts_with("STOPPED ") {
                let k = client::kv(line);
                stopped.push(StoppedProcess {
                    pid: k.get("pid").and_then(|v| v.parse().ok()).unwrap_or(0),
                    command: k.get("cmd").map(|c| client::unhex(c)).unwrap_or_default(),
                });
            } else if line.starts_with("WARN ") {
                warnings.push(("cleanup_incomplete".to_string(), line.clone()));
            }
        }
        let jobs = {
            let mut calls = self.inner.calls.lock();
            let rec = calls.get_mut(&key).unwrap();
            rec.tracking = tracking;
            rec.jobs = parsed
                .into_iter()
                .map(|mut j| {
                    j.tracking = tracking;
                    j
                })
                .collect();
            rec.started_announced = true;
            rec.jobs.clone()
        };
        for j in &jobs {
            self.emit(JobEvent::Started(j.clone()));
        }
        self.forget_finished(&key);
        self.ensure_poller();
        Ok(CallOutcome {
            call_id: req.call_id,
            exit_code: client::opt_i32(kv.get("exit")),
            signal: client::opt_i32(kv.get("signal")),
            timed_out: kv.get("timed_out") == Some(&"1"),
            cancelled: kv.get("cancelled") == Some(&"1"),
            output_path: req.output_path,
            log_path,
            stopped,
            jobs: jobs
                .into_iter()
                .filter(|j| j.state != JobState::Exited)
                .collect(),
            tracking,
            cgroup: kv.get("cgroup") == Some(&"1"),
            warnings,
        })
    }

    #[cfg(unix)]
    async fn run_group_only(
        &self,
        req: CallRequest,
        key: String,
        log_path: PathBuf,
        why: String,
    ) -> Result<CallOutcome, JobError> {
        let cancel = Arc::new(AtomicU8::new(0));
        self.inner.calls.lock().insert(
            key.clone(),
            CallRec {
                key: key.clone(),
                call_id: req.call_id.clone(),
                run_id: req.run_id.clone(),
                owner: req.owner.clone(),
                command: req.command.clone(),
                backend: Backend::Group {
                    pgid: 0,
                    shell_line: shell_line(&req),
                },
                tracking: Tracking::ProcessGroup,
                log_path: log_path.clone(),
                jobs: Vec::new(),
                started_announced: false,
                cancel: cancel.clone(),
            },
        );
        let (r2, lp, rot) = (req.clone(), log_path.clone(), self.inner.cfg.rotate_bytes);
        let done = tokio::task::spawn_blocking(move || fallback::run(&r2, &lp, rot, cancel))
            .await
            .map_err(|e| JobError::Launch(e.to_string()))?;
        let done = match done {
            Ok(d) => d,
            Err(e) => {
                self.inner.calls.lock().remove(&key);
                return Err(e);
            }
        };
        // Jobs: live group members whose parent is not itself a member.
        let live: Vec<&procid::ProcInfo> = done
            .live
            .iter()
            .filter(|p| p.pid != done.bash_pid)
            .collect();
        let roots: Vec<&&procid::ProcInfo> = live
            .iter()
            .filter(|p| !live.iter().any(|q| q.pid == p.ppid))
            .collect();
        // A job is first reported with the command it runs, not the shell's: one still between fork and exec
        // gets a short while to exec (as with the supervisor). A subshell that never execs keeps the call's
        // command; either way every later look reads the command again.
        let shell = shell_line(&req);
        let settle_end = std::time::Instant::now() + SETTLE;
        let commands: Vec<String> = loop {
            let read: Vec<(String, bool)> = roots
                .iter()
                .map(|p| {
                    shown_command(p.pid, &shell, &req.command)
                        .unwrap_or_else(|| (req.command.clone(), true))
                })
                .collect();
            if read.iter().all(|(_, settled)| *settled) || std::time::Instant::now() >= settle_end {
                break read.into_iter().map(|(c, _)| c).collect();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        };
        let mut jobs = Vec::new();
        for (n, (p, command)) in roots.iter().zip(commands).enumerate() {
            let procs: Vec<(u32, u64)> = std::iter::once((p.pid, p.start))
                .chain(descendants(&live, p))
                .collect();
            jobs.push(JobInfo {
                id: format!("{key}-{}", n + 1),
                call_id: req.call_id.clone(),
                run_id: req.run_id.clone(),
                owner: req.owner.clone(),
                pid: p.pid,
                pgid: Some(done.pgid),
                command,
                started_at: now_ms(),
                state: JobState::Running,
                exit_code: None,
                signal: None,
                tracking: Tracking::ProcessGroup,
                unattributed: false,
                log_path: Some(log_path.clone()),
                procs,
            });
        }
        {
            let mut calls = self.inner.calls.lock();
            if let Some(rec) = calls.get_mut(&key) {
                rec.backend = Backend::Group {
                    pgid: done.pgid,
                    shell_line: shell,
                };
                rec.jobs = jobs.clone();
                rec.started_announced = true;
            }
        }
        for j in &jobs {
            self.emit(JobEvent::Started(j.clone()));
        }
        self.forget_finished(&key);
        self.ensure_poller();
        Ok(CallOutcome {
            call_id: req.call_id,
            exit_code: done.exit,
            signal: done.signal,
            timed_out: done.timed_out,
            cancelled: done.cancelled,
            output_path: req.output_path,
            log_path,
            stopped: done.stopped.into_iter().map(|(pid, command)| StoppedProcess { pid, command }).collect(),
            jobs,
            tracking: Tracking::ProcessGroup,
            cgroup: false,
            warnings: vec![(
                "supervisor_fallback".into(),
                format!("the job supervisor could not be started ({why}); shell calls use process-group control only"),
            )],
        })
    }

    fn parse_reply(&self, key: &str, reply: &[String]) -> Vec<JobInfo> {
        let (call_id, run_id, owner, log_path, tracking) = {
            let calls = self.inner.calls.lock();
            match calls.get(key) {
                Some(c) => (
                    c.call_id.clone(),
                    c.run_id.clone(),
                    c.owner.clone(),
                    c.log_path.clone(),
                    c.tracking,
                ),
                None => return Vec::new(),
            }
        };
        reply
            .iter()
            .filter(|l| l.starts_with("JOB "))
            .map(|l| {
                let k = client::kv(l);
                let n: u32 = k.get("id").and_then(|v| v.parse().ok()).unwrap_or(0);
                let procs = k
                    .get("procs")
                    .filter(|p| **p != "-")
                    .map(|p| {
                        p.split(',')
                            .filter_map(|x| x.split_once('@'))
                            .filter_map(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
                            .collect()
                    })
                    .unwrap_or_default();
                JobInfo {
                    id: format!("{key}-{n}"),
                    call_id: call_id.clone(),
                    run_id: run_id.clone(),
                    owner: owner.clone(),
                    pid: k.get("pid").and_then(|v| v.parse().ok()).unwrap_or(0),
                    pgid: k.get("pgid").and_then(|v| v.parse().ok()),
                    command: k.get("cmd").map(|c| client::unhex(c)).unwrap_or_default(),
                    started_at: k.get("start").and_then(|v| v.parse().ok()).unwrap_or(0),
                    state: if k.get("state") == Some(&"exited") {
                        JobState::Exited
                    } else {
                        JobState::Running
                    },
                    exit_code: client::opt_i32(k.get("code")),
                    signal: client::opt_i32(k.get("signal")),
                    tracking,
                    unattributed: k.get("unattributed") == Some(&"1"),
                    log_path: Some(log_path.clone()),
                    procs,
                }
            })
            .collect()
    }

    /// Stops a call that is still running, as a timeout would: its own process group only.
    pub async fn cancel_call(&self, call_id: &str) {
        let target = {
            let calls = self.inner.calls.lock();
            calls
                .values()
                .find(|c| c.call_id == call_id)
                .map(|c| (c.backend.server(), c.cancel.clone()))
        };
        match target {
            Some((Some(server), _)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    client::request(&server, "CANCEL", Some(Duration::from_secs(5)))
                })
                .await;
            }
            Some((None, flag)) => flag.store(1, Ordering::SeqCst),
            None => {}
        }
    }

    /// A finished call with no jobs is forgotten; of the finished calls whose jobs have all ended, only the
    /// [`KEPT_FINISHED_CALLS`] that ended last are kept. `key` is the call that just changed: when its jobs have
    /// all ended it counts as the latest to end, so it is never the one dropped.
    fn forget_finished(&self, key: &str) {
        let mut calls = self.inner.calls.lock();
        if calls
            .get(key)
            .is_some_and(|c| c.started_announced && c.jobs.is_empty())
        {
            calls.remove(key);
        }
        let all_ended =
            |c: &CallRec| c.started_announced && c.jobs.iter().all(|j| j.state == JobState::Exited);
        let mut order = self.inner.ended_order.lock();
        let (count, ends) = &mut *order;
        if calls.get(key).is_some_and(all_ended) && !ends.contains_key(key) {
            *count += 1;
            ends.insert(key.to_string(), *count);
        }
        // Calls that ended without passing through here (taken over already ended) count as the oldest.
        let mut ended: Vec<(u64, u64, String)> = calls
            .values()
            .filter(|c| all_ended(c))
            .map(|c| {
                (
                    ends.get(&c.key).copied().unwrap_or(0),
                    c.jobs.iter().map(|j| j.started_at).max().unwrap_or(0),
                    c.key.clone(),
                )
            })
            .collect();
        if ended.len() > KEPT_FINISHED_CALLS {
            ended.sort();
            let drop = ended.len() - KEPT_FINISHED_CALLS;
            for (_, _, key) in ended.into_iter().take(drop) {
                calls.remove(&key);
            }
        }
        ends.retain(|k, _| calls.contains_key(k));
    }

    fn ensure_poller(&self) {
        let mut p = self.inner.poller.lock();
        if p.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
            return;
        }
        let me = self.clone();
        *p = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                me.refresh().await;
                let any_running = me
                    .inner
                    .calls
                    .lock()
                    .values()
                    .any(|c| c.jobs.iter().any(|j| j.state != JobState::Exited));
                if !any_running {
                    break;
                }
            }
        }));
    }

    /// Brings every call's jobs up to date and emits `Ended` for jobs that finished since the last look.
    pub async fn refresh(&self) {
        let targets: Vec<(String, Option<client::Server>)> = {
            let calls = self.inner.calls.lock();
            calls
                .values()
                .filter(|c| {
                    c.started_announced && c.jobs.iter().any(|j| j.state != JobState::Exited)
                })
                .map(|c| (c.key.clone(), c.backend.server()))
                .collect()
        };
        let mut finished: Vec<String> = Vec::new();
        for (key, server) in targets {
            let fresh: Option<Vec<JobInfo>> = match server {
                Some(server) => {
                    let asked = server.clone();
                    let r = tokio::task::spawn_blocking(move || {
                        client::request(&asked, "LIST", Some(Duration::from_secs(5)))
                    })
                    .await
                    .ok();
                    match r {
                        Some(Ok(reply)) => Some(self.parse_reply(&key, &reply)),
                        // A timeout on an established connection to a supervisor that is still there (busy):
                        // nothing is known, nothing changes. A supervisor that cannot be reached (the connection
                        // failed) or is gone leaves the recorded identities.
                        Some(Err(e))
                            if client::timed_out(&e)
                                && server.start != 0
                                && procid::start_time(server.pid) == Some(server.start) =>
                        {
                            continue
                        }
                        _ => None,
                    }
                }
                None => None,
            };
            let mut ended: Vec<JobEvent> = Vec::new();
            {
                let mut calls = self.inner.calls.lock();
                let Some(rec) = calls.get_mut(&key) else {
                    continue;
                };
                let before: Vec<JobLook> = rec
                    .jobs
                    .iter()
                    .filter(|j| j.state != JobState::Exited)
                    .map(|j| (j.id.clone(), sorted(&j.procs), j.command.clone()))
                    .collect();
                match fresh {
                    Some(list) => {
                        for old in rec.jobs.iter_mut().filter(|j| j.state != JobState::Exited) {
                            if let Some(new) = list.iter().find(|n| n.id == old.id) {
                                let was_running = old.state != JobState::Exited;
                                let tracking = old.tracking;
                                *old = new.clone();
                                old.tracking = tracking;
                                if was_running && old.state == JobState::Exited {
                                    ended.push(JobEvent::Ended {
                                        job_id: old.id.clone(),
                                        owner: old.owner.clone(),
                                        exit_code: old.exit_code,
                                        signal: old.signal,
                                    });
                                }
                            }
                        }
                    }
                    None => refresh_by_identity(rec, &mut ended),
                }
                for (id, procs, command) in before {
                    if let Some(j) = rec
                        .jobs
                        .iter()
                        .find(|j| j.id == id && j.state != JobState::Exited)
                    {
                        if sorted(&j.procs) != procs || j.command != command {
                            ended.push(JobEvent::Updated(j.clone()));
                        }
                    }
                }
            }
            if !ended.is_empty() {
                finished.push(key.clone());
            }
            for e in ended {
                self.emit(e);
            }
        }
        for key in finished {
            self.forget_finished(&key);
        }
    }

    /// Every job as of the last look (the poller looks every 200 ms while a job runs), without asking anyone.
    pub fn jobs_now(&self) -> Vec<JobInfo> {
        self.snapshot()
    }

    /// What a store keeps so a later process can find job `job_id` again ([`reattach`](Self::reattach)): its
    /// call's supervisor and the job with its current processes. `None` for an unknown job, or one under
    /// process-group control, which a later process cannot take over.
    pub fn persisted_job(&self, job_id: &str) -> Option<PersistedCall> {
        let calls = self.inner.calls.lock();
        let c = calls
            .values()
            .find(|c| c.jobs.iter().any(|j| j.id == job_id))?;
        let Backend::Supervisor {
            endpoint,
            pid,
            start,
        } = &c.backend
        else {
            return None;
        };
        Some(PersistedCall {
            key: c.key.clone(),
            call_id: c.call_id.clone(),
            run_id: c.run_id.clone(),
            owner: c.owner.clone(),
            command: c.command.clone(),
            endpoint: endpoint.clone(),
            supervisor_pid: *pid,
            supervisor_start: *start,
            tracking: c.tracking,
            log_path: c.log_path.clone(),
            jobs: c.jobs.iter().filter(|j| j.id == job_id).cloned().collect(),
        })
    }

    /// Every job ish knows, running or ended, newest call last.
    pub async fn jobs(&self) -> Vec<JobInfo> {
        self.refresh().await;
        self.snapshot()
    }

    fn snapshot(&self) -> Vec<JobInfo> {
        let calls = self.inner.calls.lock();
        let mut v: Vec<&CallRec> = calls.values().collect();
        v.sort_by_key(|c| c.jobs.first().map(|j| j.started_at).unwrap_or(0));
        v.into_iter().flat_map(|c| c.jobs.clone()).collect()
    }

    /// Jobs started in one run, with their current state (the run result's `background_jobs`).
    pub async fn run_jobs(&self, run_id: &str) -> Vec<JobInfo> {
        self.jobs()
            .await
            .into_iter()
            .filter(|j| j.run_id.as_deref() == Some(run_id))
            .collect()
    }

    /// Ends one job (host control). An unknown id is `JobError::NotFound`; ending an ended job returns it unchanged.
    /// It succeeds only when the job's processes have ended: processes that survive the end are
    /// `JobError::NotEnded` and the job stays listed (`end_all`, the close, reports them as a `cleanup_incomplete`
    /// warning instead).
    pub async fn end_job(&self, job_id: &str) -> Result<JobInfo, JobError> {
        self.refresh().await;
        let (key, ep, ident, taken) = {
            let calls = self.inner.calls.lock();
            let Some(rec) = calls
                .values()
                .find(|c| c.jobs.iter().any(|j| j.id == job_id))
            else {
                return Err(JobError::NotFound(job_id.to_string()));
            };
            let job = rec.jobs.iter().find(|j| j.id == job_id).unwrap();
            if job.state == JobState::Exited {
                return Ok(job.clone());
            }
            (
                rec.key.clone(),
                rec.backend.server(),
                job.procs.clone(),
                job.clone(),
            )
        };
        let n = job_id.rsplit('-').next().unwrap_or("0").to_string();
        let mut pids_left: Vec<u32> = Vec::new();
        let mut by_identity = false;
        match ep {
            _ if self.inner.cfg.test_hooks.end_refused => {
                pids_left = ident.iter().map(|(pid, _)| *pid).collect();
            }
            Some(server) => {
                let reply = tokio::task::spawn_blocking(move || {
                    client::request(&server, &format!("END {n}"), Some(Duration::from_secs(10)))
                })
                .await
                .map_err(|e| JobError::Launch(e.to_string()))?;
                match reply {
                    Ok(lines) => {
                        if lines.first().map(|l| l.starts_with("ERR")).unwrap_or(false) {
                            return Err(JobError::NotFound(job_id.to_string()));
                        }
                        pids_left = warn_pids(&lines);
                    }
                    Err(_) => {
                        // Supervisor gone, unreachable or not answering: fall through to identity control.
                        kill_identity(&ident, &mut pids_left);
                        by_identity = true;
                    }
                }
            }
            None => {
                kill_identity(&ident, &mut pids_left);
                by_identity = true;
            }
        }
        if !pids_left.is_empty() {
            return Err(JobError::NotEnded(format!(
                "processes could not be ended: {pids_left:?}"
            )));
        }
        if by_identity {
            // Ended through its processes' identities, which were checked gone: the job is marked from them, as
            // no supervisor will report it.
            self.mark_ended_by_identity(&key, job_id);
        }
        // Its processes have ended: the signal is recorded before the look that reports the end, so the `Ended`
        // event and this result agree.
        if let Some(job) = self
            .inner
            .calls
            .lock()
            .get_mut(&key)
            .and_then(|rec| rec.jobs.iter_mut().find(|j| j.id == job_id))
        {
            job.signal.get_or_insert(9);
        }
        self.refresh().await;
        self.mark_signalled(&key, Some(job_id), 9);
        let found = self
            .inner
            .calls
            .lock()
            .values()
            .flat_map(|c| c.jobs.iter())
            .find(|j| j.id == job_id)
            .cloned();
        // A concurrent look may already have forgotten its call: the job ended all the same.
        Ok(found.unwrap_or_else(|| JobInfo {
            state: JobState::Exited,
            signal: taken.signal.or(Some(9)),
            procs: Vec::new(),
            ..taken
        }))
    }

    /// `job_id`'s processes were ended through their identities and none is left: the job is exited, with
    /// an `Ended` event, unless a look already reported it.
    fn mark_ended_by_identity(&self, key: &str, job_id: &str) {
        let event = {
            let mut calls = self.inner.calls.lock();
            let Some(job) = calls
                .get_mut(key)
                .and_then(|rec| rec.jobs.iter_mut().find(|j| j.id == job_id))
            else {
                return;
            };
            if job.state == JobState::Exited {
                return;
            }
            job.state = JobState::Exited;
            job.signal.get_or_insert(9);
            job.procs.clear();
            JobEvent::Ended {
                job_id: job.id.clone(),
                owner: job.owner.clone(),
                exit_code: job.exit_code,
                signal: job.signal,
            }
        };
        self.emit(event);
        self.forget_finished(key);
    }

    /// Records the signal ish sent and emits `Ended` for jobs that the refresh did not already report.
    fn mark_signalled(&self, key: &str, job: Option<&str>, sig: i32) {
        {
            let mut calls = self.inner.calls.lock();
            if let Some(rec) = calls.get_mut(key) {
                for j in rec
                    .jobs
                    .iter_mut()
                    .filter(|j| job.map(|id| id == j.id).unwrap_or(true))
                {
                    if j.signal.is_none() && j.state == JobState::Exited {
                        j.signal = Some(sig);
                    }
                }
            }
        }
    }

    /// Ends every job of every call (session close in a non-isolated session; host control).
    pub async fn end_all(&self) -> Vec<JobInfo> {
        self.refresh().await;
        let calls: Vec<EndAllCall> = {
            let calls = self.inner.calls.lock();
            calls
                .values()
                .filter(|c| c.jobs.iter().any(|j| j.state != JobState::Exited))
                .map(|c| {
                    (
                        c.key.clone(),
                        c.backend.server(),
                        c.jobs
                            .iter()
                            .filter(|j| j.state != JobState::Exited)
                            .flat_map(|j| j.procs.clone())
                            .collect(),
                    )
                })
                .collect()
        };
        for (key, ep, procs) in calls {
            let mut left: Vec<u32> = Vec::new();
            match ep {
                Some(server) => {
                    let r = tokio::task::spawn_blocking(move || {
                        client::request(&server, "ENDALL", Some(Duration::from_secs(15)))
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    match r {
                        Some(lines) => left = warn_pids(&lines),
                        None => kill_identity(&procs, &mut left),
                    }
                }
                None => kill_identity(&procs, &mut left),
            }
            if !left.is_empty() {
                self.emit(JobEvent::Warning {
                    code: "cleanup_incomplete".into(),
                    message: format!("processes could not be ended: {left:?}"),
                    pids: left,
                });
            }
            self.mark_signalled(&key, None, 9);
        }
        self.refresh().await;
        let keys: Vec<String> = self.inner.calls.lock().keys().cloned().collect();
        for key in keys {
            self.mark_signalled(&key, None, 9);
        }
        self.snapshot()
    }

    /// A run ended. Without a session and not isolated, its tracked jobs end now; a session keeps them across
    /// turns, and an isolated sandbox keeps them (`keep_background_on_exit`). Returns the run's jobs, ended or not.
    pub async fn finish_run(&self, run_id: &str, has_session: bool) -> Vec<JobInfo> {
        if !self.inner.cfg.isolated && !has_session {
            let ids: Vec<String> = self
                .run_jobs(run_id)
                .await
                .into_iter()
                .filter(|j| j.state != JobState::Exited)
                .map(|j| j.id)
                .collect();
            for id in ids {
                let _ = self.end_job(&id).await;
            }
        }
        self.run_jobs(run_id).await
    }

    /// The session closed: a non-isolated session ends its jobs (each reported as an `Ended` event first).
    pub async fn close_session(&self) -> Vec<JobInfo> {
        if !self.inner.cfg.isolated {
            self.end_all().await;
        }
        self.jobs().await
    }

    /// State to store with the session so a later process can find supervised jobs again. Calls under
    /// process-group-only control are not stored: after a restart none of their jobs can be reattached.
    pub fn persisted(&self) -> Vec<PersistedCall> {
        let calls = self.inner.calls.lock();
        calls
            .values()
            .filter_map(|c| match &c.backend {
                Backend::Supervisor {
                    endpoint,
                    pid,
                    start,
                } => Some(PersistedCall {
                    key: c.key.clone(),
                    call_id: c.call_id.clone(),
                    run_id: c.run_id.clone(),
                    owner: c.owner.clone(),
                    command: c.command.clone(),
                    endpoint: endpoint.clone(),
                    supervisor_pid: *pid,
                    supervisor_start: *start,
                    tracking: c.tracking,
                    log_path: c.log_path.clone(),
                    jobs: c.jobs.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// After an ish restart: if the call's supervisor answers, all control goes through it again. Otherwise each
    /// recorded process is checked by identity: still the same process → `Orphaned` (endable through its
    /// identity), gone → `Exited` with an unknown code.
    ///
    /// Records of one call may come separately (a store keeps one per job): they are merged, and a call this
    /// controller already controls keeps its record (only jobs it does not know are added).
    pub async fn reattach(&self, saved: Vec<PersistedCall>) -> Vec<JobInfo> {
        let mut merged: Vec<PersistedCall> = Vec::new();
        for p in saved {
            match merged.iter_mut().find(|m| m.key == p.key) {
                Some(m) => {
                    for j in p.jobs {
                        if !m.jobs.iter().any(|k| k.id == j.id) {
                            m.jobs.push(j);
                        }
                    }
                }
                None => merged.push(p),
            }
        }
        for p in merged {
            if let Some(rec) = self.inner.calls.lock().get_mut(&p.key) {
                for j in p.jobs {
                    if !rec.jobs.iter().any(|k| k.id == j.id) {
                        rec.jobs.push(j);
                    }
                }
                continue;
            }
            let server = client::Server {
                endpoint: p.endpoint.clone(),
                pid: p.supervisor_pid,
                start: p.supervisor_start,
            };
            let alive = tokio::task::spawn_blocking(move || client::answers(&server))
                .await
                .unwrap_or(false);
            let mut rec = CallRec {
                key: p.key.clone(),
                call_id: p.call_id.clone(),
                run_id: p.run_id.clone(),
                owner: p.owner.clone(),
                command: p.command.clone(),
                backend: Backend::Identity,
                tracking: p.tracking,
                log_path: p.log_path.clone(),
                jobs: p.jobs.clone(),
                started_announced: true,
                cancel: Arc::new(AtomicU8::new(0)),
            };
            if alive {
                rec.backend = Backend::Supervisor {
                    endpoint: p.endpoint.clone(),
                    pid: p.supervisor_pid,
                    start: p.supervisor_start,
                };
            } else {
                for j in rec.jobs.iter_mut().filter(|j| j.state != JobState::Exited) {
                    let live: Vec<(u32, u64)> = j
                        .procs
                        .iter()
                        .copied()
                        .filter(|(pid, start)| procid::may_be_alive(*pid, *start))
                        .collect();
                    if live.is_empty() {
                        j.state = JobState::Exited;
                        j.exit_code = None;
                        j.procs.clear();
                    } else {
                        j.state = JobState::Orphaned;
                        j.procs = live;
                    }
                }
            }
            self.inner.calls.lock().insert(p.key, rec);
        }
        if self
            .inner
            .calls
            .lock()
            .values()
            .any(|c| c.jobs.iter().any(|j| j.state != JobState::Exited))
        {
            self.ensure_poller();
        }
        self.jobs().await
    }
}

fn parse_tracking(s: Option<&str>) -> Tracking {
    match s {
        Some("subreaper") => Tracking::Subreaper,
        Some("session") => Tracking::Session,
        Some("job_object") => Tracking::JobObject,
        _ => Tracking::ProcessGroup,
    }
}

fn warn_pids(lines: &[String]) -> Vec<u32> {
    lines
        .iter()
        .filter(|l| l.starts_with("WARN cleanup_incomplete"))
        .flat_map(|l| {
            let k = client::kv(l.trim_start_matches("WARN cleanup_incomplete"));
            let _ = k;
            l.split("pids=")
                .nth(1)
                .map(|p| {
                    p.split(',')
                        .filter_map(|x| x.trim().parse().ok())
                        .collect::<Vec<u32>>()
                })
                .unwrap_or_default()
        })
        .collect()
}

#[cfg(unix)]
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn descendants(live: &[&procid::ProcInfo], root: &procid::ProcInfo) -> Vec<(u32, u64)> {
    let mut out: Vec<(u32, u64)> = Vec::new();
    let mut frontier = vec![(root.pid, root.start)];
    while let Some((p, ps)) = frontier.pop() {
        // A child cannot have started before its parent: otherwise the pid was reused.
        for c in live.iter().filter(|q| q.ppid == p && q.start >= ps) {
            if out.iter().any(|(x, _)| *x == c.pid) {
                continue;
            }
            out.push((c.pid, c.start));
            frontier.push((c.pid, c.start));
        }
    }
    out
}

/// A group member that descends from a recorded process (its parent is recorded and started no later than
/// the member) and is not recorded itself.
#[cfg(unix)]
fn is_new_child(procs: &[(u32, u64)], m: &procid::ProcInfo) -> bool {
    procs.iter().any(|(p, ps)| *p == m.ppid && m.start >= *ps)
        && !procs.iter().any(|(p, _)| *p == m.pid)
}

/// Each recorded process is signalled only if its start time still matches (SIGKILL / TerminateProcess), with
/// (Unix) the descendants it has now. `left` gets every targeted process that may still run after 2 s.
fn kill_identity(procs: &[(u32, u64)], left: &mut Vec<u32>) {
    kill_identity_with(procs, left, |_p, _s| {
        #[cfg(unix)]
        {
            procid::signal_if_same(_p, _s, libc::SIGSTOP);
            procid::signal_if_same(_p, _s, libc::SIGKILL);
        }
        #[cfg(windows)]
        procid::terminate_if_same(_p, _s);
    });
}

/// [`kill_identity`] with `end` ending each targeted process.
fn kill_identity_with(procs: &[(u32, u64)], left: &mut Vec<u32>, end: impl Fn(u32, u64)) {
    let targets = identity_end(procs, end);
    left.extend(survivors(&targets, procid::may_be_alive));
    left.sort_unstable();
    left.dedup();
}

/// Ends the recorded processes through `end` and returns every process it targeted: on Unix each recorded
/// process still there with its start time, plus its descendants in the same snapshot.
#[cfg(unix)]
fn identity_end(procs: &[(u32, u64)], end: impl Fn(u32, u64)) -> Vec<(u32, u64)> {
    let mut targeted: Vec<(u32, u64)> = Vec::new();
    for (pid, start) in procs {
        let all = procid::all();
        for (p, s) in identity_targets(&all, *pid, *start) {
            end(p, s);
            if !targeted.contains(&(p, s)) {
                targeted.push((p, s));
            }
        }
    }
    targeted
}

#[cfg(windows)]
fn identity_end(procs: &[(u32, u64)], end: impl Fn(u32, u64)) -> Vec<(u32, u64)> {
    for (pid, start) in procs {
        end(*pid, *start);
    }
    procs.to_vec()
}

/// The recorded process `(pid, start)` and its descendants, all from one snapshot: nothing when the snapshot
/// has no live process `pid` with that start time (it exited, or the pid was reused). A recorded process whose
/// pid now belongs to another process is not the job's: neither it nor its children are touched.
#[cfg(unix)]
fn identity_targets(all: &[procid::ProcInfo], pid: u32, start: u64) -> Vec<(u32, u64)> {
    if !all
        .iter()
        .any(|q| q.pid == pid && q.start == start && !q.zombie)
    {
        return Vec::new();
    }
    let mut targets = vec![(pid, start)];
    let mut frontier = vec![(pid, start)];
    while let Some((p, ps)) = frontier.pop() {
        // A child cannot have started before its parent: otherwise the pid was reused.
        for c in all
            .iter()
            .filter(|q| q.ppid == p && q.start >= ps && !q.zombie)
        {
            if !targets.iter().any(|(x, _)| *x == c.pid) {
                targets.push((c.pid, c.start));
                frontier.push((c.pid, c.start));
            }
        }
    }
    targets
}

/// The processes of `targets` still there by `alive`, looked at every 10 ms until none is or 2 s have passed (a
/// killed process can take a while to go, and `TerminateProcess` is asynchronous).
fn survivors(targets: &[(u32, u64)], alive: impl Fn(u32, u64) -> bool) -> Vec<u32> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let left: Vec<u32> = targets
            .iter()
            .filter(|(p, s)| alive(*p, *s))
            .map(|(p, _)| *p)
            .collect();
        if left.is_empty() || std::time::Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A running job's id, processes (sorted) and command, to tell whether a look changed them.
type JobLook = (String, Vec<(u32, u64)>, String);

fn sorted(procs: &[(u32, u64)]) -> Vec<(u32, u64)> {
    let mut v = procs.to_vec();
    v.sort_unstable();
    v
}

/// How long a new job still between fork and exec may take to exec before it is first reported.
#[cfg(unix)]
const SETTLE: Duration = Duration::from_millis(50);

/// The shell's own command line as the OS shows it (the shell path and its arguments).
#[cfg(unix)]
fn shell_line(req: &CallRequest) -> String {
    std::iter::once(req.shell.as_os_str())
        .chain(req.shell_args.iter().map(|a| a.as_os_str()))
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// What a job's process shows as its command (B.0): its own command line. A process the shell forked that has
/// not exec'd yet (a command between fork and exec) or never will (a `( … ) &` subshell) still carries the
/// shell's command line; it shows the call's command instead, and the flag (settled) is false. The supervisor
/// applies the same rule. `None` when the command line cannot be read.
#[cfg(unix)]
fn shown_command(pid: u32, shell_line: &str, call_command: &str) -> Option<(String, bool)> {
    let now = procid::cmdline(pid)?;
    if now == shell_line {
        Some((call_command.to_string(), false))
    } else {
        Some((now, true))
    }
}

/// No supervisor to ask: a job is running while any recorded process keeps its identity.
fn refresh_by_identity(rec: &mut CallRec, ended: &mut Vec<JobEvent>) {
    for j in rec.jobs.iter_mut().filter(|j| j.state != JobState::Exited) {
        #[cfg(unix)]
        {
            // Group-only calls: also pick up new members of the group that descend from a recorded process.
            if let Backend::Group { pgid, shell_line } = &rec.backend {
                let members = procid::group_members(*pgid);
                for m in members {
                    if is_new_child(&j.procs, &m) {
                        j.procs.push((m.pid, m.start));
                    }
                }
                // The command follows the job's process (it may exec later): read again while it runs.
                if procid::start_time(j.pid).is_some_and(|s| j.procs.contains(&(j.pid, s))) {
                    if let Some((now, _)) = shown_command(j.pid, shell_line, &rec.command) {
                        j.command = now;
                    }
                }
            }
        }
        #[cfg(unix)]
        {
            // Group-only calls track the call's process group: a process that left it (`setsid`,
            // `setpgid`) is no longer tracked, even though its pid and start time are unchanged.
            let group = match &rec.backend {
                Backend::Group { pgid, .. } => Some(*pgid),
                _ => None,
            };
            j.procs.retain(|(pid, start)| {
                procid::info(*pid).is_some_and(|p| {
                    !p.zombie && p.start == *start && group.is_none_or(|g| p.pgid == g)
                })
            });
        }
        #[cfg(not(unix))]
        j.procs
            .retain(|(pid, start)| procid::may_be_alive(*pid, *start));
        if j.procs.is_empty() {
            j.state = JobState::Exited;
            ended.push(JobEvent::Ended {
                job_id: j.id.clone(),
                owner: j.owner.clone(),
                exit_code: j.exit_code,
                signal: j.signal,
            });
        }
    }
}

#[allow(unused)]
fn _path(_: &Path) {}

#[cfg(all(test, unix))]
mod reuse_tests {
    use super::*;

    fn pi(pid: u32, ppid: u32, start: u64) -> procid::ProcInfo {
        procid::ProcInfo {
            pid,
            ppid,
            pgid: 1,
            start,
            zombie: false,
        }
    }

    #[test]
    fn a_member_that_started_before_its_recorded_parent_is_not_a_child() {
        let procs = vec![(100u32, 50u64)];
        assert!(is_new_child(&procs, &pi(200, 100, 60)));
        assert!(is_new_child(&procs, &pi(200, 100, 50)));
        // pid 100 was reused: the member predates the recorded process.
        assert!(!is_new_child(&procs, &pi(200, 100, 40)));
        // already recorded
        assert!(!is_new_child(&[(100, 50), (200, 60)], &pi(200, 100, 60)));
    }

    /// A recorded process whose pid now belongs to another process (here the recorded start time is earlier
    /// than the live process's): neither it nor its children are signalled.
    #[test]
    fn kill_identity_leaves_the_children_of_a_reused_pid_alone() {
        let mut parent = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .spawn()
            .unwrap();
        let pid = parent.id();
        let start = procid::start_time(pid).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let child = loop {
            if let Some(c) = procid::all()
                .into_iter()
                .find(|p| p.ppid == pid && !p.zombie)
            {
                break c;
            }
            assert!(std::time::Instant::now() < end, "the child started");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut left = Vec::new();
        kill_identity(&[(pid, start - 1)], &mut left);
        let child_alive = procid::start_time(child.pid) == Some(child.start);
        let parent_alive = parent.try_wait().unwrap().is_none();
        unsafe { libc::kill(child.pid as i32, libc::SIGKILL) };
        let _ = parent.kill();
        let _ = parent.wait();
        assert!(
            child_alive,
            "the child of the other process was not signalled"
        );
        assert!(parent_alive, "the other process was not signalled");
        assert!(left.is_empty(), "{left:?}");
    }

    /// The recorded process and its descendants come from one snapshot: a recorded pid that the snapshot shows
    /// with another start time (reused) or as a zombie has no targets, children included.
    #[test]
    fn identity_targets_check_the_recorded_process_in_the_same_snapshot() {
        let reused = vec![pi(100, 1, 60), pi(200, 100, 70)];
        assert!(identity_targets(&reused, 100, 50).is_empty());
        let mut zombie = pi(100, 1, 50);
        zombie.zombie = true;
        assert!(identity_targets(&[zombie, pi(200, 100, 70)], 100, 50).is_empty());
        let mut same = identity_targets(
            &[pi(100, 1, 50), pi(200, 100, 70), pi(300, 200, 80)],
            100,
            50,
        );
        same.sort();
        assert_eq!(same, vec![(100, 50), (200, 70), (300, 80)]);
    }

    /// Processes that survive the end are all named, the recorded one's descendants included.
    #[test]
    fn processes_left_after_an_identity_end_include_the_descendants_it_targeted() {
        let mut parent = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & sleep 30 & wait"])
            .spawn()
            .unwrap();
        let pid = parent.id();
        struct Cleanup(Vec<u32>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for p in &self.0 {
                    unsafe { libc::kill(*p as i32, libc::SIGKILL) };
                }
            }
        }
        let mut cleanup = Cleanup(Vec::new());
        let start = procid::start_time(pid).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let children = loop {
            let c: Vec<u32> = procid::all()
                .into_iter()
                .filter(|p| p.ppid == pid && !p.zombie)
                .map(|p| p.pid)
                .collect();
            if c.len() == 2 {
                break c;
            }
            assert!(std::time::Instant::now() < end, "the children started");
            std::thread::sleep(Duration::from_millis(10));
        };
        cleanup.0.extend(&children);
        let mut left = Vec::new();
        // Ending is refused: nothing is signalled, so everything targeted survives.
        kill_identity_with(&[(pid, start)], &mut left, |_, _| {});
        let mut expected = vec![pid, children[0], children[1]];
        expected.sort_unstable();
        drop(cleanup);
        let _ = parent.kill();
        let _ = parent.wait();
        assert_eq!(left, expected);
    }

    #[test]
    fn descendants_skip_children_older_than_their_parent() {
        let root = pi(100, 1, 50);
        let kid = pi(200, 100, 60);
        let stale = pi(300, 100, 10);
        let grandkid = pi(400, 200, 70);
        let old_grandkid = pi(500, 200, 55);
        let all = vec![&kid, &stale, &grandkid, &old_grandkid];
        let mut d = descendants(&all, &root);
        d.sort();
        assert_eq!(d, vec![(200, 60), (400, 70)]);
    }
}

#[cfg(test)]
mod controller_tests {
    use super::*;

    #[test]
    fn a_sink_whose_receiver_is_gone_is_removed() {
        let c = JobController::new(JobsConfig::new(std::env::temp_dir(), false));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = calls.clone();
        c.add_event_sink(move |_| {
            n.fetch_add(1, Ordering::SeqCst);
            false
        });
        let warning = || JobEvent::Warning {
            code: "x".into(),
            message: String::new(),
            pids: Vec::new(),
        };
        c.emit(warning());
        c.emit(warning());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(c.inner.sinks.lock().is_empty());
    }

    /// A process that takes a while to go after it was ended is waited for (up to 2 s), not reported left.
    #[test]
    fn survivors_are_looked_for_until_they_are_gone() {
        let started = std::time::Instant::now();
        let gone_at = Duration::from_millis(200);
        let left = survivors(&[(1, 1), (2, 2)], |_, _| started.elapsed() < gone_at);
        assert!(left.is_empty(), "{left:?}");
        assert!(started.elapsed() >= gone_at);
        let started = std::time::Instant::now();
        let left = survivors(&[(1, 1), (2, 2)], |p, _| p == 2);
        assert_eq!(left, vec![2]);
        assert!(started.elapsed() >= Duration::from_secs(2));
    }

    /// A process of this test's own that runs until dropped.
    struct Sleeper(std::process::Child);

    impl Sleeper {
        fn spawn() -> Self {
            #[cfg(unix)]
            let child = std::process::Command::new("sleep").arg("30").spawn();
            #[cfg(windows)]
            let child = std::process::Command::new("ping")
                .args(["-n", "31", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn();
            Sleeper(child.unwrap())
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn job(key: &str, started_at: u64, procs: Vec<(u32, u64)>) -> JobInfo {
        JobInfo {
            id: format!("{key}-1"),
            call_id: key.to_string(),
            run_id: None,
            owner: Some("session-1".into()),
            pid: procs.first().map(|p| p.0).unwrap_or(0),
            pgid: None,
            command: "server".into(),
            started_at,
            state: if procs.is_empty() {
                JobState::Exited
            } else {
                JobState::Running
            },
            exit_code: None,
            signal: None,
            tracking: Tracking::Subreaper,
            unattributed: false,
            log_path: None,
            procs,
        }
    }

    fn call(key: &str, job: JobInfo) -> CallRec {
        CallRec {
            key: key.to_string(),
            call_id: key.to_string(),
            run_id: None,
            owner: job.owner.clone(),
            command: job.command.clone(),
            backend: Backend::Identity,
            tracking: job.tracking,
            log_path: PathBuf::new(),
            jobs: vec![job],
            started_announced: true,
            cancel: Arc::new(AtomicU8::new(0)),
        }
    }

    /// A long-lived controller holds the most finished calls it keeps, plus an older call whose server still
    /// runs. Ending the server succeeds and returns it: its call, the latest to end, is kept, and the oldest
    /// finished call is the one forgotten. Its `Ended` event names its owner.
    #[tokio::test(flavor = "multi_thread")]
    async fn ending_a_job_beside_the_most_finished_calls_kept_returns_it_and_keeps_its_call() {
        let server = Sleeper::spawn();
        let pid = server.0.id();
        let start = procid::start_time(pid).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let c = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
        let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let log = events.clone();
        c.set_event_sink(move |e| log.lock().push(e));
        c.inner.calls.lock().insert(
            "server0000000000".into(),
            call(
                "server0000000000",
                job("server0000000000", 1, vec![(pid, start)]),
            ),
        );
        for i in 0..KEPT_FINISHED_CALLS {
            let key = format!("done{i:012}");
            c.inner.calls.lock().insert(
                key.clone(),
                call(&key, job(&key, 1000 + i as u64, Vec::new())),
            );
            c.forget_finished(&key);
        }
        let ended = c.end_job("server0000000000-1").await.unwrap();
        drop(server);
        assert_eq!(ended.id, "server0000000000-1");
        assert_eq!(ended.state, JobState::Exited);
        let calls = c.inner.calls.lock();
        assert_eq!(calls.len(), KEPT_FINISHED_CALLS);
        assert!(calls.contains_key("server0000000000"));
        assert!(
            !calls.contains_key("done000000000000"),
            "the oldest end is forgotten"
        );
        drop(calls);
        assert!(events.lock().iter().any(|e| matches!(
            e,
            JobEvent::Ended { job_id, owner: Some(owner), .. }
                if job_id == "server0000000000-1" && owner == "session-1"
        )));
    }

    #[test]
    fn call_keys_carry_64_random_bits() {
        let key = short_id();
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// A finished call that left no job is not kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_call_without_jobs_is_not_kept() {
        let shell = crate::shell::resolve_shell();
        if !shell.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
        cfg.cache_dir = Some(dir.path().join("cache"));
        #[cfg(unix)]
        {
            let short = PathBuf::from(format!("/tmp/ish-ct-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&short);
            cfg.runtime_dir = Some(short);
        }
        let c = JobController::new(cfg);
        let req = CallRequest::bash("c1", "true", shell, dir.path(), dir.path().join("c1.out"));
        c.run_call(req).await.unwrap();
        assert!(c.inner.calls.lock().is_empty());
    }
}

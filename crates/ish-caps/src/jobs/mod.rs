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

#[derive(Clone, Debug, PartialEq)]
pub enum JobEvent {
    Started(JobInfo),
    Ended {
        job_id: String,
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
    /// A configuration error (`ISH_JOB_SUPERVISOR` unusable, no bash): never falls back.
    Config(String),
    Launch(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobError::NotFound(id) => write!(f, "job not found: {id}"),
            JobError::Config(m) | JobError::Launch(m) => f.write_str(m),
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
    pub command: String,
    pub endpoint: String,
    pub supervisor_pid: u32,
    pub supervisor_start: u64,
    pub tracking: Tracking,
    pub log_path: PathBuf,
    pub jobs: Vec<JobInfo>,
}

// ─────────────────────────────── controller ───────────────────────────────

type Sink = Arc<dyn Fn(JobEvent) + Send + Sync>;

/// One call snapshot for `end_all`: (call key, supervisor endpoint, (pid, start) pairs).
type EndAllCall = (String, Option<String>, Vec<(u32, u64)>);

enum Backend {
    Supervisor {
        endpoint: String,
        pid: u32,
        start: u64,
    },
    #[cfg(unix)]
    Group { pgid: u32 },
    /// Found after a restart with no supervisor: controlled per recorded process.
    Identity,
}

struct CallRec {
    key: String,
    call_id: String,
    run_id: Option<String>,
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
    sink: parking_lot::Mutex<Option<Sink>>,
    poller: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct JobController {
    inner: Arc<Inner>,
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

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

impl JobController {
    pub fn new(cfg: JobsConfig) -> Self {
        JobController {
            inner: Arc::new(Inner {
                cfg,
                calls: Default::default(),
                sink: Default::default(),
                poller: Default::default(),
            }),
        }
    }

    pub fn isolated(&self) -> bool {
        self.inner.cfg.isolated
    }

    pub fn set_event_sink(&self, sink: impl Fn(JobEvent) + Send + Sync + 'static) {
        *self.inner.sink.lock() = Some(Arc::new(sink));
    }

    fn emit(&self, ev: JobEvent) {
        let s = self.inner.sink.lock().clone();
        if let Some(s) = s {
            s(ev);
        }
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
        let key = short_id();
        if let Some(d) = log_path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Some(d) = req.output_path.parent() {
            let _ = std::fs::create_dir_all(d);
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
        let sup_start = procid::start_time(l.pid).unwrap_or(0);
        let cancel = Arc::new(AtomicU8::new(0));
        self.inner.calls.lock().insert(
            key.clone(),
            CallRec {
                key: key.clone(),
                call_id: req.call_id.clone(),
                run_id: req.run_id.clone(),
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
        let endpoint = l.endpoint.clone();
        let reply = tokio::task::spawn_blocking(move || client::request(&endpoint, "WAIT", None))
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
        // A call whose jobs already ended needs no further bookkeeping.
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
                command: req.command.clone(),
                backend: Backend::Group { pgid: 0 },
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
        let mut jobs = Vec::new();
        for (n, p) in live
            .iter()
            .filter(|p| !live.iter().any(|q| q.pid == p.ppid))
            .enumerate()
        {
            let procs: Vec<(u32, u64)> = std::iter::once((p.pid, p.start))
                .chain(descendants(&live, p))
                .collect();
            jobs.push(JobInfo {
                id: format!("{key}-{}", n + 1),
                call_id: req.call_id.clone(),
                run_id: req.run_id.clone(),
                pid: p.pid,
                pgid: Some(done.pgid),
                command: req.command.clone(),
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
                rec.backend = Backend::Group { pgid: done.pgid };
                rec.jobs = jobs.clone();
                rec.started_announced = true;
            }
        }
        for j in &jobs {
            self.emit(JobEvent::Started(j.clone()));
        }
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
        let (call_id, run_id, log_path, tracking) = {
            let calls = self.inner.calls.lock();
            match calls.get(key) {
                Some(c) => (
                    c.call_id.clone(),
                    c.run_id.clone(),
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
                .map(|c| match &c.backend {
                    Backend::Supervisor { endpoint, .. } => {
                        (Some(endpoint.clone()), c.cancel.clone())
                    }
                    _ => (None, c.cancel.clone()),
                })
        };
        match target {
            Some((Some(ep), _)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    client::request(&ep, "CANCEL", Some(Duration::from_secs(5)))
                })
                .await;
            }
            Some((None, flag)) => flag.store(1, Ordering::SeqCst),
            None => {}
        }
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
        let targets: Vec<(String, Option<String>)> = {
            let calls = self.inner.calls.lock();
            calls
                .values()
                .filter(|c| {
                    c.started_announced && c.jobs.iter().any(|j| j.state != JobState::Exited)
                })
                .map(|c| {
                    (
                        c.key.clone(),
                        if let Backend::Supervisor { endpoint, .. } = &c.backend {
                            Some(endpoint.clone())
                        } else {
                            None
                        },
                    )
                })
                .collect()
        };
        for (key, endpoint) in targets {
            let fresh: Option<Vec<JobInfo>> = match endpoint {
                Some(ep) => {
                    let r = tokio::task::spawn_blocking(move || {
                        client::request(&ep, "LIST", Some(Duration::from_secs(5)))
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    r.map(|reply| self.parse_reply(&key, &reply))
                }
                None => None,
            };
            let mut ended: Vec<JobEvent> = Vec::new();
            {
                let mut calls = self.inner.calls.lock();
                let Some(rec) = calls.get_mut(&key) else {
                    continue;
                };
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
                                        exit_code: old.exit_code,
                                        signal: old.signal,
                                    });
                                }
                            }
                        }
                    }
                    None => refresh_by_identity(rec, &mut ended),
                }
            }
            for e in ended {
                self.emit(e);
            }
        }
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
    pub async fn end_job(&self, job_id: &str) -> Result<JobInfo, JobError> {
        self.refresh().await;
        let (key, ep, ident) = {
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
            let ep = if let Backend::Supervisor { endpoint, .. } = &rec.backend {
                Some(endpoint.clone())
            } else {
                None
            };
            (rec.key.clone(), ep, job.procs.clone())
        };
        let n = job_id.rsplit('-').next().unwrap_or("0").to_string();
        let mut pids_left: Vec<u32> = Vec::new();
        match ep {
            Some(ep) => {
                let reply = tokio::task::spawn_blocking(move || {
                    client::request(&ep, &format!("END {n}"), Some(Duration::from_secs(10)))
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
                        // Supervisor gone: fall through to identity control.
                        kill_identity(&ident, &mut pids_left);
                    }
                }
            }
            None => kill_identity(&ident, &mut pids_left),
        }
        if !pids_left.is_empty() {
            self.emit(JobEvent::Warning {
                code: "cleanup_incomplete".into(),
                message: format!("processes could not be ended: {pids_left:?}"),
                pids: pids_left,
            });
        }
        self.mark_signalled(&key, Some(job_id), 9);
        self.refresh().await;
        self.mark_signalled(&key, Some(job_id), 9);
        let calls = self.inner.calls.lock();
        calls
            .values()
            .flat_map(|c| c.jobs.iter())
            .find(|j| j.id == job_id)
            .cloned()
            .ok_or_else(|| JobError::NotFound(job_id.to_string()))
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
                        if let Backend::Supervisor { endpoint, .. } = &c.backend {
                            Some(endpoint.clone())
                        } else {
                            None
                        },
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
                Some(ep) => {
                    let r = tokio::task::spawn_blocking(move || {
                        client::request(&ep, "ENDALL", Some(Duration::from_secs(15)))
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
    pub async fn reattach(&self, saved: Vec<PersistedCall>) -> Vec<JobInfo> {
        for p in saved {
            let ep = p.endpoint.clone();
            let alive = tokio::task::spawn_blocking(move || client::answers(&ep))
                .await
                .unwrap_or(false);
            let mut rec = CallRec {
                key: p.key.clone(),
                call_id: p.call_id.clone(),
                run_id: p.run_id.clone(),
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
                        .filter(|(pid, start)| procid::start_time(*pid) == Some(*start))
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

/// Each recorded process is signalled only if its start time still matches (SIGKILL / TerminateProcess).
fn kill_identity(procs: &[(u32, u64)], left: &mut Vec<u32>) {
    for (pid, start) in procs {
        #[cfg(unix)]
        {
            // Include descendants the recorded process has now: they are part of the job.
            let mut targets = vec![(*pid, *start)];
            let all = procid::all();
            let mut frontier = vec![(*pid, *start)];
            while let Some((p, ps)) = frontier.pop() {
                for c in all
                    .iter()
                    .filter(|q| q.ppid == p && q.start >= ps && !q.zombie)
                {
                    targets.push((c.pid, c.start));
                    frontier.push((c.pid, c.start));
                }
            }
            for (p, s) in targets {
                procid::signal_if_same(p, s, libc::SIGSTOP);
                procid::signal_if_same(p, s, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            procid::terminate_if_same(*pid, *start);
        }
    }
    std::thread::sleep(Duration::from_millis(50));
    for (pid, start) in procs {
        if procid::start_time(*pid) == Some(*start) {
            left.push(*pid);
        }
    }
}

/// No supervisor to ask: a job is running while any recorded process keeps its identity.
fn refresh_by_identity(rec: &mut CallRec, ended: &mut Vec<JobEvent>) {
    for j in rec.jobs.iter_mut().filter(|j| j.state != JobState::Exited) {
        #[cfg(unix)]
        {
            // Group-only calls: also pick up new members of the group that descend from a recorded process.
            if let Backend::Group { pgid } = &rec.backend {
                let members = procid::group_members(*pgid);
                for m in members {
                    if is_new_child(&j.procs, &m) {
                        j.procs.push((m.pid, m.start));
                    }
                }
            }
        }
        #[cfg(unix)]
        {
            // Group-only calls track the call's process group: a process that left it (`setsid`,
            // `setpgid`) is no longer tracked, even though its pid and start time are unchanged.
            let group = match &rec.backend {
                Backend::Group { pgid } => Some(*pgid),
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
            .retain(|(pid, start)| procid::start_time(*pid) == Some(*start));
        if j.procs.is_empty() {
            j.state = JobState::Exited;
            ended.push(JobEvent::Ended {
                job_id: j.id.clone(),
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

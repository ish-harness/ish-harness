//! Process control for the `bash` tool: per-call job supervisor, background jobs, timeouts that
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
mod end_limits;
#[cfg(unix)]
pub(crate) mod fallback;
#[cfg(windows)]
pub(crate) mod job_object;
mod launch;
#[cfg(all(unix, any(test, ish_test_hooks)))]
pub(crate) use launch::memory_limit_where;
mod launcher;
#[cfg(target_os = "linux")]
mod live_thread;
mod lost;
pub(crate) mod of_run;
pub mod output;
pub mod procid;
#[cfg(windows)]
pub(crate) mod runtime_hold;
pub use launcher::SupervisorLauncher;
pub use of_run::OpenRun;

use crate::output_mask::{OutputMasker, Reach};
use ish_data_plane::redact::Redactor;
use ish_data_plane::tool_backend::ToolWarning;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
    /// The exit code of an ended job. A job ish ended has the code of the kill on every system and under every
    /// kind of control: 128 + the signal, as a shell reports it (137 for `SIGKILL`), and on Windows, which has no
    /// signals, the 1 its processes were terminated with. A job that ended by itself has its first process's code
    /// on Linux only, where the supervisor adopts the job's processes; on macOS the system adopts them and keeps the
    /// status, and on Windows it is not looked up. (A call whose shell a signal ended reports `-signal` instead.)
    pub exit_code: Option<i32>,
    /// The signal that ended the job: ish's own or, on Linux, any other its first process died of.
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
    /// The job has ended with nothing but its record to tell how: a signal ish sent it gives its exit code.
    fn mark_exited(&mut self) {
        self.state = JobState::Exited;
        self.exit_code = self.exit_code.or(self.signal.map(killed_exit_code));
    }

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

/// The exit code of a job ish ended with `signal` ([`JobInfo::exit_code`]).
fn killed_exit_code(signal: i32) -> i32 {
    if cfg!(windows) {
        1
    } else {
        128 + signal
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
        /// The session to tell, when nothing else tells it (its end-all returns what it could not end).
        owner: Option<String>,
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
    /// Unix: the supervisor's ready byte counts as too late, this long after it came.
    #[cfg(all(test, unix))]
    pub late_ready: Option<Duration>,
    /// `end_job` sends nothing, as when ending the job's processes is not permitted: they all survive.
    pub end_refused: bool,
    /// Unix: as on an OS that cannot hold a process to a memory limit (macOS).
    pub memory_unlimitable: bool,
    /// Unix, without a supervisor: the readers take none of the call's output until the shell has ended, and then
    /// only this much later, as readers the machine does not schedule.
    pub output_stall: Option<Duration>,
    /// Unix, without a supervisor: as `output_stall`, and reading the call's output then fails.
    pub output_unreadable: bool,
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
    /// Rotate the background log past this many bytes (10 MB). Not 0: a call with it is refused.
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
    /// Windows: the last argument is put on the shell's command line as it is, for a shell that reads the line
    /// itself (`cmd.exe /C`).
    pub verbatim: bool,
    pub cwd: PathBuf,
    /// The complete environment bash starts with (the supervisor adds nothing).
    pub env: Vec<(OsString, OsString)>,
    pub timeout: Option<Duration>,
    /// The call's full-output file: every byte stdout and stderr receive until the call returns.
    pub output_path: PathBuf,
    /// The file stderr goes to instead, when it is kept apart.
    pub error_path: Option<PathBuf>,
    /// Let go when the command has ended, before the call counts as returned: files that are removed when nobody holds
    /// them. Whoever waits for a call whose caller went away then finds them gone.
    pub(crate) keep: Option<Arc<dyn std::fmt::Debug + Send + Sync>>,
    /// SIGTERM-to-SIGKILL delay on timeout (5 s).
    pub term_grace: Duration,
    /// Resource limits applied to the shell and everything it starts (Unix `setrlimit`).
    pub cpu_seconds: Option<u64>,
    pub memory_bytes: Option<u64>,
    /// A CPU limit that cannot be applied fails the call instead of being skipped.
    pub strict_cpu: bool,
    /// A memory limit that cannot be applied fails the call instead of being skipped.
    pub strict_memory: bool,
    /// What the shell and every job of the call are confined to; the supervisor itself is not. A call whose
    /// confinement cannot be applied fails.
    pub confinement: Option<crate::confine::Confinement>,
    /// Masks what the call leaves in files: that of the run or session it is made in.
    pub(crate) masker: Option<OutputMasker>,
}

impl CallRequest {
    fn masker(&self) -> Option<OutputMasker> {
        let owners = || output_masker(self.owner.as_deref(), None);
        self.masker.clone().or_else(owners)
    }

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
            run_id: current_job_run(),
            owner: current_job_owner().map(|owner| owner.id),
            masker: current_output_masker(),
            shell_args: vec!["-c".into(), command.clone().into()],
            verbatim: false,
            command,
            shell: shell.into(),
            cwd: cwd.into(),
            env: std::env::vars_os().collect(),
            timeout: Some(Duration::from_secs(300)),
            output_path: output_path.into(),
            error_path: None,
            keep: None,
            term_grace: Duration::from_secs(5),
            cpu_seconds: None,
            memory_bytes: None,
            strict_cpu: false,
            strict_memory: false,
            confinement: None,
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
    /// The shell's own command line, kept while a job still shows the call's command (it had not exec'd when it
    /// was last looked at), so its own command can be read without the supervisor. It holds no more than the shell's
    /// path and `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_line: Option<String>,
}

// ─────────────────────────────── owner ───────────────────────────────

/// Who the shell calls of some work belong to: a session.
#[derive(Clone, Debug)]
pub struct JobOwner {
    pub id: String,
    /// How its commands are confined. It goes wherever the owner goes, so no command of a session runs without it.
    pub sandbox: Option<Arc<crate::confine::SessionSandbox>>,
    /// The tool call the work is done for ([`with_job_call`]): its id after those of the calls it was started in (a
    /// subagent's call has an id of its own, which may be another call's). Empty outside a call.
    pub call: Vec<String>,
}

impl JobOwner {
    /// The call `id` as [`Self::call`] has it, asked in that call or where it is made.
    pub fn call_named(&self, id: &str) -> Vec<String> {
        let mut call = self.call.clone();
        if call.last().is_none_or(|last| last != id) {
            call.push(id.to_owned());
        }
        call
    }

    pub(crate) fn confinement(&self) -> Option<Arc<crate::confine::ConfinementSettings>> {
        self.sandbox.as_ref()?.confinement(&self.call)
    }
}

impl From<&str> for JobOwner {
    fn from(id: &str) -> Self {
        JobOwner {
            id: id.to_owned(),
            sandbox: None,
            call: Vec::new(),
        }
    }
}

tokio::task_local! {
    static JOB_OWNER: JobOwner;
}

/// Runs `future` with `owner` (a session) as the owner of the jobs its shell calls start, confined as it says: a
/// [`CallRequest`] made inside takes it, so the session's job host finds them, lists them and can find them
/// again after a restart. `None` runs `future` as it is.
pub async fn with_job_owner<F: std::future::Future>(
    owner: Option<JobOwner>,
    future: F,
) -> F::Output {
    match owner {
        Some(owner) => JOB_OWNER.scope(owner, future).await,
        None => future.await,
    }
}

/// Runs `future` as the tool call `id` of the running task's owner.
pub async fn with_job_call<F: std::future::Future>(id: &str, future: F) -> F::Output {
    let owner = current_job_owner().map(|mut owner| {
        owner.call.push(id.to_owned());
        owner
    });
    let ended = owner.clone();
    let out = with_job_owner(owner, future).await;
    if let Some(JobOwner {
        sandbox: Some(sandbox),
        call,
        ..
    }) = ended
    {
        sandbox.call_ended(&call);
    }
    out
}

/// The owner [`with_job_owner`] set for the running task, if any. Code that moves work to another task or
/// thread reads it first and sets it again there.
pub fn current_job_owner() -> Option<JobOwner> {
    JOB_OWNER.try_with(JobOwner::clone).ok()
}

/// The maskers of the sessions that are open in this process, by session id. Each belongs to its session.
static OUTPUT_MASKERS: parking_lot::Mutex<
    std::collections::BTreeMap<String, (std::sync::Weak<Redactor>, Reach)>,
> = parking_lot::const_mutex(std::collections::BTreeMap::new());

/// What the calls of session `owner` leave in files is masked with `masker` from now on, for as long as the
/// caller keeps it ([`crate::output_mask`]). `reach`: whether it knows the secrets of the session's agent yet; if
/// not, the files are looked at again when it does.
pub fn set_output_masker(owner: &str, masker: &Arc<Redactor>, reach: Reach) {
    let mut maskers = OUTPUT_MASKERS.lock();
    maskers.retain(|_, (masker, _)| masker.strong_count() > 0);
    maskers.insert(owner.to_string(), (Arc::downgrade(masker), reach));
}

/// The masker registered for session `owner`.
fn registered_masker(owner: &str) -> Option<OutputMasker> {
    let (masker, reach) = OUTPUT_MASKERS.lock().get(owner)?.clone();
    let masker = masker.upgrade()?;
    Some(OutputMasker { masker, reach })
}

/// What the session whose work this is hides its secrets with ([`set_output_masker`]): also in a background
/// subagent, which goes on without its turn.
pub fn session_redactor() -> Option<Arc<Redactor>> {
    registered_masker(&current_job_owner()?.id).map(|by| by.masker)
}

/// What masks the files of a call made by session `owner` in a run masked with `run`: the masker of the
/// session, else that of the run. A session has at least one that knows secrets by their form; a run whose
/// results are not masked has none.
pub(crate) fn output_masker(
    owner: Option<&str>,
    run: Option<Arc<Redactor>>,
) -> Option<OutputMasker> {
    let of_run = |masker| OutputMasker {
        masker,
        reach: Reach::Session,
    };
    (owner.and_then(registered_masker))
        .or_else(|| run.map(of_run))
        .or_else(|| owner.map(|_| OutputMasker::default()))
}

tokio::task_local! {
    static RUN_MASKER: Arc<Redactor>;
}

/// Runs `future`, a run whose tool results `masker` masks: what its calls leave in files is masked with it
/// too, unless a session's is ([`set_output_masker`]). `None` runs `future` as it is: a run without one that
/// another started has the masker of that.
pub async fn with_output_masker<F: std::future::Future>(
    masker: Option<Arc<Redactor>>,
    future: F,
) -> F::Output {
    match masker {
        Some(masker) => RUN_MASKER.scope(masker, future).await,
        None => future.await,
    }
}

/// What hides secrets in the results of a run that masks none itself: the session it works for, else the run or the
/// host that started it ([`with_output_masker`]).
pub fn outer_redactor() -> Option<Arc<Redactor>> {
    session_redactor().or_else(|| RUN_MASKER.try_with(|masker| masker.clone()).ok())
}

/// The masker [`with_output_masker`] set for the running task, if any; for a call that is part of no run,
/// that of the host tools at work ([`HostCallbackAtWork`]). Code that moves work to another task or thread reads
/// it first and sets it again there.
pub fn current_run_masker() -> Option<Arc<Redactor>> {
    let set = RUN_MASKER.try_with(|masker| masker.clone()).ok();
    let in_run = || current_job_run().is_some() || current_job_owner().is_some();
    set.or_else(|| (!in_run()).then(HostCallbackAtWork::masker).flatten())
}

/// What hides secrets right now: the masker of the running work and those of the open sessions.
pub fn live_redactors() -> Vec<Arc<Redactor>> {
    let sessions = OUTPUT_MASKERS.lock();
    let open = sessions.values().filter_map(|(masker, _)| masker.upgrade());
    open.chain(current_run_masker()).collect()
}

/// The maskers of the runs whose host callbacks are at work, once for each such call.
static HOST_CALLBACKS: parking_lot::Mutex<Vec<Arc<Redactor>>> =
    parking_lot::const_mutex(Vec::new());

/// A function of the host (a tool, a hook, an approval, a model) is at work for a run, until this is dropped.
/// What it asks of a sandbox comes back from a thread of the host, which does not say what run it is part of:
/// what it leaves in files is masked with the secrets of every run that has such a function at work.
pub struct HostCallbackAtWork(Option<Arc<Redactor>>);

impl HostCallbackAtWork {
    /// To be called where the run is, not on the thread that calls the host.
    pub fn begin() -> Self {
        let masker = current_output_masker().map(|by| by.masker);
        HOST_CALLBACKS.lock().extend(masker.clone());
        Self(masker)
    }

    /// The masker of a call that says no run: with the secrets of all runs that have a function of the host at
    /// work, since any of them may have made it.
    fn masker() -> Option<Arc<Redactor>> {
        let mut maskers = HOST_CALLBACKS.lock().clone();
        maskers.dedup_by(|next, last| Arc::ptr_eq(next, last));
        if maskers.len() < 2 {
            return maskers.pop();
        }
        let all = Redactor::default();
        for masker in &maskers {
            all.join(masker);
        }
        Some(Arc::new(all))
    }
}

impl Drop for HostCallbackAtWork {
    fn drop(&mut self) {
        let Some(masker) = self.0.take() else { return };
        let mut maskers = HOST_CALLBACKS.lock();
        if let Some(at) = maskers.iter().position(|other| Arc::ptr_eq(other, &masker)) {
            maskers.swap_remove(at);
        }
    }
}

/// [`output_masker`] of a call made here.
pub(crate) fn current_output_masker() -> Option<OutputMasker> {
    let owner = current_job_owner().map(|owner| owner.id);
    output_masker(owner.as_deref(), current_run_masker())
}

tokio::task_local! {
    static JOB_RUN: String;
}

/// Runs `future` with `run_id` as the run of the jobs its shell calls start: a [`CallRequest`] made inside
/// takes it, so the run's end ends and lists only its own jobs ([`JobController::finish_run`]), not those of
/// another run on the same sandbox. `None` runs `future` as it is.
pub async fn with_job_run<F: std::future::Future>(run_id: Option<String>, future: F) -> F::Output {
    match run_id {
        Some(run_id) => JOB_RUN.scope(run_id, future).await,
        None => future.await,
    }
}

/// The run [`with_job_run`] set for the running task, if any. Code that moves work to another task or
/// thread reads it first and sets it again there.
pub fn current_job_run() -> Option<String> {
    JOB_RUN.try_with(|run| run.clone()).ok()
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

/// What ending a run did ([`JobController::finish_run`]).
#[derive(Debug, Clone, Default)]
pub struct RunEnd {
    /// The run's jobs, ended or not.
    pub jobs: Vec<JobInfo>,
    /// Processes that survived the end (each also reported as a `cleanup_incomplete` warning).
    pub left: Vec<u32>,
}

impl RunEnd {
    /// The run result's warning naming the processes that survived the end; `None` when none did.
    pub fn warning(&self) -> Option<ToolWarning> {
        survivors_warning(&self.left)
    }
}

/// The warning naming the processes `left` that could not be ended; `None` when there are none.
pub fn survivors_warning(left: &[u32]) -> Option<ToolWarning> {
    (!left.is_empty()).then(|| ToolWarning {
        code: "cleanup_incomplete".into(),
        message: format!("processes could not be ended: {left:?}"),
    })
}

/// How long past a call's own timeout and stop ish waits for its supervisor before it counts it lost.
const LOST_SUPERVISOR_MARGIN: Duration = Duration::from_secs(10);

/// How long one wait for a call without a timeout lasts before its supervisor is asked whether it still answers.
const UNTIMED_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// One call snapshot for `end_all`: (call key, supervisor, (pid, start) pairs, ids of its running jobs, what ends all
/// of it).
type EndAllCall = (
    String,
    Option<client::Server>,
    Vec<(u32, u64)>,
    Vec<String>,
    WholeCall,
);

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
    /// The shell's own command line, which a process it forked keeps until it execs.
    shell_line: Option<String>,
    backend: Backend,
    tracking: Tracking,
    log_path: PathBuf,
    jobs: Vec<JobInfo>,
    started_announced: bool,
    cancel: Arc<AtomicU8>,
    /// The call has not returned yet: its result (and so its jobs) is not recorded.
    pending: bool,
    /// The call's caller went away before it returned (its future was dropped); the call was cancelled.
    abandoned: bool,
    /// How long stopping the call can take (the timeout's grace period and the supervisor's deadlines).
    stop_bound: Duration,
    /// Jobs ish is killing: one that a look finds ended, with no exit code, was ended by that kill.
    killing: Vec<String>,
    /// Ends of the whole call that are running now. They look themselves: the poller leaves the call to them.
    ending: u32,
    /// Masks the call's files once its last job has ended; taken then. None for a call of no session.
    masker: Option<OutputMasker>,
    /// The call's Job Object. Its name is gone with its last handle, so ish holds one of its own.
    #[cfg(windows)]
    job: WholeCall,
}

/// Marks the calls an end of the whole call is working on ([`CallRec::ending`]) for as long as it lives.
struct Ending<'a>(&'a JobController, Vec<String>);

impl<'a> Ending<'a> {
    fn of(controller: &'a JobController, pick: impl Fn(&CallRec) -> bool) -> Self {
        let mut calls = controller.inner.calls.lock();
        let mut keys = Vec::new();
        for rec in calls.values_mut().filter(|c| !c.pending && pick(c)) {
            rec.ending += 1;
            keys.push(rec.key.clone());
        }
        drop(calls);
        Ending(controller, keys)
    }
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let mut calls = self.0.inner.calls.lock();
        for key in &self.1 {
            if let Some(rec) = calls.get_mut(key) {
                rec.ending = rec.ending.saturating_sub(1);
            }
        }
    }
}

/// What ends all of a call without its supervisor: its Job Object on Windows, nothing elsewhere.
type WholeCall = Option<Arc<lost::Shell>>;

impl CallRec {
    fn whole(&self) -> WholeCall {
        #[cfg(windows)]
        return self.job.clone();
        #[cfg(not(windows))]
        None
    }
}

impl CallRec {
    /// A call of `owner` (or any) whose caller went away and that has not returned.
    fn is_abandoned_of(&self, owner: Option<&str>) -> bool {
        self.pending && self.abandoned && owner.is_none_or(|o| self.owner.as_deref() == Some(o))
    }
}

struct Inner {
    cfg: JobsConfig,
    calls: parking_lot::Mutex<HashMap<String, CallRec>>,
    /// Calls whose caller went away while they were still launching (not recorded yet). Locked after `calls`.
    abandoned: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// Calls that are launching (not recorded yet), each with its run: a stop waits for them, so it reaches them. Locked after
    /// `calls`.
    launching: parking_lot::Mutex<HashMap<String, Option<String>>>,
    sinks: parking_lot::Mutex<Vec<Sink>>,
    poller: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// When each finished call's jobs had all ended (an increasing count): the oldest ends are forgotten first.
    ended_order: parking_lot::Mutex<(u64, HashMap<String, u64>)>,
    /// Each running job's processes and command as last announced (`Updated`), and when.
    announced: parking_lot::Mutex<HashMap<String, Announced>>,
    /// Tests only: runs once, after the poller has decided to stop.
    #[cfg(test)]
    poller_stopped: parking_lot::Mutex<Option<PollerHook>>,
}

#[cfg(test)]
type PollerHook = Box<dyn FnOnce(&JobController) + Send>;

struct Announced {
    procs: Vec<(u32, u64)>,
    command: String,
    state: JobState,
    at: Option<std::time::Instant>,
}

/// A running job's change is announced (`Updated`) at once when it is of its root process (there or gone, or
/// the command it runs) or of its state, and otherwise (its other processes) at most this often: one that forks
/// all the time is not a notice (and a session store write) on every look. The latest change is announced once
/// this has passed.
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);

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
                abandoned: Default::default(),
                launching: Default::default(),
                sinks: Default::default(),
                poller: Default::default(),
                ended_order: Default::default(),
                announced: Default::default(),
                #[cfg(test)]
                poller_stopped: Default::default(),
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
    ///
    /// Dropping the returned future (the run was cancelled, the caller's own timeout, a panic) cancels the call
    /// as a timeout would: its own process group is stopped. The call is finished on its own thread whether or
    /// not anyone waits for it, so whatever survives it is a job like any other: announced with `Started`,
    /// listed, endable, and ended by end-all and session close.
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
            let abandoned = self.inner.abandoned.lock();
            loop {
                let key = short_id();
                let mut launching = self.inner.launching.lock();
                if !calls.contains_key(&key)
                    && !abandoned.contains(&key)
                    && !launching.contains_key(&key)
                {
                    launching.insert(key.clone(), req.run_id.clone());
                    of_run::local(req.run_id.as_deref(), &self.inner);
                    break key;
                }
            }
        };
        let returned = Arc::new(AtomicBool::new(false));
        let mut guard = CallGuard {
            controller: self.downgrade(),
            key: key.clone(),
            returned: returned.clone(),
            armed: true,
        };
        let me = self.clone();
        // Made here and not on the thread, so a thread that never runs (the runtime is ending) drops it too.
        let end = CallEnd {
            controller: self.clone(),
            key: key.clone(),
            returned,
        };
        // The whole call (launch, wait, bookkeeping) runs on a blocking thread that this future does not own:
        // dropping the future leaves it running to the call's end, and `guard` cancels the call.
        let result = tokio::task::spawn_blocking(move || {
            let _end = end;
            me.run_call_blocking(req, &key, log_path)
        })
        .await;
        guard.armed = false;
        result.map_err(|e| JobError::Launch(e.to_string()))?
    }

    fn run_call_blocking(
        &self,
        req: CallRequest,
        key: &str,
        log_path: PathBuf,
    ) -> Result<CallOutcome, JobError> {
        // A log that may hold nothing would be rotated without end, with its lock held.
        if self.inner.cfg.rotate_bytes == 0 {
            return Err(JobError::Config(
                "the background log's `rotate_bytes` must be at least 1".into(),
            ));
        }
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
        // A memory limit the OS cannot apply: a required one fails the call here, before anything starts; one
        // that is not required is taken off the request and reported on the result.
        #[cfg(unix)]
        let (req, unlimited) = {
            let mut req = req;
            let enforced =
                !cfg!(target_os = "macos") && !self.inner.cfg.test_hooks.memory_unlimitable;
            let limit = launch::memory_limit_where(enforced, req.memory_bytes, req.strict_memory)?;
            req.memory_bytes = limit.apply;
            (req, limit.dropped)
        };
        #[cfg(not(unix))]
        let unlimited = false;
        #[cfg(not(unix))]
        if req.confinement.is_some() {
            return Err(JobError::Launch(
                "commands cannot be confined on this system".into(),
            ));
        }
        let cfg = &self.inner.cfg;
        let mut outcome = match launch::start(cfg, &req, key, &log_path, cfg.rotate_bytes) {
            Ok(l) => self.run_supervised(req, key, log_path, l),
            Err(launch::LaunchError::Fatal(e)) => Err(e),
            Err(launch::LaunchError::Unavailable(why)) => {
                #[cfg(unix)]
                {
                    self.run_group_only(req, key, log_path, why)
                }
                #[cfg(not(unix))]
                {
                    Err(JobError::Launch(format!(
                        "the job supervisor could not be started: {why}"
                    )))
                }
            }
        }?;
        if unlimited {
            outcome.warnings.push((
                "memory_limit_unavailable".into(),
                "macOS cannot limit a process's memory: the call ran without the sandbox's memory limit"
                    .into(),
            ));
        }
        Ok(outcome)
    }

    /// Records a call that has started. Returns whether its caller already went away (the call is then
    /// cancelled at once).
    fn register(&self, mut rec: CallRec) -> bool {
        let mut calls = self.inner.calls.lock();
        let abandoned = self.inner.abandoned.lock().remove(&rec.key);
        self.inner.launching.lock().remove(&rec.key);
        rec.abandoned = abandoned;
        calls.insert(rec.key.clone(), rec);
        abandoned
    }

    /// The supervisor of call `key` died or stopped answering before the call returned: it is stopped if it still
    /// runs, the shell and what it started are ended without it ([`lost`]), and the call is forgotten.
    fn lost_supervisor(
        &self,
        key: &str,
        server: &client::Server,
        shell: Option<lost::Shell>,
        req: &mut CallRequest,
        error: std::io::Error,
    ) -> JobError {
        lost::stop_supervisor(server.pid, server.start);
        let left = shell
            .as_ref()
            .map(|s| lost::end(s, &req.shell, req.term_grace));
        req.keep = None;
        self.inner.calls.lock().remove(key);
        let what = match left {
            None => "the command's processes could not be found and may still run".to_string(),
            Some(left) if left.is_empty() => shell.as_ref().map_or("", lost::ended).to_string(),
            Some(left) => {
                let what = format!("processes could not be ended: {left:?}");
                self.emit(JobEvent::Warning {
                    code: "cleanup_incomplete".into(),
                    message: what.clone(),
                    pids: left,
                    owner: req.owner.clone(),
                });
                what
            }
        };
        JobError::Launch(format!("lost the job supervisor ({error}); {what}"))
    }

    /// The caller of call `key` went away before it returned: the call is cancelled as a timeout would cancel
    /// it, and finishes on its own thread.
    fn abandon(&self, key: &str, returned: &AtomicBool) {
        let stop = {
            let mut calls = self.inner.calls.lock();
            if returned.load(Ordering::SeqCst) {
                return;
            }
            match calls.get_mut(key) {
                Some(rec) => {
                    rec.abandoned = true;
                    rec.pending
                        .then(|| (rec.backend.server(), rec.cancel.clone()))
                }
                // Still launching: the call is cancelled as soon as it is recorded.
                None => {
                    self.inner.abandoned.lock().insert(key.to_string());
                    None
                }
            }
        };
        if let Some((server, cancel)) = stop {
            detach_stop(server, &cancel, Stop::Cancel);
        }
    }

    fn run_supervised(
        &self,
        mut req: CallRequest,
        key: &str,
        log_path: PathBuf,
        l: launch::Launched,
    ) -> Result<CallOutcome, JobError> {
        let key = key.to_string();
        let sup_start = l.start;
        let server = client::Server {
            endpoint: l.endpoint.clone(),
            pid: l.pid,
            start: sup_start,
        };
        // The shell, first, so the command can be ended without its supervisor if that is lost.
        let shell = lost::shell(&server);
        let abandoned = self.register(CallRec {
            key: key.clone(),
            call_id: req.call_id.clone(),
            run_id: req.run_id.clone(),
            owner: req.owner.clone(),
            command: req.command.clone(),
            shell_line: Some(shell_line(&req)),
            backend: Backend::Supervisor {
                endpoint: l.endpoint.clone(),
                pid: l.pid,
                start: sup_start,
            },
            tracking: Tracking::ProcessGroup,
            log_path: log_path.clone(),
            jobs: Vec::new(),
            started_announced: false,
            cancel: Arc::new(AtomicU8::new(0)),
            pending: true,
            abandoned: false,
            stop_bound: stop_bound(&req),
            killing: Vec::new(),
            ending: 0,
            masker: req.masker(),
            #[cfg(windows)]
            job: lost::job(&server).map(Arc::new),
        });
        if abandoned {
            let _ = send_stop(&server, Stop::Cancel);
        }
        // The supervisor returns by the call's own timeout and the stop after it; past that and a margin it is
        // not answering (stopped, or stuck), and ish stops waiting.
        // A time past what the clock can hold is none.
        let deadline = req.timeout.and_then(|t| {
            std::time::Instant::now()
                .checked_add(t)?
                .checked_add(req.term_grace)?
                .checked_add(LOST_SUPERVISOR_MARGIN)
        });
        let reply = loop {
            // Without a timeout the wait has no end of its own: it is asked again now and then, as long as the
            // supervisor answers.
            let left = deadline.map_or(UNTIMED_WAIT, |d| {
                d.saturating_duration_since(std::time::Instant::now())
                    .max(Duration::from_millis(1))
            });
            match client::request(&server, "WAIT", Some(left)) {
                Ok(reply) => break reply,
                // A failed wait (interrupted, a dropped connection) is asked again while the supervisor runs
                // and its time is not up; it is lost only when it is gone or past its time.
                Err(error) => {
                    // A reply that is too long is as long the next time. The supervisor still answers, so it ends
                    // every process of the call, one that left the group included; then the call is lost.
                    if error.kind() == std::io::ErrorKind::InvalidData {
                        let _ = client::request(&server, "ENDALL", Some(end_limits::ENDALL_REPLY));
                        return Err(self.lost_supervisor(&key, &server, shell, &mut req, error));
                    }
                    let past = match deadline {
                        Some(d) => std::time::Instant::now() >= d,
                        None => !lost::answers(&server),
                    };
                    if !past && lost::running(server.pid, server.start) {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    return Err(self.lost_supervisor(&key, &server, shell, &mut req, error));
                }
            }
        };
        req.keep = None;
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
                warnings.push(call_warning(line));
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
            rec.pending = false;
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
    fn run_group_only(
        &self,
        mut req: CallRequest,
        key: &str,
        log_path: PathBuf,
        why: String,
    ) -> Result<CallOutcome, JobError> {
        let key = key.to_string();
        let cancel = Arc::new(AtomicU8::new(0));
        let abandoned = self.register(CallRec {
            key: key.clone(),
            call_id: req.call_id.clone(),
            run_id: req.run_id.clone(),
            owner: req.owner.clone(),
            command: req.command.clone(),
            shell_line: Some(shell_line(&req)),
            backend: Backend::Group { pgid: 0 },
            tracking: Tracking::ProcessGroup,
            log_path: log_path.clone(),
            jobs: Vec::new(),
            started_announced: false,
            cancel: cancel.clone(),
            pending: true,
            abandoned: false,
            stop_bound: stop_bound(&req),
            killing: Vec::new(),
            ending: 0,
            masker: req.masker(),
            #[cfg(windows)]
            job: None,
        });
        if abandoned {
            cancel.store(1, Ordering::SeqCst);
        }
        let done = fallback::run(
            &req,
            &log_path,
            self.inner.cfg.rotate_bytes,
            cancel,
            &self.inner.cfg.test_hooks,
        );
        req.keep = None;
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
                        .unwrap_or_else(|| (cut_command(req.command.clone()), true))
                })
                .collect();
            if read.iter().all(|(_, settled)| *settled) || std::time::Instant::now() >= settle_end {
                break read.into_iter().map(|(c, _)| c).collect();
            }
            std::thread::sleep(Duration::from_millis(2));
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
                rec.backend = Backend::Group { pgid: done.pgid };
                rec.jobs = jobs.clone();
                rec.started_announced = true;
                rec.pending = false;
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
            warnings: std::iter::once((
                "supervisor_fallback".into(),
                format!("the job supervisor could not be started ({why}); shell calls use process-group control only"),
            ))
            .chain(done.output_error.map(|text| ("output_incomplete".into(), text)))
            .collect(),
        })
    }

    /// Stops every call still running that `pick` selects (`how`), then waits until each has returned, so
    /// the jobs that survived it are listed. Returns the processes that could not be ended (each also reported
    /// as a `cleanup_incomplete` warning).
    async fn stop_calls(&self, pick: impl Fn(&CallRec) -> bool, how: Stop) -> Vec<u32> {
        self.wait_launched().await;
        self.stop_running(pick, how).await
    }

    /// [`Self::stop_calls`] for the calls that are recorded now.
    async fn stop_running(&self, pick: impl Fn(&CallRec) -> bool, how: Stop) -> Vec<u32> {
        let (keys, servers, bound) = {
            let mut calls = self.inner.calls.lock();
            let mut keys = Vec::new();
            let mut servers = Vec::new();
            let mut bound = Duration::ZERO;
            for rec in calls.values_mut().filter(|c| c.pending && pick(c)) {
                keys.push(rec.key.clone());
                bound = bound.max(rec.stop_bound);
                match rec.backend.server() {
                    Some(server) => servers.push(server),
                    // Process-group control: the call's group is all it has, and stopping it ends it.
                    None => rec.cancel.store(1, Ordering::SeqCst),
                }
            }
            (keys, servers, bound)
        };
        if keys.is_empty() {
            return Vec::new();
        }
        let replies = at_once(servers.into_iter().map(Some), move |server| {
            send_stop(server, how)
        })
        .await;
        let mut all_left = Vec::new();
        for lines in replies.into_iter().flatten() {
            let left = warn_pids(&lines);
            if !left.is_empty() {
                all_left.extend(left.iter().copied());
                self.emit(JobEvent::Warning {
                    code: "cleanup_incomplete".into(),
                    message: format!("processes could not be ended: {left:?}"),
                    pids: left,
                    owner: None,
                });
            }
        }
        self.wait_returned(&keys, bound).await;
        all_left
    }

    /// Waits until the calls that are launching now are recorded (or failed to launch), at most as long as a
    /// launch takes: a readiness wait of 10 s for each way to start a supervisor, then its first answer.
    async fn wait_launched(&self) {
        let keys: Vec<String> = self.inner.launching.lock().keys().cloned().collect();
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        while std::time::Instant::now() < deadline {
            let launching = {
                let launching = self.inner.launching.lock();
                keys.iter().any(|k| launching.contains_key(k))
            };
            if !launching {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Waits until none of the calls `keys` is still running (at most `bound`).
    async fn wait_returned(&self, keys: &[String], bound: Duration) {
        let deadline = std::time::Instant::now() + bound;
        loop {
            let running = {
                let calls = self.inner.calls.lock();
                keys.iter().any(|k| calls.get(k).is_some_and(|c| c.pending))
            };
            if !running || std::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether a call of the run `run_id` is recorded or launching.
    pub fn has_run(&self, run_id: &str) -> bool {
        let calls = self.inner.calls.lock();
        let launching = self.inner.launching.lock();
        calls.values().any(|c| c.run_id.as_deref() == Some(run_id))
            || launching.values().any(|r| r.as_deref() == Some(run_id))
    }

    /// How many calls the controller still records (running, or with a job it lists), and calls cancelled
    /// before they were recorded. For tests: a call that ended and left no job is forgotten.
    #[doc(hidden)]
    pub fn recorded_calls(&self) -> usize {
        let calls = self.inner.calls.lock();
        calls.len() + self.inner.abandoned.lock().len()
    }

    /// The supervisors (pid, start time) of the calls still recorded. For tests.
    #[doc(hidden)]
    pub fn supervisors(&self) -> Vec<(u32, u64)> {
        let calls = self.inner.calls.lock();
        calls
            .values()
            .filter_map(|c| c.backend.server().map(|s| (s.pid, s.start)))
            .collect()
    }

    /// Whether a call of `owner` (or any call) whose caller went away (a cancelled run) is still finishing.
    pub fn has_abandoned_calls(&self, owner: Option<&str>) -> bool {
        let calls = self.inner.calls.lock();
        calls.values().any(|c| c.is_abandoned_of(owner))
    }

    /// Waits until every call of `owner` (or every call) whose caller went away has returned (each was
    /// cancelled when its caller went), so the jobs that survived it are listed.
    pub async fn settle_abandoned(&self, owner: Option<&str>) {
        let (keys, bound) = {
            let calls = self.inner.calls.lock();
            let picked: Vec<&CallRec> = calls
                .values()
                .filter(|c| c.is_abandoned_of(owner))
                .collect();
            (
                picked.iter().map(|c| c.key.clone()).collect::<Vec<_>>(),
                picked
                    .iter()
                    .map(|c| c.stop_bound)
                    .max()
                    .unwrap_or_default(),
            )
        };
        if !keys.is_empty() {
            self.wait_returned(&keys, bound).await;
        }
    }

    /// Cancels every call still running (those of `owner`, or all), as a timeout would: each call's own
    /// process group is stopped. Returns when each has returned and the jobs that survived it are listed.
    pub async fn cancel_calls(&self, owner: Option<&str>) {
        let _ = self
            .stop_calls(
                |c| owner.is_none_or(|o| c.owner.as_deref() == Some(o)),
                Stop::Cancel,
            )
            .await;
    }

    /// Ends every process of every call still running (those of `owner`, or all), as end-all does for jobs.
    /// Returns when each call has returned, with the processes that could not be ended.
    pub async fn end_calls(&self, owner: Option<&str>) -> Vec<u32> {
        self.stop_calls(
            |c| owner.is_none_or(|o| c.owner.as_deref() == Some(o)),
            Stop::EndAll,
        )
        .await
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
        // Nothing writes the call's files any more.
        if let Some(call) = calls.get_mut(key).filter(|c| all_ended(c)) {
            let output = crate::output_mask::CallOutput::of_log(&call.log_path);
            if let Some((output, masker)) = output.zip(call.masker.take()) {
                // The session may have been loaded, or got its secrets, since the call began.
                let now = call.owner.as_deref().and_then(registered_masker);
                output.mask_when_ended(now.unwrap_or(masker), call.run_id.clone());
            }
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
        self.inner.announced.lock().retain(|id, _| {
            calls.values().any(|c| {
                c.jobs
                    .iter()
                    .any(|j| j.id == *id && j.state != JobState::Exited)
            })
        });
    }

    /// Whether `job`'s change since it was last announced (at first, since `before`) is announced now: there is
    /// one, and it is of the job's root or state or none was announced in the last [`UPDATE_INTERVAL`].
    fn announce_change(
        &self,
        job: &JobInfo,
        before: (&[(u32, u64)], &str, JobState),
        now: std::time::Instant,
    ) -> bool {
        let procs = sorted(&job.procs);
        let mut announced = self.inner.announced.lock();
        let last = announced
            .entry(job.id.clone())
            .or_insert_with(|| Announced {
                procs: before.0.to_vec(),
                command: before.1.to_string(),
                state: before.2,
                at: None,
            });
        let root = |procs: &[(u32, u64)]| procs.iter().find(|p| p.0 == job.pid).copied();
        let root_or_state = root(&last.procs) != root(&procs)
            || last.command != job.command
            || last.state != job.state;
        if !root_or_state
            && (last.procs == procs
                || last
                    .at
                    .is_some_and(|at| now.duration_since(at) < UPDATE_INTERVAL))
        {
            return false;
        }
        *last = Announced {
            procs,
            command: job.command.clone(),
            state: job.state,
            at: Some(now),
        };
        true
    }

    fn ensure_poller(&self) {
        // A call can finish after the runtime that started it is gone (its caller went away): nothing to poll on.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut p = self.inner.poller.lock();
        if p.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
            return;
        }
        let me = self.clone();
        *p = Some(runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                me.refresh_now(true).await;
                // Decided with the poller's slot held and emptied at once: a call that adds a job after this
                // look finds no poller and starts one.
                let mut slot = me.inner.poller.lock();
                let any_running = me
                    .inner
                    .calls
                    .lock()
                    .values()
                    .any(|c| c.jobs.iter().any(|j| j.state != JobState::Exited));
                if !any_running {
                    *slot = None;
                    drop(slot);
                    #[cfg(test)]
                    if let Some(hook) = me.inner.poller_stopped.lock().take() {
                        hook(&me);
                    }
                    break;
                }
            }
        }));
    }

    /// Brings every call's jobs up to date and emits `Ended` for jobs that finished since the last look. A call
    /// whose caller went away is waited for first, so the jobs that survived it are seen.
    pub async fn refresh(&self) {
        self.settle_abandoned(None).await;
        self.refresh_now(false).await;
    }

    async fn refresh_now(&self, polling: bool) {
        let targets: Vec<(String, Option<client::Server>)> = {
            let calls = self.inner.calls.lock();
            calls
                .values()
                .filter(|c| !(polling && c.ending > 0))
                .filter(|c| {
                    c.started_announced && c.jobs.iter().any(|j| j.state != JobState::Exited)
                })
                .map(|c| (c.key.clone(), c.backend.server()))
                .collect()
        };
        let mut finished: Vec<String> = Vec::new();
        let mut poll = false;
        let replies = at_once(targets.iter().map(|(_, server)| server.clone()), |server| {
            client::request(server, "LIST", Some(Duration::from_secs(5)))
        })
        .await;
        for ((key, server), reply) in targets.into_iter().zip(replies) {
            let fresh: Option<Vec<JobInfo>> = match server {
                Some(server) => {
                    match reply {
                        Some(Ok(reply)) => Some(self.parse_reply(&key, &reply)),
                        // A supervisor that is there and did not answer (busy, its queue of connections full, a
                        // connection that broke): nothing is known, nothing changes. Only one that is not there
                        // leaves the recorded identities.
                        Some(Err(e))
                            if e.kind() != std::io::ErrorKind::NotFound
                                && match server.start {
                                    0 => client::timed_out(&e),
                                    start => lost::running(server.pid, start),
                                } =>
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
                    .map(|j| (j.id.clone(), sorted(&j.procs), j.command.clone(), j.state))
                    .collect();
                match fresh {
                    Some(list) => {
                        for old in rec.jobs.iter_mut().filter(|j| j.state != JobState::Exited) {
                            if let Some(new) = list.iter().find(|n| n.id == old.id) {
                                let was_running = old.state != JobState::Exited;
                                let tracking = old.tracking;
                                *old = new.clone();
                                old.tracking = tracking;
                                if old.state == JobState::Exited
                                    && old.exit_code.is_none()
                                    && rec.killing.contains(&old.id)
                                {
                                    old.signal.get_or_insert(9);
                                    old.mark_exited();
                                }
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
                        // A job the supervisor made after the call returned (a process adopted after its
                        // parent exited unseen, as a double-forked daemon is) is listed and announced too.
                        for mut new in list {
                            if !rec.jobs.iter().any(|j| j.id == new.id) {
                                new.tracking = rec.tracking;
                                if new.state != JobState::Exited {
                                    ended.push(JobEvent::Started(new.clone()));
                                    poll = true;
                                }
                                rec.jobs.push(new);
                            }
                        }
                    }
                    None => refresh_by_identity(rec, &mut ended),
                }
                for (id, procs, command, state) in before {
                    if let Some(j) = rec
                        .jobs
                        .iter()
                        .find(|j| j.id == id && j.state != JobState::Exited)
                    {
                        if self.announce_change(
                            j,
                            (&procs[..], command.as_str(), state),
                            std::time::Instant::now(),
                        ) {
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
        if poll {
            self.ensure_poller();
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
        let jobs: Vec<JobInfo> = c.jobs.iter().filter(|j| j.id == job_id).cloned().collect();
        Some(PersistedCall {
            shell_line: recorded_shell_line(c, &jobs),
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
            jobs,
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
        let (key, ep, ident, taken, whole) = {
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
                // Another job of the call goes on.
                rec.whole().filter(|_| {
                    let running = rec.jobs.iter().filter(|j| j.state != JobState::Exited);
                    !rec.pending && running.count() == 1
                }),
            )
        };
        let n = job_id.rsplit('-').next().unwrap_or("0").to_string();
        let pids_left: Vec<u32>;
        let mut by_identity = false;
        // The supervisor found the job already gone: nothing was signalled, and nothing is recorded as sent.
        let mut already_exited = false;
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
                        already_exited = lines
                            .first()
                            .is_some_and(|l| client::kv(l).get("already_exited") == Some(&"1"));
                    }
                    Err(_) => {
                        // Supervisor gone, unreachable or not answering: fall through to identity control.
                        self.killing(&key, &[job_id.to_string()]);
                        pids_left = kill_identity(ident, whole).await;
                        by_identity = true;
                    }
                }
            }
            None => {
                self.killing(&key, &[job_id.to_string()]);
                pids_left = kill_identity(ident, whole).await;
                by_identity = true;
            }
        }
        if !pids_left.is_empty() {
            if let Some(rec) = self.inner.calls.lock().get_mut(&key) {
                rec.killing.retain(|id| id != job_id);
            }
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
        let signalled = [job_id.to_string()];
        let signalled: &[String] = if already_exited { &[] } else { &signalled };
        self.pre_mark(&key, signalled, 9);
        self.refresh().await;
        self.mark_signalled(&key, signalled, 9);
        let found = self
            .inner
            .calls
            .lock()
            .values()
            .flat_map(|c| c.jobs.iter())
            .find(|j| j.id == job_id)
            .cloned();
        // A concurrent look may already have forgotten its call: the job ended all the same.
        Ok(found.unwrap_or_else(|| {
            let mut job = JobInfo {
                signal: taken.signal.or(Some(9)),
                procs: Vec::new(),
                ..taken
            };
            job.mark_exited();
            job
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
            job.signal.get_or_insert(9);
            job.mark_exited();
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

    /// Notes, before they are killed, that ish is killing `jobs` of call `key`, so a look made meanwhile records
    /// the signal with the end it finds.
    fn killing(&self, key: &str, jobs: &[String]) {
        if let Some(rec) = self.inner.calls.lock().get_mut(key) {
            rec.killing.extend_from_slice(jobs);
        }
    }

    /// Records the signal ish sent to `jobs` (of call `key`), each running when the end started and signalled
    /// by it, on those that have exited. A job that ended by itself keeps no signal.
    fn mark_signalled(&self, key: &str, jobs: &[String], sig: i32) {
        let mut calls = self.inner.calls.lock();
        if let Some(rec) = calls.get_mut(key) {
            for j in rec.jobs.iter_mut().filter(|j| jobs.contains(&j.id)) {
                if j.signal.is_none() && j.state == JobState::Exited {
                    j.signal = Some(sig);
                    j.mark_exited();
                }
            }
        }
    }

    /// Records the signal ish sent to `jobs` before the look that reports their end, so the `Ended` event and the
    /// result agree.
    fn pre_mark(&self, key: &str, jobs: &[String], sig: i32) {
        let mut calls = self.inner.calls.lock();
        if let Some(rec) = calls.get_mut(key) {
            for j in rec.jobs.iter_mut().filter(|j| jobs.contains(&j.id)) {
                j.signal.get_or_insert(sig);
                if j.state == JobState::Exited {
                    j.mark_exited();
                }
            }
        }
    }

    /// Ends every job of every call (session close in a non-isolated session; host control), and every process
    /// of a call whose caller went away before it returned.
    pub async fn end_all(&self) -> Vec<JobInfo> {
        let _ = self.stop_calls(|c| c.abandoned, Stop::EndAll).await;
        let _ = self.end_where(|_| true).await;
        self.snapshot()
    }

    /// Ends every process of the calls of session `owner`, in flight or returned, with the supervisor's
    /// end-all (`cgroup.kill`, or stop-then-kill of every process it tracks; `TerminateJobObject` on Windows),
    /// so a process ish does not list as a job ends too (session close). Returns the processes that survived,
    /// each also reported as a `cleanup_incomplete` warning.
    pub async fn end_owned(&self, owner: &str) -> Vec<u32> {
        let mine = |c: &CallRec| c.owner.as_deref() == Some(owner);
        // Those there are now, returned or not, at the same time: a job does not run on because a call is slow
        // to return. Then what the first look could not end: a call that was still launching, and what a call
        // left that returned meanwhile.
        let (running, returned): (Vec<_>, Vec<_>) = {
            let calls = self.inner.calls.lock();
            let mine = calls.values().filter(|c| mine(c));
            mine.map(|c| (c.key.clone(), c.pending))
                .partition(|(_, pending)| *pending)
        };
        let among =
            |keys: &[(String, bool)], c: &CallRec| keys.iter().any(|(key, _)| *key == c.key);
        let (mut left, ended) = tokio::join!(
            self.stop_running(|c| among(&running, c), Stop::EndAll),
            self.end_where(|c| among(&returned, c)),
        );
        left.extend(ended);
        let later = |c: &CallRec| mine(c) && !among(&running, c) && !among(&returned, c);
        left.extend(self.stop_calls(later, Stop::EndAll).await);
        let rest = |c: &CallRec| mine(c) && !among(&returned, c);
        left.extend(self.end_where(rest).await);
        left
    }

    /// Ends every process of the calls that belong to no session (a run's, left by a run that could not end
    /// them), as [`end_owned`](Self::end_owned) does for a session's (the sandbox is closed).
    pub async fn end_unowned(&self) -> Vec<u32> {
        let free = |c: &CallRec| c.owner.is_none();
        let mut left = self.stop_calls(free, Stop::EndAll).await;
        left.extend(self.end_where(free).await);
        left
    }

    /// End-all for each returned call `pick` selects that has a running job, or whose supervisor still runs
    /// (it tracks a process ish has not listed). Returns the processes that survived.
    async fn end_where(&self, pick: impl Fn(&CallRec) -> bool) -> Vec<u32> {
        let _ending = Ending::of(self, &pick);
        self.refresh().await;
        let calls: Vec<EndAllCall> = {
            let calls = self.inner.calls.lock();
            calls
                .values()
                .filter(|c| !c.pending && pick(c))
                .filter(|c| {
                    c.jobs.iter().any(|j| j.state != JobState::Exited)
                        || c.backend.server().is_some_and(|s| {
                            s.start != 0 && procid::start_time(s.pid) == Some(s.start)
                        })
                })
                .map(|c| {
                    let running = c.jobs.iter().filter(|j| j.state != JobState::Exited);
                    (
                        c.key.clone(),
                        c.backend.server(),
                        running.clone().flat_map(|j| j.procs.clone()).collect(),
                        running.map(|j| j.id.clone()).collect(),
                        c.whole(),
                    )
                })
                .collect()
        };
        let mut all_left = Vec::new();
        let mut signalled: Vec<(String, Vec<String>)> = Vec::new();
        for call in &calls {
            self.killing(&call.0, &call.3);
        }
        let replies = at_once(calls.iter().map(|call| call.1.clone()), |server| {
            client::request(server, "ENDALL", Some(end_limits::ENDALL_REPLY))
        })
        .await;
        for ((key, _, procs, ids, whole), reply) in calls.into_iter().zip(replies) {
            let left = match reply {
                Some(Ok(lines)) => warn_pids(&lines),
                _ => kill_identity(procs, whole).await,
            };
            if !left.is_empty() {
                all_left.extend(left.iter().copied());
                self.emit(JobEvent::Warning {
                    code: "cleanup_incomplete".into(),
                    message: format!("processes could not be ended: {left:?}"),
                    pids: left,
                    owner: None,
                });
            }
            // Only the jobs that were running when the end started were signalled by it.
            self.pre_mark(&key, &ids, 9);
            signalled.push((key, ids));
        }
        self.refresh().await;
        for (key, ids) in &signalled {
            self.mark_signalled(key, ids, 9);
            // A job that survived is not being killed any more: it keeps no signal, neither now nor at an end of its
            // own later.
            if let Some(rec) = self.inner.calls.lock().get_mut(key) {
                rec.killing.retain(|id| !ids.contains(id));
                for job in &mut rec.jobs {
                    if ids.contains(&job.id) && job.state != JobState::Exited {
                        job.signal = None;
                    }
                }
            }
        }
        all_left
    }

    /// A run ended. Without a session and not isolated, its tracked jobs end now (every process of each of its
    /// calls, with the supervisor's end-all); a session keeps them across turns, and an isolated sandbox keeps
    /// them (`keep_background_on_exit`). Only the run's own calls are touched: those made under its run id
    /// ([`with_job_run`]) and owned by no session. Its output files are masked by then, unless one is still
    /// written. Returns the run's jobs, ended or not, and the processes that survived the end.
    pub async fn finish_run(&self, run_id: &str, has_session: bool) -> RunEnd {
        let mut left = Vec::new();
        if !self.inner.cfg.isolated && !has_session {
            let mine = |c: &CallRec| c.run_id.as_deref() == Some(run_id) && c.owner.is_none();
            // A call of the run that never returned (the run was cancelled) ends with the run, as its jobs do.
            left = self.stop_calls(mine, Stop::EndAll).await;
            left.extend(self.end_where(mine).await);
        }
        let jobs = self.run_jobs(run_id).await;
        crate::output_mask::run_masked(run_id).await;
        RunEnd { jobs, left }
    }

    /// The session closed: calls still running are cancelled (as a timeout would) and waited for, then a
    /// non-isolated session ends every process of them and its jobs (each reported as an `Ended` event first).
    pub async fn close_session(&self) -> Vec<JobInfo> {
        if !self.inner.cfg.isolated {
            let _ = self.end_calls(None).await;
            self.end_all().await;
        } else {
            self.cancel_calls(None).await;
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
                    shell_line: recorded_shell_line(c, &c.jobs),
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
                    m.shell_line = m.shell_line.take().or(p.shell_line);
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
                rec.shell_line = rec.shell_line.take().or(p.shell_line);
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
            let asked = server.clone();
            let alive = tokio::task::spawn_blocking(move || client::answers(&asked))
                .await
                .unwrap_or(false);
            let mut rec = CallRec {
                key: p.key.clone(),
                call_id: p.call_id.clone(),
                run_id: p.run_id.clone(),
                owner: p.owner.clone(),
                command: p.command.clone(),
                shell_line: p.shell_line.clone(),
                backend: Backend::Identity,
                tracking: p.tracking,
                log_path: p.log_path.clone(),
                jobs: p.jobs.clone(),
                started_announced: true,
                cancel: Arc::new(AtomicU8::new(0)),
                pending: false,
                abandoned: false,
                stop_bound: Duration::ZERO,
                killing: Vec::new(),
                ending: 0,
                masker: output_masker(p.owner.as_deref(), None),
                #[cfg(windows)]
                job: None,
            };
            if alive {
                #[cfg(windows)]
                {
                    rec.job = lost::job(&server).map(Arc::new);
                }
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

/// How [`JobController::stop_calls`] stops a call that is still running.
#[derive(Clone, Copy)]
enum Stop {
    /// As a timeout does: the call's own process group.
    Cancel,
    /// Every process of the call.
    EndAll,
}

impl Stop {
    fn line(self) -> &'static str {
        match self {
            Stop::Cancel => "CANCEL",
            Stop::EndAll => "ENDALL",
        }
    }

    fn timeout(self) -> Duration {
        match self {
            Stop::Cancel => Duration::from_secs(5),
            Stop::EndAll => end_limits::ENDALL_REPLY,
        }
    }
}

/// Sends `how` to a running call's supervisor and returns its reply. A supervisor that runs but leaves two of them
/// unanswered (stopped, or stuck) is stopped: its call then ends as one whose supervisor is lost ([`lost`]).
/// Asks every one of `servers` at the same time, so that many take no longer than the slowest. Answers in their order;
/// `None` for a call without a supervisor.
async fn at_once<T: Send + 'static>(
    servers: impl Iterator<Item = Option<client::Server>>,
    ask: impl Fn(&client::Server) -> T + Clone + Send + 'static,
) -> Vec<Option<T>> {
    let asked: Vec<_> = servers
        .map(|server| {
            let ask = ask.clone();
            server.map(|server| tokio::task::spawn_blocking(move || ask(&server)))
        })
        .collect();
    let mut answers = Vec::with_capacity(asked.len());
    for asked in asked {
        answers.push(match asked {
            Some(asked) => asked.await.ok(),
            None => None,
        });
    }
    answers
}

fn send_stop(server: &client::Server, how: Stop) -> Vec<String> {
    for _ in 0..2 {
        match client::request(server, how.line(), Some(how.timeout())) {
            Ok(lines) => return lines,
            Err(_) if lost::running(server.pid, server.start) => {}
            Err(_) => return Vec::new(),
        }
    }
    lost::stop_supervisor(server.pid, server.start);
    Vec::new()
}

/// The thread a cancel is sent from; an error when none can be made (or a test says so).
fn canceller() -> std::io::Result<std::thread::Builder> {
    #[cfg(test)]
    if NO_THREADS.with(std::cell::Cell::get) {
        return Err(std::io::ErrorKind::WouldBlock.into());
    }
    Ok(std::thread::Builder::new().name("ish-cancel".into()))
}

#[cfg(test)]
thread_local! {
    /// Set by a test: no thread can be made from this one.
    static NO_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A `WARN <code> …` line of a supervisor's reply as a warning (code, message).
fn call_warning(line: &str) -> (String, String) {
    let left = warn_pids(std::slice::from_ref(&line.to_string()));
    if !left.is_empty() {
        return (
            "cleanup_incomplete".into(),
            format!("processes could not be ended: {left:?}"),
        );
    }
    let rest = line.trim_start_matches("WARN ");
    let code = rest.split(' ').next().unwrap_or_default().to_string();
    let message = match client::kv(rest).get("text") {
        Some(text) => client::unhex(text),
        None => rest.to_string(),
    };
    (code, message)
}

/// Sends `how` to a running call without waiting for the answer (from a `Drop`, which cannot wait).
fn detach_stop(server: Option<client::Server>, cancel: &AtomicU8, how: Stop) {
    match server {
        Some(server) => {
            let to = server.clone();
            let thread = canceller().and_then(|b| {
                b.spawn(move || {
                    let _ = send_stop(&to, how);
                })
            });
            // No thread can be made (the command used up the user's processes, say): asked from here. The
            // supervisor answers a cancel at once.
            if thread.is_err() {
                let _ = client::request(&server, how.line(), Some(Duration::from_secs(2)));
            }
        }
        None => cancel.store(1, Ordering::SeqCst),
    }
}

/// How long stopping a call can take: the timeout's grace period, the supervisor's 2 s deadline for the group
/// after `SIGKILL`, and a margin for collecting the result.
fn stop_bound(req: &CallRequest) -> Duration {
    req.term_grace + Duration::from_secs(5)
}

/// Cancels a call whose caller went away before it returned (the future of `run_call` was dropped).
struct CallGuard {
    controller: WeakJobController,
    key: String,
    returned: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(controller) = self.controller.upgrade() {
            controller.abandon(&self.key, &self.returned);
        }
    }
}

/// Marks a call returned when its thread ends, a panic included: nothing waits for it after that.
struct CallEnd {
    controller: JobController,
    key: String,
    returned: Arc<AtomicBool>,
}

impl Drop for CallEnd {
    fn drop(&mut self) {
        let mut calls = self.controller.inner.calls.lock();
        if let Some(rec) = calls.get_mut(&self.key) {
            rec.pending = false;
        }
        self.controller.inner.abandoned.lock().remove(&self.key);
        self.controller.inner.launching.lock().remove(&self.key);
        self.returned.store(true, Ordering::SeqCst);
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
/// (Unix) the descendants it has now, or (Windows) all of the call by `whole`, which holds what was started since.
/// Returns every targeted process that may still run after 2 s.
async fn kill_identity(procs: Vec<(u32, u64)>, whole: WholeCall) -> Vec<u32> {
    #[cfg(windows)]
    let left = match whole {
        Some(job) => tokio::task::spawn_blocking(move || lost::end_members(&job)).await,
        None => Ok(Vec::new()),
    };
    #[cfg(not(windows))]
    let _ = whole;
    let mut ended = kill_identity_with(procs, |_p, _s| {
        #[cfg(unix)]
        {
            procid::signal_if_same(_p, _s, libc::SIGSTOP);
            procid::signal_if_same(_p, _s, libc::SIGKILL);
        }
        #[cfg(windows)]
        procid::terminate_if_same(_p, _s);
    })
    .await;
    #[cfg(windows)]
    ended.extend(left.unwrap_or_default());
    ended.sort_unstable();
    ended.dedup();
    ended
}

/// [`kill_identity`] with `end` ending each targeted process. The look at the process table and the wait for the
/// end run on the blocking pool, not on the caller's async thread.
async fn kill_identity_with(
    procs: Vec<(u32, u64)>,
    end: impl Fn(u32, u64) + Send + 'static,
) -> Vec<u32> {
    let recorded = procs.clone();
    let ended = tokio::task::spawn_blocking(move || {
        let targets = identity_end(&procs, end);
        survivors(&targets, procid::may_be_alive)
    })
    .await;
    // Not run (the runtime is shutting down): what is still there was not ended.
    let mut left = ended.unwrap_or_else(|_| {
        let alive = recorded
            .iter()
            .filter(|(p, s)| procid::may_be_alive(*p, *s));
        alive.map(|(p, _)| *p).collect()
    });
    left.sort_unstable();
    left.dedup();
    left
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

/// A running job's id, processes (sorted), command and state, to tell whether a look changed them.
type JobLook = (String, Vec<(u32, u64)>, String, JobState);

fn sorted(procs: &[(u32, u64)]) -> Vec<(u32, u64)> {
    let mut v = procs.to_vec();
    v.sort_unstable();
    v
}

/// How long a new job still between fork and exec may take to exec before it is first reported.
#[cfg(unix)]
const SETTLE: Duration = Duration::from_millis(50);

/// The shell's own command line as the OS shows it (the shell path and its arguments).
fn shell_line(req: &CallRequest) -> String {
    std::iter::once(req.shell.as_os_str())
        .chain(req.shell_args.iter().map(|a| a.as_os_str()))
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Whether `job` still shows its call's command: its process had not exec'd when it was last looked at.
#[cfg(unix)]
fn shows_call_command(job: &JobInfo, call_command: &str) -> bool {
    job.command == cut_command(call_command.to_string())
}

/// The shell's command line as a record of `jobs` of call `rec` keeps it: only while one of them that has not
/// exited still shows the call's command.
fn recorded_shell_line(rec: &CallRec, jobs: &[JobInfo]) -> Option<String> {
    #[cfg(unix)]
    let needed = jobs
        .iter()
        .any(|j| j.state != JobState::Exited && shows_call_command(j, &rec.command));
    // Windows reads no command line without the supervisor.
    #[cfg(not(unix))]
    let needed = {
        let _ = jobs;
        false
    };
    rec.shell_line.clone().filter(|_| needed)
}

/// What a job's process shows as its command: its own command line. A process the shell forked that has
/// not exec'd yet (a command between fork and exec) or never will (a `( … ) &` subshell) still carries the
/// shell's command line; it shows the call's command instead, and the flag (settled) is false. The supervisor
/// applies the same rule. `None` when the command line cannot be read. What it returns is cut ([`cut_command`]).
#[cfg(unix)]
fn shown_command(pid: u32, shell_line: &str, call_command: &str) -> Option<(String, bool)> {
    let now = procid::cmdline(pid)?;
    if now == shell_line {
        Some((cut_command(call_command.to_string()), false))
    } else {
        Some((cut_command(now), true))
    }
}

/// A command as a job or a stopped process is listed with it: at most 4 KiB, cut at a character boundary, a cut
/// one ending in `…`. The supervisor applies the same rule.
#[cfg(unix)]
fn cut_command(mut command: String) -> String {
    const MOST: usize = 4096;
    if command.len() > MOST {
        let mut end = MOST - "…".len();
        while !command.is_char_boundary(end) {
            end -= 1;
        }
        command.truncate(end);
        command.push('…');
    }
    command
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
            // The command follows the job's process (it may exec later). A group-only call reads it again while
            // it runs; a supervised one while the job still shows the call's command, its supervisor's other
            // readings standing.
            let follows =
                matches!(rec.backend, Backend::Group { .. }) || shows_call_command(j, &rec.command);
            if let Some(shell_line) = rec.shell_line.as_deref().filter(|_| follows) {
                // Identity first: a pid that was given to another process is never read, and what was read is
                // kept only if the pid was still the job's after it.
                let same = |j: &JobInfo| {
                    procid::start_time(j.pid).is_some_and(|s| j.procs.contains(&(j.pid, s)))
                };
                if same(j) {
                    if let Some((now, _)) = shown_command(j.pid, shell_line, &rec.command) {
                        if same(j) {
                            j.command = now;
                        }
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
            j.procs.retain(|(pid, start)| match procid::info(*pid) {
                Some(p) => !p.zombie && p.start == *start && group.is_none_or(|g| p.pgid == g),
                // Not described to this user: not known to be gone.
                None => procid::may_be_alive(*pid, *start),
            });
        }
        #[cfg(not(unix))]
        j.procs
            .retain(|(pid, start)| procid::may_be_alive(*pid, *start));
        if j.procs.is_empty() {
            if rec.killing.contains(&j.id) {
                j.signal.get_or_insert(9);
            }
            j.mark_exited();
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
    #[tokio::test]
    async fn kill_identity_leaves_the_children_of_a_reused_pid_alone() {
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
        let left = kill_identity(vec![(pid, start - 1)], None).await;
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
    #[tokio::test]
    async fn processes_left_after_an_identity_end_include_the_descendants_it_targeted() {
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
        // Ending is refused: nothing is signalled, so everything targeted survives. The wait for it leaves the
        // async thread (this runtime's only one) free.
        let mut left = None;
        let mut turns = 0;
        let ending = kill_identity_with(vec![(pid, start)], |_, _| {});
        tokio::pin!(ending);
        while left.is_none() {
            tokio::select! {
                ended = &mut ending => left = Some(ended),
                () = tokio::time::sleep(Duration::from_millis(20)) => turns += 1,
            }
        }
        assert!(turns > 1, "the async thread was blocked ({turns} turns)");
        let mut expected = vec![pid, children[0], children[1]];
        expected.sort_unstable();
        drop(cleanup);
        let _ = parent.kill();
        let _ = parent.wait();
        assert_eq!(left, Some(expected));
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
            owner: None,
        };
        c.emit(warning());
        c.emit(warning());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(c.inner.sinks.lock().is_empty());
    }

    /// A controller with its own folder and a `bash` request for `command`; `None` without bash (never in CI).
    fn real(command: &str) -> Option<(tempfile::TempDir, JobController, CallRequest)> {
        let shell = crate::shell::resolve_shell();
        if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
            assert!(std::env::var_os("CI").is_none(), "bash is missing");
            return None;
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
        let mut req =
            CallRequest::bash("c1", command, shell, dir.path(), dir.path().join("c1.out"));
        req.term_grace = Duration::from_millis(600);
        Some((dir, JobController::new(cfg), req))
    }

    /// A timeout longer than the clock or the supervisor's milliseconds can hold is as long as they can: the first
    /// overflowed the time ish waits until, after the command had started, the second came out as 1 ms.
    #[tokio::test]
    async fn a_timeout_past_the_clock_neither_panics_nor_wraps() {
        for timeout in [
            Duration::MAX,
            Duration::new(18_446_744_073_709_551, 617_000_000),
        ] {
            let Some((_dir, c, mut req)) = real("sleep 0.3; echo done") else {
                return;
            };
            req.timeout = Some(timeout);
            let out = c.run_call(req.clone()).await.unwrap();
            assert!(!out.timed_out, "{timeout:?}");
            assert_eq!(out.exit_code, Some(0), "{timeout:?}");
            let printed = std::fs::read_to_string(&req.output_path).unwrap();
            assert_eq!(printed, "done\n", "{timeout:?}");
        }
    }

    /// A supervisor that reports ready just after ish stopped waiting never ran the command: without one, ish runs
    /// it, and that is its only run.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_supervisor_that_is_ready_too_late_has_not_run_the_command() {
        let Some((dir, c, req)) = real("echo ran >> runs") else {
            return;
        };
        let mut cfg = c.inner.cfg.clone();
        cfg.test_hooks.late_ready = Some(Duration::from_secs(1));
        let out = JobController::new(cfg).run_call(req).await.unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(
            out.warnings
                .iter()
                .any(|(code, _)| code == "supervisor_fallback"),
            "{:?}",
            out.warnings
        );
        let runs = std::fs::read_to_string(dir.path().join("runs")).unwrap();
        assert_eq!(runs, "ran\n");
    }

    /// Drives `call` until its supervisor is recorded.
    async fn recorded<F: std::future::Future + Unpin>(
        c: &JobController,
        call: &mut F,
    ) -> client::Server {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let returned = tokio::time::timeout(Duration::from_millis(20), &mut *call).await;
            assert!(returned.is_err(), "the call returned early");
            let calls = c.inner.calls.lock();
            if let Some(server) = calls.values().find_map(|r| r.backend.server()) {
                return server;
            }
            assert!(std::time::Instant::now() < end, "no supervisor is recorded");
        }
    }

    /// The caller goes away when no thread can be made: the cancel is still delivered, so the call ends.
    #[tokio::test]
    async fn a_cancel_is_delivered_when_no_thread_can_be_made() {
        let Some((_dir, c, req)) = real("sleep 300") else {
            return;
        };
        let mut call = Box::pin(c.run_call(req));
        recorded(&c, &mut call).await;
        NO_THREADS.with(|n| n.set(true));
        drop(call);
        NO_THREADS.with(|n| n.set(false));
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let ended = loop {
            if !c.inner.calls.lock().values().any(|r| r.pending) {
                break true;
            }
            if std::time::Instant::now() >= end {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        c.close_session().await;
        assert!(ended, "the dropped call was never cancelled");
    }

    /// A call whose thread never runs (the runtime is ending) is no longer counted as launching.
    #[test]
    fn a_call_whose_thread_never_runs_is_not_left_launching() {
        let Some((_dir, c, req)) = real("echo hi") else {
            return;
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let _in_runtime = handle.enter();
        let mut call = Box::pin(c.run_call(req));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let answer = std::future::Future::poll(call.as_mut(), &mut context);
        assert!(
            matches!(answer, std::task::Poll::Ready(Err(JobError::Launch(_)))),
            "{answer:?}"
        );
        assert!(c.inner.launching.lock().is_empty());
    }

    /// A call without a timeout is waited for as long as it runs, past the end of one wait.
    #[tokio::test]
    async fn a_call_without_a_timeout_is_waited_for_past_one_wait() {
        let Some((_dir, c, mut req)) = real("sleep 3; exit 4") else {
            return;
        };
        req.timeout = None;
        let out = c.run_call(req).await.unwrap();
        assert_eq!(out.exit_code, Some(4));
    }

    /// A call without a timeout whose supervisor stops answering returns an error instead of waiting for ever.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_call_without_a_timeout_returns_when_its_supervisor_stops_answering() {
        let Some((_dir, c, mut req)) = real("sleep 300") else {
            return;
        };
        req.timeout = None;
        let mut call = Box::pin(c.run_call(req));
        let server = recorded(&c, &mut call).await;
        let _ = procid::signal_if_same(server.pid, server.start, libc::SIGSTOP);
        let returned = tokio::time::timeout(Duration::from_secs(60), &mut call).await;
        let _ = procid::signal_if_same(server.pid, server.start, libc::SIGCONT);
        drop(call);
        c.close_session().await;
        let error = returned.expect("the call returns").unwrap_err();
        assert!(matches!(error, JobError::Launch(_)), "{error:?}");
    }

    #[test]
    fn a_supervisors_warning_keeps_its_code_and_its_text_is_readable() {
        assert_eq!(
            call_warning("WARN output_incomplete text=6e6f207370616365"),
            ("output_incomplete".into(), "no space".into())
        );
        let (code, message) = call_warning("WARN cleanup_incomplete pids=12,13");
        assert_eq!(code, "cleanup_incomplete");
        assert_eq!(message, "processes could not be ended: [12, 13]");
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
            let child = child.unwrap();
            // Linux releases the spawner before the new program's command line can be read: wait until it can.
            #[cfg(target_os = "linux")]
            while std::fs::read(format!("/proc/{}/cmdline", child.id())).is_ok_and(|c| c.is_empty())
            {
                std::thread::yield_now();
            }
            Sleeper(child)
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
            shell_line: None,
            backend: Backend::Identity,
            tracking: job.tracking,
            log_path: PathBuf::new(),
            jobs: vec![job],
            started_announced: true,
            cancel: Arc::new(AtomicU8::new(0)),
            pending: false,
            abandoned: false,
            stop_bound: Duration::ZERO,
            killing: Vec::new(),
            ending: 0,
            masker: None,
            #[cfg(windows)]
            job: None,
        }
    }

    /// The jobs of a session are told to end also while one of its calls does not return.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_ends_while_a_call_of_its_session_does_not_return() {
        let dir = tempfile::tempdir().unwrap();
        let c = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let pid = child.id();
        let procs = vec![(pid, procid::start_time(pid).unwrap())];
        let mut stuck = call("stuck", job("stuck", 1, Vec::new()));
        stuck.pending = true;
        stuck.stop_bound = Duration::from_secs(3600);
        c.inner.calls.lock().insert("stuck".into(), stuck);
        let runs = call("runs", job("runs", 2, procs));
        c.inner.calls.lock().insert("runs".into(), runs);
        let exit = tokio::task::spawn_blocking(move || child.wait().unwrap());
        tokio::select! {
            _ = c.end_owned("session-1") => panic!("the call has returned"),
            exit = tokio::time::timeout(Duration::from_secs(60), exit) => {
                assert!(!exit.expect("the job still runs").unwrap().success());
            }
        }
    }

    /// Whoever asks for the jobs of one owner waits for that owner's cancelled calls, not for another's.
    #[tokio::test]
    async fn only_the_cancelled_calls_of_the_owner_are_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let c = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
        let mut rec = call("stops", job("stops", 1, Vec::new()));
        rec.owner = Some("a".into());
        rec.pending = true;
        rec.abandoned = true;
        rec.stop_bound = Duration::from_secs(3600);
        c.inner.calls.lock().insert("stops".into(), rec);
        for (owner, waits) in [(Some("a"), true), (None, true), (Some("b"), false)] {
            assert_eq!(c.has_abandoned_calls(owner), waits, "{owner:?}");
            let settled = tokio::select! {
                biased;
                () = c.settle_abandoned(owner) => true,
                () = std::future::ready(()) => false,
            };
            assert_eq!(settled, !waits, "{owner:?}");
        }
    }

    /// The files of a call whose caller went away are removed while the call still counts as running, so whoever waits
    /// for it finds them gone. The removal is held still here to look.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_nobody_waits_for_returns_after_its_files_are_gone() {
        use std::sync::mpsc::{channel, Receiver, Sender};
        #[derive(Debug)]
        struct Held(Sender<()>, parking_lot::Mutex<Receiver<()>>);
        impl Drop for Held {
            fn drop(&mut self) {
                let _ = self.0.send(());
                let _ = self.1.lock().recv_timeout(Duration::from_secs(60));
            }
        }
        for without_supervisor in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
            cfg.cache_dir = Some(dir.path().join("cache"));
            cfg.test_hooks.supervisor_unavailable = without_supervisor;
            let c = JobController::new(cfg);
            let (removing, removal) = channel();
            let (go_on, told) = channel();
            let output = dir.path().join("out");
            let mut req = CallRequest::bash("held", "sleep 60", "/bin/sh", dir.path(), output);
            req.keep = Some(Arc::new(Held(removing, parking_lot::Mutex::new(told))));
            tokio::select! {
                ended = c.run_call(req) => panic!("the command ended: {ended:?}"),
                () = async {
                    while c.recorded_calls() == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
            let removal = tokio::task::spawn_blocking(move || {
                removal.recv_timeout(Duration::from_secs(60)).unwrap();
            });
            removal.await.unwrap();
            assert!(c.has_abandoned_calls(None), "{without_supervisor}");
            go_on.send(()).unwrap();
            c.settle_abandoned(None).await;
            assert!(!c.has_abandoned_calls(None), "{without_supervisor}");
        }
    }

    /// A supervisor that runs and breaks off a request ended nothing: its job keeps its state. One that is not there
    /// leaves the job to its recorded processes, which are gone.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_supervisor_that_is_not_there_ends_the_record_of_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("s");
        let listener = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
        std::thread::spawn(move || listener.incoming().for_each(drop));
        let pid = std::process::id();
        let start = procid::start_time(pid).unwrap();
        let controller = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
        let mut rec = call("broken", job("broken", 1, vec![(pid, start + 1)]));
        rec.backend = Backend::Supervisor {
            endpoint: endpoint.to_string_lossy().into_owned(),
            pid,
            start,
        };
        controller.inner.calls.lock().insert("broken".into(), rec);
        controller.refresh_now(false).await;
        assert_eq!(controller.snapshot()[0].state, JobState::Running);
        std::fs::remove_file(&endpoint).unwrap();
        controller.refresh_now(false).await;
        assert_eq!(controller.snapshot()[0].state, JobState::Exited);
    }

    /// A look made while ish kills a job, before the kill has returned, records the kill with the end it finds.
    #[cfg(unix)]
    #[test]
    fn a_look_during_a_kill_records_the_signal_and_the_code() {
        let pid = std::process::id();
        let start = procid::start_time(pid).unwrap();
        for (killing, outcome) in [(true, (Some(137), Some(9))), (false, (None, None))] {
            let mut rec = call("k", job("k", 1, vec![(pid, start + 1)]));
            if killing {
                rec.killing.push(rec.jobs[0].id.clone());
            }
            let mut ended = Vec::new();
            refresh_by_identity(&mut rec, &mut ended);
            assert_eq!((rec.jobs[0].exit_code, rec.jobs[0].signal), outcome);
        }
    }

    /// A job that survived the end of its session's jobs is not one ish is killing any longer: an end of its own
    /// records no signal.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_that_survived_the_end_is_not_being_killed_any_more() {
        use std::io::{BufRead, Write};
        let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let endpoint = dir.path().join("s").display().to_string();
        let listener = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut asked = String::new();
                std::io::BufReader::new(&stream)
                    .read_line(&mut asked)
                    .unwrap();
                let said = match asked.trim() {
                    "ENDALL" => "WARN cleanup_incomplete pids=4\nEND\n",
                    _ => "END\n",
                };
                let _ = stream.write_all(said.as_bytes());
            }
        });
        let controller = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
        let mut rec = call("k", job("k", 1, vec![(std::process::id(), 1)]));
        rec.backend = Backend::Supervisor {
            endpoint,
            pid: std::process::id(),
            start: 0,
        };
        controller.inner.calls.lock().insert("k".into(), rec);
        assert_eq!(controller.end_where(|_| true).await, vec![4]);
        let calls = controller.inner.calls.lock();
        assert_eq!(calls["k"].jobs[0].state, JobState::Running);
        assert_eq!(calls["k"].jobs[0].signal, None);
        assert!(calls["k"].killing.is_empty(), "{:?}", calls["k"].killing);
    }

    /// A recorded pid that now belongs to another process is not read: the job does not take its command.
    #[cfg(unix)]
    #[test]
    fn the_command_of_a_reused_pid_is_not_read() {
        let other = Sleeper::spawn();
        let pid = other.0.id();
        let start = procid::start_time(pid).unwrap();
        let typed = "sleep 9 &";
        for (recorded, shown) in [(start + 1, typed), (start, "sleep 30")] {
            let mut j = job("reused", 1, vec![(pid, recorded)]);
            j.pid = pid;
            j.command = typed.to_string();
            let mut rec = call("reused", j);
            rec.shell_line = Some("/bin/bash -c sleep 9 &".to_string());
            refresh_by_identity(&mut rec, &mut Vec::new());
            assert_eq!(rec.jobs[0].command, shown);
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

    /// A job added just as the poller decides to stop (nothing ran at its last look) is still looked after: its
    /// call starts a poller of its own, so its end is seen.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_added_as_the_poller_stops_is_looked_after() {
        let first = Sleeper::spawn();
        let (pid, start) = (first.0.id(), procid::start_time(first.0.id()).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let c = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
        let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let log = events.clone();
        c.set_event_sink(move |e| log.lock().push(e));
        c.inner.calls.lock().insert(
            "first00000000000".into(),
            call(
                "first00000000000",
                job("first00000000000", 1, vec![(pid, start)]),
            ),
        );
        let second: Arc<parking_lot::Mutex<Option<Sleeper>>> = Default::default();
        let keep = second.clone();
        *c.inner.poller_stopped.lock() = Some(Box::new(move |c: &JobController| {
            let s = Sleeper::spawn();
            let (pid, start) = (s.0.id(), procid::start_time(s.0.id()).unwrap());
            *keep.lock() = Some(s);
            c.inner.calls.lock().insert(
                "second0000000000".into(),
                call(
                    "second0000000000",
                    job("second0000000000", 2, vec![(pid, start)]),
                ),
            );
            c.ensure_poller();
        }));
        c.ensure_poller();
        drop(first);
        let ended = |id: &str| {
            events
                .lock()
                .iter()
                .any(|e| matches!(e, JobEvent::Ended { job_id, .. } if job_id == id))
        };
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while second.lock().is_none() && std::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ended("first00000000000-1"));
        drop(second.lock().take().expect("the poller stopped"));
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !ended("second0000000000-1") && std::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            ended("second0000000000-1"),
            "the second job's end was not seen"
        );
    }

    /// A job whose processes change all the time is announced (`Updated`) at most once a second, and its latest
    /// state is announced once the second has passed; a change of its root process, of the command it runs or of
    /// its state is announced at once.
    #[test]
    fn changes_of_a_running_job_are_announced_at_most_once_an_interval() {
        let c = JobController::new(JobsConfig::new(std::env::temp_dir(), false));
        let t0 = std::time::Instant::now();
        let mut j = job("busy000000000000", 1, vec![(10, 1)]);
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let before = |j: &JobInfo| (sorted(&j.procs), j.command.clone(), j.state);
        let mut look = before(&j);
        let announce = |j: &JobInfo, look: &(Vec<(u32, u64)>, String, JobState), ms| {
            c.announce_change(j, (&look.0[..], look.1.as_str(), look.2), at(ms))
        };
        assert!(!announce(&j, &look, 0), "no change");
        j.procs.push((11, 2));
        assert!(announce(&j, &look, 100), "the first change");
        look = before(&j);
        j.procs.push((12, 3));
        assert!(!announce(&j, &look, 300));
        look = before(&j);
        j.procs.retain(|p| p.0 != 11);
        assert!(!announce(&j, &look, 500));
        look = before(&j);
        assert!(!announce(&j, &look, 1_000), "still within the interval");
        assert!(
            announce(&j, &look, 1_100),
            "the latest state, once a second has passed"
        );
        assert!(!announce(&j, &look, 1_300), "nothing new");
        // The root's command, the root itself and the state: at once, whenever the last notice was.
        look = before(&j);
        j.command = "server --exec".into();
        assert!(announce(&j, &look, 1_400), "the root runs another command");
        look = before(&j);
        j.procs.retain(|p| p.0 != j.pid);
        assert!(announce(&j, &look, 1_500), "the root is gone");
        look = before(&j);
        j.state = JobState::Orphaned;
        assert!(announce(&j, &look, 1_600), "the state changed");
        look = before(&j);
        j.procs.push((13, 4));
        assert!(!announce(&j, &look, 1_700), "another process: not at once");
        assert!(announce(&j, &look, 2_600));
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
        // Without a shell the test fails and says so: returning would pass having checked nothing.
        assert!(
            shell.is_file(),
            "no shell was found for this test (looked up: {})",
            shell.display()
        );
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
        cfg.cache_dir = Some(dir.path().join("cache"));
        #[cfg(unix)]
        {
            // Its own folder: it is removed below, while other tests run.
            let short = PathBuf::from(format!("/tmp/ish-cf-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&short);
            cfg.runtime_dir = Some(short);
        }
        let c = JobController::new(cfg);
        let req = CallRequest::bash("c1", "true", shell, dir.path(), dir.path().join("c1.out"));
        c.run_call(req).await.unwrap();
        assert!(c.inner.calls.lock().is_empty());
        #[cfg(unix)]
        let _ = std::fs::remove_dir_all(format!("/tmp/ish-cf-{}", std::process::id()));
    }
}

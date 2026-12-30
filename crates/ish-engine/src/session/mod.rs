//! The wired session runtime (0.2.1, F): several concurrent sessions per process, each with a
//! durable event log, controls that act on a running turn, modes, permission rules,
//! config options, background jobs and session-scoped MCP servers.
//!
//! Every adapter (ACP, the HTTP/SSE servers, the SDK streaming API) is a thin layer over
//! [`SessionHost`] and [`Session`].

mod apart;
#[cfg(test)]
mod apart_tests;
mod call;
mod checkpoints;
#[cfg(test)]
mod checkpoints_tests;
pub mod commands;
mod compact;
mod delegate;
mod deletes;
pub mod features;
mod fork;
pub mod gate;
mod history;
mod hook_runs;
mod import;
#[cfg(test)]
mod import_tests;
mod in_force;
mod info;
mod job_output;
pub mod jobs;
pub(crate) mod live_output;
pub mod mcp;
pub mod meter;
#[cfg(test)]
mod meter_tests;
mod open_mark;
mod operations;
pub(crate) use operations::built;
mod pause;
mod permissions;
mod plan;
mod preview;
#[cfg(test)]
pub(crate) mod process_jobs;
mod questions;
mod queue;
mod queue_ops;
mod resumed;
pub mod rules;
mod sandbox;
pub mod sandbox_jobs;
pub mod search;
mod sign_in;
pub mod store;
pub mod supervised_jobs;
mod title;
pub mod trust;
mod turn;
pub mod user_hooks;

pub use apart::programs_here;
pub use call::{call, call_host, prompt_parts};
pub(crate) use call::{call_from, reads_record};
pub use import::ImportReport;
pub use ish_caps::mcp::AddressGuard;
pub use jobs::{JobEnd, JobHost, JobNotice, JobsEnded, NoJobs};
pub use preview::SessionPreview;
#[cfg(test)]
pub(crate) use process_jobs::ProcessJobs;
pub(crate) use queue_ops::with_origin;
pub use sandbox::{sandbox_option, CommandPlaces};
pub use sandbox_jobs::SandboxJobs;
pub use sign_in::{SignIn, TerminalAuth};
pub use store::{
    default_store_path, default_store_path_in, ClientSet, JobRecord, SessionOwner, SessionState,
    SessionStore, SessionSummary,
};
pub use supervised_jobs::SupervisedJobs;
pub use turn::{current_scope, forward_child_event, SessionScope};
pub(crate) use turn::{is_prompt_cancelled, ChildEdits};

use crate::blocking::off_the_worker;
use crate::models::ModelBackend;
use crate::RunnerConfig;
use async_trait::async_trait;
use ish_caps::session_outputs::SessionOutputs;
use ish_data_plane::events::{
    kind, payload, CompactStatus, ConfigOption, ContentPart, CoreEvent, HistoryView, ItemKind,
    JobInfo, McpServerSpec, Mode, ModeReason, PermissionResolved, RefusedBy, SandboxMode,
    SessionDeleted, SessionOptions, SessionSettings, SettingsChange, UiError, UiErrorCode,
};
use ish_data_plane::redact::Redactor;
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use pause::{Answer, Ask, PauseError, PauseRequest, Pauses, PlanDecision, Settled, Withdrawal};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// What a session needs to build for one turn.
pub struct TurnAgent {
    pub model: Arc<dyn ModelBackend>,
    /// The agent's own tools (sandbox, host tools); the session adds its MCP tools and wraps all.
    pub tools: Vec<Arc<dyn ToolBackend>>,
    pub config: RunnerConfig,
    pub system_prompt: Option<String>,
    /// The host application's part in the turn, when it has one.
    pub host: Option<Arc<dyn TurnHooks>>,
}

/// What a turn tells the host application whose functions serve it, and what it asks it at its end.
/// Every method may block (it is called on a runtime worker).
pub trait TurnHooks: Send + Sync {
    /// An event of the loop, as a plain run hands it to its event function, before the session logs it.
    fn event(&self, event: &crate::types::StreamEvent);
    /// The failure of a host function that ended the turn (its event function), as an error payload
    /// `{code, message, details}`; it takes the place of the cancellation it caused.
    fn failure(&self) -> Option<Value>;
    /// The payload of a turn's own error as the session logs it.
    fn error_payload(&self, payload: Value) -> Value;
    /// The loop is over: no request of the turn reaches the host after this returns.
    fn finish(&self);
}

/// The session's current settings, handed to the factory for each turn.
pub struct TurnBuild<'a> {
    pub session_id: &'a str,
    /// Where the turn's sandbox stores full outputs.
    pub outputs: SessionOutputs,
    pub mode: Mode,
    pub config: &'a BTreeMap<String, Value>,
    pub cwd: Option<&'a str>,
    /// The folders added to `cwd`.
    pub folders: &'a [String],
    pub settings: SessionSettings,
    /// What the session asked for as its sandbox; `None`: what the settings say.
    pub sandbox: Option<SandboxMode>,
    /// Whether the sandbox may be turned off, and a command may ask to run outside it.
    pub unconfined_allowed: bool,
    /// `SessionOptions.agent` (ish-server sessions).
    pub agent: Option<&'a Value>,
    /// The ACP client's `fs` / `terminal` delegation, when the client advertised it.
    pub client: Option<Arc<dyn ClientBackend>>,
    /// Cancelled when a close of the session starts ([`Session::closing`]): what the turn's host
    /// requests may stop waiting on.
    pub closing: CancellationToken,
    /// The turn's own token: cancelled with the turn, and cancelling it cancels the turn.
    pub cancel: CancellationToken,
    /// Who sent the message the turn is for ([`crate::http_api::ApiRequest::origin`]); `None`: the host itself.
    pub origin: Option<&'a Value>,
}

impl<'a> TurnBuild<'a> {
    /// The settings of a turn that no session runs: no working directory, agent options or client,
    /// and a closing token of its own.
    pub fn new(session_id: &'a str, mode: Mode, config: &'a BTreeMap<String, Value>) -> Self {
        Self {
            session_id,
            outputs: SessionOutputs::new(None, session_id),
            mode,
            config,
            cwd: None,
            folders: &[],
            settings: SessionSettings::default(),
            sandbox: None,
            unconfined_allowed: true,
            agent: None,
            client: None,
            closing: CancellationToken::new(),
            cancel: CancellationToken::new(),
            origin: None,
        }
    }
}

/// What a load changes of a stored session; what it does not name stays as it is stored.
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// The folder the session works in from now on; its MCP servers start there.
    pub cwd: Option<String>,
    /// `None`: the saved definitions; `Some(empty)`: none; `Some(list)`: replace and save.
    pub mcp_servers: Option<Vec<McpServerSpec>>,
    pub settings: SettingsChange,
}

impl From<Option<Vec<McpServerSpec>>> for LoadOptions {
    fn from(mcp_servers: Option<Vec<McpServerSpec>>) -> Self {
        Self {
            mcp_servers,
            ..Self::default()
        }
    }
}

/// The session a factory is asked about, as it is now.
#[derive(Clone, Default)]
pub struct SessionContext {
    /// `None` before the session has an id.
    pub session_id: Option<String>,
    /// The agent options the session was created with, as [`TurnBuild::agent`] has them.
    pub agent: Option<Value>,
    pub cwd: Option<String>,
    /// The folders added to `cwd`.
    pub folders: Vec<String>,
    pub mode: Option<Mode>,
    pub config: BTreeMap<String, Value>,
    pub settings: SessionSettings,
    /// What the session asked for as its sandbox; `None`: what the settings say.
    pub sandbox: Option<SandboxMode>,
    /// Whether the sandbox may be turned off, and a command may ask to run outside it.
    pub unconfined_allowed: bool,
    /// The ACP client's files and terminals, when it advertised them.
    pub client: Option<Arc<dyn ClientBackend>>,
}

/// Builds the agent for each turn from the session's settings (model id, effort, mode, ...). The
/// config options, defaults and allowed values come from the factory; an option set on the session
/// reaches the next turn here.
pub trait SessionFactory: Send + Sync {
    fn config_options(&self, _context: &SessionContext) -> Vec<ConfigOption> {
        Vec::new()
    }
    /// Why the sessions have no `model` option, where the definition's model is not one a client can change.
    fn fixed_model(&self) -> Option<&str> {
        None
    }
    /// Makes the agent and nothing else: no request, no file, no counter. A build may be thrown
    /// away without a turn: the first message of a sender the session does not know builds once,
    /// only to learn which secrets to hide in it, and an approved plan builds the turn again.
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError>;
    /// Where the commands of a session work.
    fn command_places(&self, _context: &SessionContext) -> CommandPlaces {
        CommandPlaces::default()
    }
    /// What the slash commands of a session work with. Asked for each message and command.
    fn workspace(&self, _context: &SessionContext) -> Arc<dyn commands::WorkspaceCommands> {
        Arc::new(commands::NoWorkspace)
    }
    /// The credential environment variables the provider reads (ACP `authMethods`).
    fn auth_env_names(&self) -> Vec<String> {
        Vec::new()
    }
    /// Where the files are that the agent's tools change.
    fn files(&self) -> SessionFiles {
        SessionFiles::Machine
    }
    /// The program's own sign-in, when it has one.
    fn sign_in(&self) -> Option<Arc<dyn SignIn>> {
        None
    }
    /// The name of the host functions its turns call, when it has any.
    fn functions(&self) -> Option<String> {
        None
    }
    /// The name under which a rule kept for a project about a function of the application is kept and found again:
    /// applications of one name share such rules in a folder.
    fn rules_owner(&self) -> String {
        self.agent_info().0
    }
    /// `(name, version)` for ACP `agentInfo`.
    fn agent_info(&self) -> (String, String) {
        ("ish".to_string(), env!("CARGO_PKG_VERSION").to_string())
    }
    /// Whether the session routes `read`, `write`, `edit` and `bash` calls to the ACP client when it
    /// advertised `fs` / `terminal` (true), or the factory's tools do it themselves through
    /// `TurnBuild.client` (false).
    fn wraps_client_tools(&self) -> bool {
        true
    }
    /// The mode a new session starts in when its options name none (a server's `--mode`).
    fn default_mode(&self) -> Mode {
        Mode::Auto
    }
    /// The folder its tools work in, for the permission rules and the settings files; `None`: the process's. `Err`:
    /// they work in no single one.
    fn tools_root(&self, cwd: Option<&str>) -> Result<Option<PathBuf>, String> {
        Ok(cwd.map(PathBuf::from))
    }
    /// The user's settings file; `None`: `settings.json` beside the session store.
    fn settings_file(&self) -> Option<PathBuf> {
        None
    }
    /// Whether the program was started with a value of its own for `key` (`mode`, `models`, or the key of a config
    /// option), which then counts before the settings files.
    fn given(&self, _key: &str) -> bool {
        false
    }
    /// Whether the values of the option `model` are only what the program knows by itself, so that the `model` of a
    /// settings file is offered beside them. `false` leaves the list closed.
    fn takes_file_model(&self) -> bool {
        false
    }
    /// Why `model` names no model a turn could call: it is refused where it is set.
    fn check_model(&self, _model: &str) -> Result<(), String> {
        Ok(())
    }
    /// Whether a blank model name may be set: a host where it stands for the model it chooses.
    fn takes_blank_model(&self) -> bool {
        false
    }
    /// Variables that hold a secret besides [`Self::auth_env_names`]: no hook and no command gets them.
    fn secret_env_names(&self) -> Vec<String> {
        Vec::new()
    }
    /// The start options a session has where its own options say nothing.
    fn default_settings(&self) -> SessionSettings {
        SessionSettings::default()
    }
    /// The API (`anthropic`, `gemini`, `openai_chat` or `openai_responses`) and the model that a turn calls whose option
    /// `model` is `model`; `None`: not known, and the session offers every effort.
    fn called_model(&self, _context: &SessionContext, _model: &str) -> Option<(String, String)> {
        None
    }
    /// The secrets the agent is given: provider keys, the values of its secret variables. Asked for
    /// when a session starts or is loaded and at each turn; they are hidden in what is stored and
    /// shown, and are not stored themselves.
    fn secrets(&self) -> Vec<String> {
        Vec::new()
    }
    /// The longest time the user may take to answer a permission request, a question or a plan,
    /// which is also the time they have when the session's options name none; `None`: as long as
    /// they want. The call gets [`pause::no_answer`] then, and the turn goes on.
    fn longest_answer_wait(&self) -> Option<Duration> {
        None
    }
    /// Whether closing a session ends its background jobs (false in an isolated sandbox).
    fn end_jobs_on_close(&self) -> bool {
        true
    }
    /// Called when session `id` opens (new or loaded), before anything runs in it, and when it moves to another
    /// folder: the place to settle where `cwd` lies, which a later turn must not look up anew.
    fn session_opened(&self, _id: &str, _cwd: Option<&str>) {}
    /// Called once session `id` was deleted (closed, its log and state being removed): the place
    /// to remove what the factory kept for it besides (its stored tool outputs are gone).
    /// It can be called twice for one id: a delete that was stopped is finished later.
    fn session_deleted(&self, _id: &str) {}
    /// Called once a live session `id` closed, whatever closed it (the idle expiry included):
    /// the place to drop what the factory keeps only while a session is live. The session's locks
    /// are held: it must not call the session.
    fn session_closed(&self, _id: &str) {}
    /// The `agent` options of a session about to be created, refused whole, at any depth, for a member that is
    /// not declared or has another type. A stored session is not asked: it loads with what it was created with.
    fn check_new_agent(&self, _agent: Option<&Value>) -> Result<(), UiError> {
        Ok(())
    }
    /// A server's policy on what a client may ask for, checked on the parsed options before a
    /// session is created or loaded (whatever route or spelling reached it): its `agent` options,
    /// its working folder and the MCP servers it will start. The answer is the folder the session
    /// keeps, an absolute path. Default: everything is accepted as it is.
    fn admit(
        &self,
        _agent: Option<&Value>,
        cwd: Option<&str>,
        _mcp_servers: &[McpServerSpec],
    ) -> Result<Option<String>, UiError> {
        Ok(cwd.map(str::to_string))
    }
    /// The same policy on a folder that is added to a session's working directory.
    fn admit_folder(&self, _path: &str) -> Result<(), UiError> {
        Ok(())
    }
}

/// The ACP client's file and terminal capabilities, used when it advertised them in `initialize`.
#[async_trait]
pub trait ClientBackend: Send + Sync {
    fn has_fs(&self) -> bool;
    fn has_terminal(&self) -> bool;
    /// How long a read that nothing waits for but a question to the user may take.
    fn answer_wait(&self) -> std::time::Duration {
        crate::acp::ANSWER_WAIT
    }
    async fn read_text_file(
        &self,
        session_id: &str,
        path: &str,
        line: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, String>;
    async fn write_text_file(
        &self,
        session_id: &str,
        path: &str,
        content: &str,
    ) -> Result<(), String>;
    /// Run `command` with `shell -c` in the client's terminal, stopped after `timeout_seconds`;
    /// returns what it left. `on_terminal` gets the terminal's id once the client created it.
    /// However the call ends (finished, timed out, failed, or its future dropped by a cancel) the
    /// command is stopped and the terminal released.
    async fn run_command(
        &self,
        session_id: &str,
        shell: &str,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: f64,
        on_terminal: &(dyn for<'t> Fn(&'t str) + Send + Sync),
    ) -> Result<ish_data_plane::tool_backend::DelegatedCommandOutcome, CommandError>;
}

/// Why a command handed to the client left no result.
#[derive(Debug, Clone, PartialEq)]
pub enum CommandError {
    /// The client could not start it (no terminal was created): nothing ran, and the local tool
    /// runs the command instead.
    NotStarted(String),
    /// It was started and the client failed afterwards: the message is the call's error result.
    Failed(String),
}

pub struct SessionHostConfig {
    pub store: Arc<SessionStore>,
    pub factory: Arc<dyn SessionFactory>,
    pub jobs: Arc<dyn JobHost>,
}

pub(crate) struct HostInner {
    store: Arc<SessionStore>,
    jobs: Arc<dyn JobHost>,
    live: Mutex<HashMap<String, Arc<Session>>>,
    /// Who this host is in the store's record of which host has a session live.
    owner: SessionOwner,
    /// One async lock per session id being loaded or deleted, with the number of callers that hold
    /// or wait for it; an entry exists exactly while that number is above zero.
    load_locks: Mutex<HashMap<String, LoadLock>>,
    /// The deleted sessions whose log is kept for its last readers.
    read_out: Mutex<HashSet<String>>,
    /// Answers of creates and loads sent to their callers.
    #[cfg(test)]
    answers: AtomicUsize,
    /// Runs before each page of a session's stored events is read.
    #[cfg(test)]
    pub(crate) on_stored_page: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Held by the work of a session that outlives the host's handles (a turn, a close): the
    /// host counts as running, and keeps its sessions, until that work ended.
    life: Weak<HostLife>,
    /// The searches that may run now.
    searches: Arc<tokio::sync::Semaphore>,
}

struct LoadLock {
    mutex: Arc<tokio::sync::Mutex<()>>,
    users: usize,
}

/// Many sessions, one store.
///
/// Dropping the last handle waits for nothing: a turn or a close that runs keeps the host, and its sessions from any
/// other host, until it ended. To open them again at once, close them first ([`Self::shutdown`]).
#[derive(Clone)]
pub struct SessionHost {
    inner: Arc<HostInner>,
    /// Builds the turns of the sessions started or loaded through this value.
    factory: Arc<dyn SessionFactory>,
    _life: Arc<HostLife>,
}

/// The session hosts of this process that still exist, by owner id: a session one of them has
/// live is not opened by another, and one whose host is gone can be.
fn live_hosts() -> &'static Mutex<HashSet<String>> {
    static HOSTS: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

/// Held by every handle of a session host; with the last one the host leaves [`live_hosts`] and
/// gives up its sessions and their marks, as a process that ends does. A session somebody still holds
/// is closed: its readers get the rest of the log and end, and it takes no change.
struct HostLife(String, Weak<HostInner>);

impl Drop for HostLife {
    fn drop(&mut self) {
        live_hosts().lock().remove(&self.0);
        if let Some(host) = self.1.upgrade() {
            // The host holds its sessions and each of them holds the host: unless they are let go here, both stay
            // for good, with the store's files open. (Dropped outside the lock.)
            let sessions = std::mem::take(&mut *host.live.lock());
            for session in sessions.values() {
                session.closed.store(true, Ordering::SeqCst);
                session.closing.cancel();
                session.open_mark.lock().take();
                session.shutdown.cancel();
            }
        }
    }
}

fn this_process() -> (i64, Option<String>) {
    let pid = std::process::id();
    (
        i64::from(pid),
        ish_caps::jobs::procid::start_time(pid).map(|start| start.to_string()),
    )
}

impl HostInner {
    /// Make session `id` this host's to have live: one host has it at a time. The owner row
    /// records who owns its log; the exclusive lock on its mark file holds against a process the
    /// row cannot be checked for (another pid namespace), and the system drops it when the
    /// process ends, however it ends.
    fn claim_open(&self, id: &str) -> Result<Option<open_mark::OpenMark>, UiError> {
        let open_in = |whom: String, pid: Option<i64>| {
            UiError::conflict(format!(
                "session '{id}' is open in {whom}: close it there first"
            ))
            .with_details(json!({ "session_id": id, "owner_pid": pid }))
        };
        // The mark first: a load the mark refuses must not take the row of the owner it cannot
        // see, whose writes would be refused from then on.
        let Ok(mark) = open_mark::OpenMark::take(&self.store, id) else {
            let holder = self.store.holder(id).map_err(ui_store_error)?;
            return Err(match holder {
                Some(holder) if holder.pid == this_process().0 => open_in(
                    "another session host of this process".to_string(),
                    Some(holder.pid),
                ),
                Some(holder) => open_in(
                    format!("the process with pid {}", holder.pid),
                    Some(holder.pid),
                ),
                None => open_in("another process".to_string(), None),
            });
        };
        if let Some(holder) = self
            .store
            .claim(id, &self.owner, owner_runs)
            .map_err(ui_store_error)?
        {
            let (pid, _) = this_process();
            let whom = if holder.pid == pid {
                "another session host of this process".to_string()
            } else {
                format!("the process with pid {}", holder.pid)
            };
            return Err(open_in(whom, Some(holder.pid)));
        }
        Ok(mark)
    }
}

/// The claim on a session that is not live yet (its mark and its owner row): given back however
/// the load ends (refused, failed, panicked), unless the session is made, whose close does it.
struct Claimed {
    host: Arc<HostInner>,
    id: String,
    mark: Option<open_mark::OpenMark>,
    runtime: tokio::runtime::Handle,
    kept: bool,
}

impl Claimed {
    fn keep(mut self) -> Option<open_mark::OpenMark> {
        self.kept = true;
        self.mark.take()
    }
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if !self.kept {
            self.mark.take();
            self.host.give_back(&self.id, &self.runtime);
        }
    }
}

/// Whether the owner recorded for a session still runs: a host of this process while it exists, a
/// host of another process while that process (its pid and start time) runs.
fn owner_runs(owner: &SessionOwner) -> bool {
    let (pid, start_token) = this_process();
    if owner.pid == pid && owner.start_token == start_token {
        return live_hosts().lock().contains(&owner.host);
    }
    let Ok(pid) = u32::try_from(owner.pid) else {
        return false;
    };
    let now = ish_caps::jobs::procid::start_time(pid).map(|start| start.to_string());
    match &owner.start_token {
        Some(recorded) => now.as_ref() == Some(recorded),
        None => now.is_some(),
    }
}

/// Told of a request for the user (`permission_requested`, `question_requested`, `plan_presented`)
/// once it is stored. It runs under the session's locks: it must not wait nor call the session.
pub type RequestNotice = dyn Fn(&CoreEvent) + Send + Sync;

/// A notice a session tells of its requests.
struct Notified {
    notice: Weak<RequestNotice>,
    /// The end of the log when it was given, while the requests open there could not be read.
    unread: Option<u64>,
}

/// A server's client asked for a session's `mcp_servers` and `cwd` (in this request, or when the
/// session was stored): what the server lets its clients choose applies to them at every open.
#[derive(Clone)]
pub struct ClientOrigin {
    /// Asked with the stored state of a session before a load makes it live: `Err` refuses the
    /// load, and nothing of the session is started.
    pub admit: Arc<
        dyn Fn(SessionState) -> futures::future::BoxFuture<'static, Result<(), UiError>>
            + Send
            + Sync,
    >,
    /// Decides the addresses of every connection to an HTTP MCP server a client named (`None`:
    /// any address).
    pub mcp_guard: Option<AddressGuard>,
    /// Kept until the create or load has ended, however long its caller waited for it: a server
    /// counts the session it is making against its cap for that long.
    pub keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// Cancelled when the server closes: a create or load in progress stops waiting for MCP
    /// servers and hooks.
    pub stop: CancellationToken,
    /// The client may turn the sandbox off, and let a command run outside it.
    pub allow_unconfined: bool,
    /// The client may answer for a project: trust its settings, keep a rule for it.
    pub allow_trust: bool,
}

impl ClientOrigin {
    /// A client whose choices are all accepted.
    pub fn unrestricted() -> Self {
        Self {
            admit: Arc::new(|_| Box::pin(async { Ok(()) })),
            mcp_guard: None,
            keep: None,
            stop: CancellationToken::new(),
            allow_unconfined: true,
            allow_trust: true,
        }
    }
}

/// Whether the caller's sessions may run commands outside the sandbox. `asked`: the sandbox it
/// wants.
fn may_run_unconfined(
    origin: Option<&ClientOrigin>,
    asked: Option<SandboxMode>,
) -> Result<bool, UiError> {
    let allowed = origin.is_none_or(|origin| origin.allow_unconfined);
    if !allowed && asked == Some(SandboxMode::Off) {
        return Err(unconfined_refusal());
    }
    Ok(allowed)
}

/// One caller's claim on the load lock of a session id, taken before it waits for the lock and
/// given back after it has released it (or stopped waiting). The map entry goes with the last claim,
/// so everyone who uses the lock of an id at the same time uses the same mutex.
struct LoadClaim {
    /// (A delete that is finished in the background does not keep a host that is gone.)
    host: Weak<HostInner>,
    id: String,
}

impl Drop for LoadClaim {
    fn drop(&mut self) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let mut locks = host.load_locks.lock();
        let Some(entry) = locks.get_mut(&self.id) else {
            debug_assert!(false, "a load lock entry outlives its claims");
            return;
        };
        entry.users -= 1;
        if entry.users == 0 {
            locks.remove(&self.id);
        }
    }
}

/// Holds the load lock of one session id.
struct LoadGuard {
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    _claim: LoadClaim,
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        // The lock is released before the claim is given back (the claim is dropped after this
        // body): the entry can only go once no one holds its mutex.
        self.guard.take();
    }
}

/// How often, and how long at first, a release the store refused is tried again (the delay
/// doubles each time).
const RELEASE_RETRIES: u32 = 10;
const RELEASE_RETRY_DELAY: Duration = Duration::from_millis(100);

impl HostInner {
    /// Give the ownership of a session that is not live here back to the store. A release the
    /// store refuses is tried again, or the row would keep every other process out for as long
    /// as this one runs.
    fn give_back(self: &Arc<Self>, id: &str, runtime: &tokio::runtime::Handle) {
        self.release_again(id, runtime, self.store.release(id, &self.owner));
    }

    /// Try the release of `id` again, on a task of its own, when it was refused.
    fn release_again(
        self: &Arc<Self>,
        id: &str,
        runtime: &tokio::runtime::Handle,
        released: Result<(), store::StoreError>,
    ) {
        let Err(error) = released else {
            return;
        };
        report(format_args!("cannot release session {id}: {error}"));
        let (host, id) = (self.clone(), id.to_string());
        runtime.spawn(async move {
            let mut delay = RELEASE_RETRY_DELAY;
            for _ in 0..RELEASE_RETRIES {
                tokio::time::sleep(delay).await;
                delay *= 2;
                // under the load lock: a session this host opened again keeps its row
                let _load_guard = host.lock_session(&id).await;
                // (the live sessions are not held while the store waits for its lock)
                let live = host.live.lock().contains_key(&id);
                // (no wait on a locked store: the wait would hold the connection that closing sessions use)
                let wait = || Some(Duration::ZERO);
                if live || host.store.release_unless(&id, &host.owner, &wait).is_ok() {
                    return;
                }
            }
            report(format_args!("gave up releasing session {id}"));
        });
    }

    /// Serialize loads and deletes of one session id; other ids are not held up.
    async fn lock_session(self: &Arc<Self>, id: &str) -> LoadGuard {
        // The claim is made with the count, before any await: a caller cancelled while waiting
        // gives it back too.
        let (mutex, claim) = self.claim_lock(id);
        let guard = mutex.lock_owned().await;
        LoadGuard {
            guard: Some(guard),
            _claim: claim,
        }
    }

    /// The load lock of `id`, unless someone holds it.
    fn try_lock_session(self: &Arc<Self>, id: &str) -> Option<LoadGuard> {
        let (mutex, claim) = self.claim_lock(id);
        let guard = mutex.try_lock_owned().ok()?;
        Some(LoadGuard {
            guard: Some(guard),
            _claim: claim,
        })
    }

    fn claim_lock(self: &Arc<Self>, id: &str) -> (Arc<tokio::sync::Mutex<()>>, LoadClaim) {
        let mut locks = self.load_locks.lock();
        let entry = locks.entry(id.to_string()).or_insert_with(|| LoadLock {
            mutex: Arc::new(tokio::sync::Mutex::new(())),
            users: 0,
        });
        entry.users += 1;
        let claim = LoadClaim {
            host: Arc::downgrade(self),
            id: id.to_string(),
        };
        (entry.mutex.clone(), claim)
    }
}

/// A loaded session and where its log ends.
pub struct LoadedSession {
    pub session: Arc<Session>,
    /// From [`SessionHost::load_session_held`]: a hold on the session taken by the load itself,
    /// under the lock a close of the session takes, so a close that spares a held session
    /// ([`Session::close_unless_held`]) spares this one for as long as the caller keeps it.
    pub hold: Option<SessionHold>,
    pub last_sequence: u64,
    /// This load made the session live (false: it was already live and was returned as it is).
    pub newly_live: bool,
    /// Of a load to be deleted: the jobs that could not be read.
    unread_jobs: Option<String>,
}

/// A value for a caller, its confirmation, and what the work held for the caller until then.
type Delivery<T, K> = (T, oneshot::Sender<()>, Arc<Mutex<Option<K>>>);

impl HostInner {
    /// The store was opened: the output files that earlier processes left are masked, in the
    /// background, whichever session they belong to.
    fn mask_left_outputs(&self, factory: &Arc<dyn SessionFactory>) {
        let store = Arc::downgrade(&self.store);
        let logs = move || {
            let mut logs = Vec::new();
            let mut after = Some(String::new());
            while let Some(from) = after.take() {
                // the store is let go between two pages: it may be closed meanwhile
                let page = store.upgrade().map(|s| s.job_logs(&from, STORED_PAGE));
                if let Some(Ok((page, next))) = page {
                    logs.extend(page);
                    after = next;
                }
            }
            logs
        };
        let factory = Arc::downgrade(factory);
        let known = move || Redactor::new(factory.upgrade().map_or(Vec::new(), |f| f.secrets()));
        let kept = open_mark::output_roots(&self.store);
        let kept = kept.into_iter().flatten().collect();
        let folders = ["code-jobs", "session-jobs"].map(ish_caps::user_temp_dir);
        ish_caps::output_mask::mask_left_behind(folders.into(), kept, logs, known);
    }

    /// Give `value` to the caller that waits on `answer` and wait until it has it. The caller lets
    /// go of `kept` as it takes the value, so nothing is held any more when its call returns. It
    /// comes back when the caller stopped waiting, before or after the value was sent, and nobody
    /// has it.
    async fn deliver<T, K>(
        &self,
        answer: oneshot::Sender<Delivery<T, K>>,
        value: T,
        kept: K,
    ) -> Option<K> {
        let kept = Arc::new(Mutex::new(Some(kept)));
        let (taken, confirmed) = oneshot::channel();
        if answer.send((value, taken, kept.clone())).is_ok() {
            #[cfg(test)]
            self.answers.fetch_add(1, Ordering::SeqCst);
            let _ = confirmed.await;
        }
        let kept = kept.lock().take();
        kept
    }
}

/// The caller's side of [`deliver`].
async fn receive<T, K>(
    answered: oneshot::Receiver<Delivery<Result<T, UiError>, K>>,
) -> Result<T, UiError> {
    let (value, taken, kept) = answered.await.map_err(|_| shutting_down())?;
    // nothing is awaited from here on: the caller has the value
    let kept = kept.lock().take();
    drop(kept);
    let _ = taken.send(());
    value
}

/// Run `work` on a task of its own and wait for it: a caller that stops waiting (a request dropped
/// when its client disconnects) does not stop it part way. `None` when the runtime is shutting down.
async fn detached<T: Send + 'static>(
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Option<T> {
    match tokio::spawn(work).await {
        Ok(value) => Some(value),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => None,
    }
}

/// How long a close waits for the turn it cancelled: a little longer than a cancelled call is
/// waited for ([`crate::batch::CANCELLED_CALL_GRACE`]), so a turn stuck in a call that does not
/// stop still logs its `turn_end` before the session's `session_closed`.
pub const CLOSE_TURN_WAIT: Duration =
    Duration::from_secs(crate::batch::CANCELLED_CALL_GRACE.as_secs() + 2);

/// How long a close takes at most, from the moment it is asked for: the turn has
/// [`CLOSE_TURN_WAIT`] of it, then jobs and MCP servers are ended side by side, and its last writes keep
/// a share that nothing before them uses. What was cut short is said in the log and in the answer.
pub const CLOSE_LIMIT: Duration = Duration::from_secs(18);

/// Events read from the store at a time, by every reader of a log.
const STORED_PAGE: usize = 512;

fn shutting_down() -> UiError {
    UiError::invalid_request("the session host is shutting down")
}

/// The monotonic clock of session activity, in milliseconds since the first reading.
fn activity_clock_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(std::time::Instant::now);
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The turn of a session's log that has no end.
struct OpenTurn {
    turn_id: Value,
    /// Its requests for the user that are not resolved.
    pending: Vec<CoreEvent>,
    /// Its calls in flight.
    calls: Vec<CoreEvent>,
}

/// The turn of session `id` that is open in its log up to `last`. Only the last turn is read, and
/// only when it has no end; of it only the requests and calls still open are kept, a page of the
/// store at a time.
fn open_turn(
    store: &SessionStore,
    id: &str,
    last: u64,
) -> Result<Option<OpenTurn>, store::StoreError> {
    #[cfg(test)]
    if let Some(hook) = store.on_open_turn.lock().as_ref() {
        hook();
    }
    let Some(start) = store.last_sequence_up_to(id, kind::TURN_START, last)? else {
        return Ok(None);
    };
    let end = store.last_sequence_up_to(id, kind::TURN_END, last)?;
    if end.is_some_and(|end| end > start) {
        return Ok(None);
    }
    let mut turn = OpenTurn {
        turn_id: Value::Null,
        pending: Vec::new(),
        calls: Vec::new(),
    };
    let mut after = start - 1;
    while after < last {
        let page = store.events_after(id, after, STORED_PAGE)?;
        let Some(read) = page.last() else {
            break;
        };
        after = read.sequence;
        for event in page.into_iter().take_while(|event| event.sequence <= last) {
            match event.kind.as_str() {
                kind::TURN_START => {
                    turn.turn_id = event.payload.get("turn_id").cloned().unwrap_or(Value::Null)
                }
                kind::PERMISSION_REQUESTED | kind::QUESTION_REQUESTED | kind::PLAN_PRESENTED => {
                    turn.pending.push(event)
                }
                kind::PERMISSION_RESOLVED | kind::QUESTION_RESOLVED | kind::PLAN_RESOLVED => {
                    let id = event.payload_str("request_id");
                    turn.pending.retain(|p| p.payload_str("request_id") != id);
                }
                kind::TOOL_START => turn.calls.push(event),
                kind::TOOL_END => {
                    let id = event.payload_str("id");
                    turn.calls.retain(|c| c.payload_str("id") != id);
                }
                _ => {}
            }
        }
    }
    Ok(Some(turn))
}

/// The lines of [`report`] in this process.
#[cfg(test)]
pub(crate) static REPORTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A line on standard error about a store failure nobody is waiting to be told of. A standard
/// error that cannot be written to (a closed pipe) is not a reason to stop.
fn report(line: std::fmt::Arguments<'_>) {
    use std::io::Write;
    #[cfg(test)]
    REPORTED.lock().push(line.to_string());
    let _ = writeln!(std::io::stderr(), "ish session store: {line}");
}

fn ui_store_error_text(message: String) -> UiError {
    UiError::new(
        UiErrorCode::InvalidRequest,
        format!("session store: {message}"),
    )
}

fn ui_store_error(error: store::StoreError) -> UiError {
    UiError::new(
        UiErrorCode::InvalidRequest,
        format!("session store: {error}"),
    )
}

/// Whether the event `sequence` is in one of the ranges `undone`, which a restore hides.
fn is_undone(undone: &[(u64, u64)], sequence: u64) -> bool {
    let mut ranges = undone.iter();
    ranges.any(|(first, last)| (*first..=*last).contains(&sequence))
}

impl SessionHost {
    pub fn new(config: SessionHostConfig) -> Self {
        let (pid, start_token) = this_process();
        let owner = SessionOwner {
            host: uuid::Uuid::new_v4().to_string(),
            pid,
            start_token,
        };
        live_hosts().lock().insert(owner.host.clone());
        let host = owner.host.clone();
        let mut life = None;
        let inner = Arc::new_cyclic(|weak_inner| {
            let held = Arc::new(HostLife(host, weak_inner.clone()));
            let weak_life = Arc::downgrade(&held);
            life = Some(held);
            HostInner {
                store: config.store,
                jobs: config.jobs,
                live: Mutex::new(HashMap::new()),
                owner,
                load_locks: Mutex::new(HashMap::new()),
                read_out: Mutex::default(),
                searches: Arc::new(tokio::sync::Semaphore::new(search::SEARCHES)),
                #[cfg(test)]
                answers: AtomicUsize::new(0),
                #[cfg(test)]
                on_stored_page: Mutex::default(),
                life: weak_life,
            }
        });
        inner.mask_left_outputs(&config.factory);
        inner.finish_deletes(&config.factory, None);
        fork::sweep_unfinished(&inner.store);
        if let Err(error) = crate::changes::forget_left_files(&inner.store, owner_runs) {
            report(format_args!(
                "cannot remove what ended commands left: {error}"
            ));
        }
        Self {
            _life: life.expect("made with the host"),
            inner,
            factory: config.factory,
        }
    }

    /// The same host, whose sessions started or loaded through the returned value are served by
    /// `factory`. A session that is already live keeps the factory it was opened with.
    pub fn with_factory(&self, factory: Arc<dyn SessionFactory>) -> Self {
        Self {
            factory,
            ..self.clone()
        }
    }

    pub fn store(&self) -> &Arc<SessionStore> {
        &self.inner.store
    }

    pub fn factory(&self) -> &Arc<dyn SessionFactory> {
        &self.factory
    }

    pub fn jobs(&self) -> &Arc<dyn JobHost> {
        &self.inner.jobs
    }

    /// Start a new session. MCP servers in the options are started and scoped to it. The start
    /// runs to its end on a task of its own; when the caller stopped waiting meanwhile, the new
    /// session (whose id nobody was given) is closed again (its log stays in the store).
    pub async fn start_session(&self, options: SessionOptions) -> Result<Arc<Session>, UiError> {
        self.start(options, None).await
    }

    /// [`Self::start_session`] for options a server's client sent: its `mcp_servers` and `cwd` are
    /// recorded as the client's, and the client's HTTP MCP servers connect as `origin` allows.
    pub async fn start_session_for_client(
        &self,
        options: SessionOptions,
        origin: ClientOrigin,
    ) -> Result<Arc<Session>, UiError> {
        self.start(options, Some(origin)).await
    }

    async fn start(
        &self,
        options: SessionOptions,
        origin: Option<ClientOrigin>,
    ) -> Result<Arc<Session>, UiError> {
        let id = uuid::Uuid::new_v4().to_string();
        let (inner, factory) = (self.inner.clone(), self.factory.clone());
        let (state, read) = self.prepared(&id, &options, origin.as_ref())?;
        let (answer, answered) = oneshot::channel();
        let life = self._life.clone();
        let keep = origin.as_ref().and_then(|origin| origin.keep.clone());
        tokio::spawn(async move {
            let _keep = keep;
            confinement_known().await;
            // nobody has the id yet: a session that cannot be owned is not stored. The mark comes
            // first, as for a load.
            let created = match open_mark::OpenMark::take(&inner.store, &id) {
                Ok(mark) => inner
                    .store
                    .create_session_owned(&id, &state, &inner.owner)
                    .map(|()| mark)
                    .map_err(ui_store_error),
                Err(()) => Err(UiError::conflict(format!(
                    "session '{id}' is open in another process"
                ))),
            };
            let started = match created {
                Err(error) => Err(error),
                Ok(mark) => {
                    inner.jobs.opened(&id, &state.all_folders());
                    let session = Session::new(inner.clone(), factory, id.clone(), state, 0, mark);
                    session.begin_with(read);
                    let stop = origin.as_ref().map(|origin| origin.stop.clone());
                    *session.mcp_guard.lock() = origin.and_then(|origin| origin.mcp_guard);
                    inner.live.lock().insert(id, session.clone());
                    session.sandbox_changed();
                    session.spawn_job_listener(session.host.jobs.subscribe());
                    Box::pin(session.open_servers(stop)).await;
                    session.announce_commands();
                    session.tell_refused();
                    Ok(session)
                }
            };
            let made = started.as_ref().ok().cloned();
            if let (Some(_life), Some(session)) = (inner.deliver(answer, started, life).await, made)
            {
                session.close_with("closed").await;
            }
        });
        receive(answered).await
    }

    /// What session `id` starts with, and the settings files as they are read for it. Nothing is stored and nothing runs.
    fn prepared(
        &self,
        id: &str,
        options: &SessionOptions,
        origin: Option<&ClientOrigin>,
    ) -> Result<(SessionState, in_force::InForce), UiError> {
        let mode = match options.mode.as_deref() {
            None => self.factory.default_mode(),
            Some(text) => Mode::parse(text).ok_or_else(|| {
                UiError::new(
                    UiErrorCode::InvalidOptionValue,
                    format!(
                        "unknown mode '{}'",
                        Redactor::new(self.factory.secrets()).mask(text)
                    ),
                )
            })?,
        };
        for server in &options.mcp_servers {
            server.validate()?;
        }
        self.factory.check_new_agent(options.agent.as_ref())?;
        let cwd = self.factory.admit(
            options.agent.as_ref(),
            options.cwd.as_deref(),
            &options.mcp_servers,
        )?;
        let mut settings = self.factory.default_settings();
        self.apply_settings(&options.settings, &mut settings)?;
        let files = self.factory.files();
        files.check_mode(options.settings.sandbox)?;
        let unconfined_allowed =
            files.fixed_mode().is_none() && may_run_unconfined(origin, options.settings.sandbox)?;
        let mut state = SessionState {
            unconfined_allowed,
            trust_allowed: origin.is_none_or(|origin| origin.allow_trust),
            mode: mode.as_str().into(),
            cwd,
            options: settings,
            sandbox: options.settings.sandbox,
            apart: files.fixed_mode(),
            folders: files.added(
                options.cwd.as_deref(),
                options.settings.additional_folders.as_deref(),
            )?,
            agent: options.agent.clone(),
            mcp_servers: options.mcp_servers.clone(),
            agent_name: Some(self.factory.agent_info().0),
            client_set: ClientSet {
                mcp_servers: origin.is_some() && !options.mcp_servers.is_empty(),
                cwd: origin.is_some() && options.cwd.is_some(),
                folders: origin.is_some() && options.settings.additional_folders.is_some(),
                sandbox: origin.is_some() && options.settings.sandbox.is_some(),
            },
            ..SessionState::default()
        };
        for option in self
            .factory
            .config_options(&info::context(None, &state, None))
        {
            state
                .config
                .insert(option.key.clone(), option.value.clone());
        }
        let factory = &self.factory;
        let chosen = (options.mode.is_some() || factory.given("mode")).then_some(mode);
        let read = in_force::InForce::read(id, &**factory, self.store(), &state, chosen, None)?;
        if let Some(effective) = &read.effective {
            state.mode = effective.mode.as_str().into();
        }
        let options = factory.config_options(&info::context(None, &state, None));
        read.configure(&mut state, &options, &**factory);
        Ok((state, read))
    }

    /// The live session `id` in this process.
    pub fn session(&self, id: &str) -> Result<Arc<Session>, UiError> {
        self.inner
            .live
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| UiError::session_not_found(id))
    }

    /// Load a stored session into this process: a session that ended mid-turn gets its
    /// `interrupted` ends appended, recorded jobs are checked, MCP servers are started (`None`: the
    /// saved definitions; `Some(empty)`: none; `Some(list)`: replace and save). A session already
    /// live stays the live one: only servers given here replace its own (and, with
    /// [`Self::load_session_with`], the folder it works in).
    ///
    /// The load lock of `id` is given up when the returned future has taken its answer, so nobody
    /// may wait for a close, load or delete of the same id while keeping an unread load future.
    pub async fn load_session(
        &self,
        id: &str,
        mcp_servers: Option<Vec<McpServerSpec>>,
    ) -> Result<LoadedSession, UiError> {
        self.load(id, mcp_servers.into(), None, false).await
    }

    /// Tests only: hold the load lock of `id`, so that a load of it waits.
    #[cfg(test)]
    pub(crate) async fn hold_load(&self, id: &str) -> Box<dyn std::any::Any + Send> {
        Box::new(self.inner.lock_session(id).await)
    }

    /// [`Self::load_session`] with everything a load can change. With a `cwd` the session works
    /// there from now on (its MCP servers start there), wherever it worked before, and keeps it. A
    /// session that is live moves too, unless its container has the folder it works in; a turn that
    /// runs ends in the folder it began in. `cwd` is
    /// checked as [`Self::start_session`] checks it; a refused load changes nothing.
    pub async fn load_session_with(
        &self,
        id: &str,
        options: LoadOptions,
    ) -> Result<LoadedSession, UiError> {
        self.load(id, options, None, false).await
    }

    /// [`Self::load_session_with`] for an owner outside the host (an SDK handle): the session comes
    /// with a hold ([`LoadedSession::hold`]).
    pub async fn load_session_held(
        &self,
        id: &str,
        options: impl Into<LoadOptions>,
    ) -> Result<LoadedSession, UiError> {
        self.load(id, options.into(), None, true).await
    }

    /// [`Self::load_session_with`] for a server's client: `origin` is asked about the stored session
    /// before it is made live, a folder and servers given here are recorded as the client's, and
    /// the client's HTTP MCP servers connect as `origin` allows.
    pub async fn load_session_for_client(
        &self,
        id: &str,
        options: impl Into<LoadOptions>,
        origin: ClientOrigin,
    ) -> Result<LoadedSession, UiError> {
        self.load(id, options.into(), Some(origin), false).await
    }

    /// Put what `change` names into `settings`, unless a value is not allowed.
    fn apply_settings(
        &self,
        change: &SettingsChange,
        settings: &mut SessionSettings,
    ) -> Result<(), UiError> {
        change.check()?;
        let longest = self.factory.longest_answer_wait();
        if let (Some(asked), Some(longest)) = (change.answer_timeout_seconds, longest) {
            if asked > longest.as_secs_f64() {
                return Err(UiError::invalid_argument(format!(
                    "answer_timeout_seconds may be at most {} here",
                    longest.as_secs()
                )));
            }
        }
        for folder in change.additional_folders.iter().flatten() {
            self.factory.admit_folder(folder)?;
        }
        change.apply(settings);
        Ok(())
    }

    /// Put the start options a load names into `state`.
    fn apply_load(
        &self,
        state: &mut SessionState,
        change: &SettingsChange,
        origin: Option<&ClientOrigin>,
    ) -> Result<(), UiError> {
        let from_client = origin.is_some();
        let files = self.factory.files();
        files.check_mode(change.sandbox)?;
        // what a client chose under another server is held to this one's limits
        let off = SandboxMode::Off;
        let chosen = change
            .sandbox
            .or(state.sandbox.filter(|_| state.client_set.sandbox));
        let switched = change.sandbox.is_none()
            && state.config_set.contains("sandbox")
            && state.config.get("sandbox").and_then(Value::as_str) == Some(off.as_str());
        let asked = if switched { Some(off) } else { chosen };
        state.unconfined_allowed =
            files.fixed_mode().is_none() && may_run_unconfined(origin, asked)?;
        state.trust_allowed = origin.is_none_or(|origin| origin.allow_trust);
        self.apply_settings(change, &mut state.options)?;
        if let Some(folders) = &change.additional_folders {
            state.folders = self
                .factory
                .files()
                .added(state.cwd.as_deref(), Some(folders))?;
            state.client_set.folders = from_client;
        }
        if let Some(sandbox) = change.sandbox {
            state.sandbox = Some(sandbox);
            state.client_set.sandbox = from_client;
            // it takes the place of what the option was set to
            state.config_set.remove("sandbox");
            if let Some(option) = state.config.get_mut("sandbox") {
                *option = json!(sandbox);
            }
        }
        files.take_place(state);
        Ok(())
    }

    async fn load(
        &self,
        id: &str,
        mut options: LoadOptions,
        origin: Option<ClientOrigin>,
        held: bool,
    ) -> Result<LoadedSession, UiError> {
        self.apply_settings(&options.settings, &mut SessionSettings::default())?;
        if let Some(servers) = &options.mcp_servers {
            for server in servers {
                server.validate()?;
            }
        }
        // refused before the session is looked for, whoever has it open
        options.cwd = self.factory.admit(
            None,
            options.cwd.as_deref(),
            options.mcp_servers.as_deref().unwrap_or(&[]),
        )?;
        // Run to its end on a task of its own; a session this load made live while its caller
        // stopped waiting is closed again, as nobody holds it.
        let host = self.clone();
        let id = id.to_string();
        let (answer, answered) = oneshot::channel();
        let keep = origin.as_ref().and_then(|origin| origin.keep.clone());
        tokio::spawn(async move {
            let _keep = keep;
            // The load lock is kept until the answer is taken: no other caller gets a session that
            // is then closed for want of this one.
            let load_guard = host.inner.lock_session(&id).await;
            confinement_known().await;
            let loaded = host
                .load_session_locked(&id, options, origin, held, false)
                .await;
            let made = loaded
                .as_ref()
                .ok()
                .filter(|loaded| loaded.newly_live)
                .map(|loaded| loaded.session.clone());
            let (inner, kept) = (host.inner.clone(), (load_guard, host));
            if let (Some(_kept), Some(session)) = (inner.deliver(answer, loaded, kept).await, made)
            {
                session.close_locked("closed").await;
            }
        });
        receive(answered).await
    }

    /// The load, for a caller that already holds the load lock of `id`. `deleting`: it is opened to
    /// be deleted, which no policy of the agent refuses and no damaged row; nobody else can find
    /// it then.
    async fn load_session_locked(
        &self,
        id: &str,
        options: LoadOptions,
        origin: Option<ClientOrigin>,
        held: bool,
        deleting: bool,
    ) -> Result<LoadedSession, UiError> {
        let LoadOptions {
            cwd,
            mcp_servers,
            settings,
        } = options;
        let live = self.inner.live.lock().get(id).cloned();
        if let Some(session) = live {
            if !session.is_closed() {
                // held before the load lock is given back: a close that spares a held session
                // takes that lock first
                let hold = session.hold_for_load(held);
                let (moved, changed) = {
                    let mut state = session.state.lock();
                    // on a copy: a refused load changes nothing
                    let mut next = state.clone();
                    let moved = cwd.is_some_and(|cwd| {
                        let moved = next.cwd.as_deref() != Some(cwd.as_str());
                        next.cwd = Some(cwd);
                        moved
                    });
                    if moved {
                        next.client_set.cwd = origin.is_some();
                    }
                    let may =
                        |state: &SessionState| (state.unconfined_allowed, state.trust_allowed);
                    let before = may(&next);
                    self.apply_load(&mut next, &settings, origin.as_ref())?;
                    session.keeps_mounted_folders(&state, &next)?;
                    let changed = settings != SettingsChange::default() || may(&next) != before;
                    if moved {
                        self.factory.session_opened(id, next.cwd.as_deref());
                    }
                    *state = next;
                    (moved, changed)
                };
                let folders = session.state.lock().all_folders();
                self.inner.jobs.opened(id, &folders);
                // a close that has since found the session held may have given up a start
                let given_up = held && session.start_given_up.swap(false, Ordering::SeqCst);
                // with servers given, the replacement starts them in the folder of now
                if moved || changed {
                    session.save_state();
                    session.sandbox_changed();
                }
                if let Some(servers) = mcp_servers {
                    session.replace_mcp_servers(servers, origin.as_ref()).await;
                } else if moved || given_up {
                    session.start_mcp_servers().await;
                }
                session.announce_commands();
                let last = session.last_sequence();
                return Ok(LoadedSession {
                    session,
                    hold,
                    last_sequence: last,
                    newly_live: false,
                    unread_jobs: None,
                });
            }
        }
        // A delete that was cut short is the only one that opens a session closed as deleted.
        let read = || match deleting {
            true => self.inner.store.load_deleted(id).map_err(ui_store_error),
            false => self.inner.store.load_state(id).map_err(ui_store_error),
        };
        if deleting {
            if !self.known_deletable(id)? {
                return Err(UiError::session_not_found(id));
            }
        } else {
            self.known(id)?;
        }
        // Owned before it is read: what is read is what is written back, as nobody else changes a
        // session this host owns.
        let claim = Claimed {
            mark: self.inner.claim_open(id)?,
            host: self.inner.clone(),
            id: id.to_string(),
            runtime: tokio::runtime::Handle::current(),
            kept: false,
        };
        let store = &self.inner.store;
        // a part that cannot be read stops no delete
        let mut unreadable = false;
        let mut unread_jobs = None;
        let state = match read() {
            Err(error) if deleting => {
                report(format_args!("{id}: cannot read its state: {error}"));
                unreadable = true;
                let jobs;
                (jobs, unread_jobs) = store.jobs_of_unreadable(id).map_err(ui_store_error)?;
                Some(SessionState {
                    jobs,
                    ..SessionState::default()
                })
            }
            state => state?,
        };
        let Some(state) = state else {
            // deleted elsewhere just now
            return Err(UiError::session_not_found(id));
        };
        if !deleting {
            self.factory.files().check_place(state.apart)?;
        }
        if mcp_servers.is_none() {
            // their values are not saved with a session; a refusal here releases the claim
            mcp::saved_values_missing(&state.mcp_servers)?;
        }
        if let Some(origin) = &origin {
            // what a client chose when the session was stored is held to the server's rules of now
            let mut asked = state.clone();
            if let Some(servers) = &mcp_servers {
                asked.mcp_servers = servers.clone();
                asked.client_set.mcp_servers = !servers.is_empty();
            }
            if cwd.is_some() {
                asked.cwd.clone_from(&cwd);
                asked.client_set.cwd = true;
            }
            self.apply_load(&mut asked, &settings, Some(origin))?;
            (origin.admit)(asked).await?;
        }
        let given = cwd.is_some();
        let folder = match cwd {
            // checked before the session was looked for
            Some(cwd) => Some(cwd),
            None if deleting => state.cwd.clone(),
            None => self
                .factory
                .admit(None, state.cwd.as_deref(), &[])
                .map_err(|mut error| {
                    error.message.push_str(
                        ": the session's folder cannot be used; load the session with a cwd to \
                         give it another one",
                    );
                    error
                })?,
        };
        // a stored session is checked again: its saved servers, folders and agent options may
        // predate the server's current policy
        if !deleting {
            let kept = settings.additional_folders.is_none();
            // one that is gone gives nothing and is listed as gone
            let present = self.factory.files().present(&state.folders);
            for folder in present.iter().filter(|_| kept) {
                self.factory.admit_folder(folder).map_err(|mut error| {
                    error.message.push_str(
                        ": a folder added to the session cannot be used; load the session with \
                         additional_folders to give it others",
                    );
                    error
                })?;
            }
            self.factory.admit(
                state.agent.as_ref(),
                None,
                mcp_servers.as_deref().unwrap_or(&state.mcp_servers),
            )?;
        }
        let last = self.inner.store.last_sequence(id).map_err(ui_store_error)?;
        // read while the claim can still be given back: a turn that cannot be ended is not loaded
        let interrupted = match open_turn(&self.inner.store, id, last) {
            Ok(turn) => turn,
            // a log that cannot be read can still be deleted
            Err(error) if deleting => {
                report(format_args!("{id}: cannot read its open turn: {error}"));
                unreadable = true;
                None
            }
            Err(error) => return Err(ui_store_error(error)),
        };
        let mut state = state;
        // The stored record says what is true now: the session is open again, the options have
        // the values of the definition it is loaded under except where the client changed one,
        // and servers given with the load replace the stored ones.
        if state.closed_reason.as_deref() != Some(store::DELETED) {
            state.closed_reason = None;
        }
        if given {
            state.client_set.cwd = origin.is_some();
        }
        state.cwd = folder;
        self.apply_load(&mut state, &settings, origin.as_ref())?;
        if !deleting {
            in_force::refuse_own_files_inside(&*self.factory, &self.inner.store, id, &state)?;
        }
        let had = |state: &SessionState| {
            (
                state.config.get("model").cloned(),
                state.config.get("effort").cloned(),
            )
        };
        let (model, effort) = had(&state);
        let mut replaced = self.apply_definition(id, &mut state);
        // What waited when the session ended waits for the user to go on; no turn takes it.
        state.queue.no_turn();
        state.queue.hold(queue::HoldReason::Reloaded);
        if !state.open_calls().is_empty() {
            let ended = match self.inner.store.results_of_last_turn(id, false) {
                Err(error) if deleting => {
                    report(format_args!("{id}: cannot read its last results: {error}"));
                    unreadable = true;
                    BTreeMap::new()
                }
                ended => ended.map_err(ui_store_error)?,
            };
            state.answer_open_calls_from(&ended, &interrupted_call());
        }
        if let Some(servers) = mcp_servers {
            state.client_set.mcp_servers = origin.is_some() && !servers.is_empty();
            state.mcp_servers = servers;
        }
        // A settings file that cannot be read is the error of each turn until it is repaired.
        let store = &self.inner.store;
        let read = in_force::InForce::read(id, &*self.factory, store, &state, None, None).ok();
        if let Some(read) = &read {
            let context = info::context(Some(id), &state, None);
            let options = self.factory.config_options(&context);
            read.configure(&mut state, &options, &*self.factory);
        }
        // (also where no settings file could be read)
        let of_files = read.as_ref().and_then(|read| read.effort(&*self.factory));
        let context = info::context(Some(id), &state, None);
        if state.config.get("model") != model.as_ref() {
            fit_effort(&*self.factory, &context, &mut state, of_files);
        }
        // Another model took the effort with it: said with the model, or for itself.
        let (now_model, now_effort) = had(&state);
        let said = replaced.iter().any(|key| key == "model" || key == "effort");
        if now_model != model && now_effort != effort && !said {
            replaced.push("effort".into());
        }
        // A sandbox apart knows its folders before the session says what confines it.
        self.inner.jobs.opened(id, &state.all_folders());
        let session = Session::new(
            self.inner.clone(),
            self.factory.clone(),
            id.to_string(),
            state,
            last,
            claim.keep(),
        );
        let mut unlisted = Unlisted(deleting.then(|| session.clone()));
        if let Some(read) = read {
            session.begin_with(read);
        }
        let stop = origin.as_ref().map(|origin| origin.stop.clone());
        *session.mcp_guard.lock() = origin.and_then(|origin| origin.mcp_guard);
        // held before anyone can find it, and so before a close can give up its servers' start
        let hold = session.hold_for_load(held);
        if unreadable {
            // what is stored stays as it is until it is deleted: this state is not the whole one
            let _log = session.log.lock();
            session.log_ended.store(true, Ordering::SeqCst);
            session.state_sealed.store(true, Ordering::SeqCst);
        }
        // Whoever finds the session from here on starts no turn in it before the last turn has its
        // end, a restore that was cut short is finished, and the jobs are taken over.
        let loading = (!deleting).then(|| session.hold_while_loading());
        if !deleting {
            let mut live = self.inner.live.lock();
            live.insert(id.to_string(), session.clone());
        }
        if !deleting {
            // also one that was cut short between two turns
            session.find_cut_compaction();
            session.end_compaction(
                CompactStatus::Failed,
                "the session's process ended during it",
            );
        }
        if let Some(turn) = interrupted {
            session.apply_interrupted_rules(turn);
        }
        // The mode, the folders, the working folder and `interactive` are those of this load.
        session.sandbox_changed();
        // The state as it was loaded, with what the log and every client are told about it: a
        // choice of the client that no longer holds. A store that refuses it is in the host's log.
        let _ = session.commit(|state, events| {
            let options = session.config_of(state);
            for key in &replaced {
                let value = options.iter().find(|o| o.key == *key).map(|o| &o.value);
                events.push((
                    kind::CONFIG_CHANGED.into(),
                    json!({"key": key, "value": value, "options": options}),
                ));
            }
            Ok::<_, UiError>(())
        });
        if !deleting {
            session.recover_changes().await;
        }
        // from before the jobs are checked: one that ends right after its check is not missed
        let notices = session.host.jobs.subscribe();
        session.adopt_jobs().await;
        session.spawn_job_listener(notices);
        drop(loading);
        if !deleting {
            // for a session that is only removed no server starts and no hook runs
            Box::pin(session.open_servers(stop)).await;
        }
        session.announce_commands();
        let last_sequence = session.last_sequence();
        unlisted.0 = None;
        Ok(LoadedSession {
            session,
            hold,
            last_sequence,
            newly_live: true,
            unread_jobs,
        })
    }

    /// The config of a session as it is loaded under this host's definition: every option the
    /// definition has, with the definition's value unless the client set that option at run time
    /// (`set_config`) to a value the definition still accepts. Options the definition no longer
    /// has are dropped. Returns the options whose value the client had set and which now have
    /// another: they are the definition's again.
    fn apply_definition(&self, id: &str, state: &mut SessionState) -> Vec<String> {
        let mut config = BTreeMap::new();
        let mut replaced = Vec::new();
        let context = info::context(Some(id), state, None);
        for option in self.factory.config_options(&context) {
            let chosen = state
                .config_set
                .contains(&option.key)
                .then(|| state.config.get(&option.key))
                .flatten()
                .filter(|value| option.validate(value).is_ok())
                .filter(|value| model_reads(&*self.factory, &option.key, value))
                // An empty model was the default of another definition where this one names a model.
                .filter(|value| {
                    let empty = option.key == "model" && value.as_str() == Some("");
                    !empty || *value == &option.value || self.factory.takes_blank_model()
                });
            let value = chosen.cloned().unwrap_or_else(|| option.value.clone());
            if chosen.is_none() && state.config_set.remove(&option.key) {
                replaced.push(option.key.clone());
            }
            config.insert(option.key, value);
        }
        // A model chosen while the definition offered one is said as ignored, as one no longer listed is.
        if self.factory.fixed_model().is_some() && state.config_set.contains("model") {
            replaced.push("model".into());
        }
        state.config_set.retain(|key| config.contains_key(key));
        state.config = config;
        replaced
    }

    /// The sessions this host's agent made, the most recently used first.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, UiError> {
        let owner = self.factory().agent_info().0;
        let listed = self.inner.store.listed(&owner, None, None, u64::MAX);
        let (rows, _) = listed.map_err(ui_store_error)?;
        Ok(rows.into_iter().map(|row| row.summary).collect())
    }

    pub fn summary(&self, id: &str) -> Result<SessionSummary, UiError> {
        self.known(id)?;
        self.inner
            .store
            .summary(id)
            .map_err(ui_store_error)?
            .ok_or_else(|| UiError::session_not_found(id))
    }

    /// Runs `hook` before each page of stored events this host reads from now on.
    #[cfg(test)]
    pub(crate) fn on_stored_page(&self, hook: Option<Box<dyn Fn() + Send>>) {
        *self.inner.on_stored_page.lock() = hook;
    }

    /// The stored events of any session (live or not), `after` a sequence.
    pub fn stored_events(&self, id: &str, after: u64) -> Result<Vec<CoreEvent>, UiError> {
        let mut events = Vec::new();
        self.each_stored_page(id, after, u64::MAX, |page| events.extend(page))?;
        Ok(events)
    }

    /// The stored events of a session up to the sequence `last`. What is logged after it, also while this reads,
    /// does not lengthen the read.
    pub(crate) fn stored_events_up_to(
        &self,
        id: &str,
        last: u64,
    ) -> Result<Vec<CoreEvent>, UiError> {
        let mut events = Vec::new();
        self.each_stored_page(id, 0, last, |page| events.extend(page))?;
        Ok(events)
    }

    /// Hand the stored events of a session `after` a sequence, up to `last`, to `take`, a page of the store at a
    /// time: the store is not held for the whole log, and the caller keeps only what it needs.
    fn each_stored_page(
        &self,
        id: &str,
        mut after: u64,
        last: u64,
        mut take: impl FnMut(Vec<CoreEvent>),
    ) -> Result<(), UiError> {
        self.known(id)?;
        while after < last {
            #[cfg(test)]
            if let Some(hook) = self.inner.on_stored_page.lock().as_ref() {
                hook();
            }
            let mut page = self
                .inner
                .store
                .events_after(id, after, STORED_PAGE)
                .map_err(ui_store_error)?;
            let Some(read) = page.last() else {
                break;
            };
            after = read.sequence;
            page.retain(|event| event.sequence <= last);
            take(page);
        }
        Ok(())
    }

    /// The stored events of any session (live or not) `after` a sequence, read from the store a
    /// page at a time as they are taken (the log as it stands while it is read).
    pub fn stored_reader(&self, id: &str, after: u64) -> Result<StoredEvents, UiError> {
        self.known(id)?;
        Ok(StoredEvents {
            store: self.inner.store.clone(),
            id: id.to_string(),
            after,
            buffer: Default::default(),
            finished: false,
        })
    }

    /// `session_not_found` unless this host's agent may use session `id`: agents can share a store,
    /// and none of them lists another's sessions.
    pub(crate) fn known(&self, id: &str) -> Result<(), UiError> {
        let owner = self.factory().agent_info().0;
        match self
            .inner
            .store
            .exists_for(id, &owner)
            .map_err(ui_store_error)?
        {
            true => Ok(()),
            false => Err(UiError::session_not_found(id)),
        }
    }

    /// A stored session's history view (superseded chunks and what a restore hides dropped), built a page of the store at
    /// a time: the raw log is never held whole.
    pub fn stored_history(&self, id: &str) -> Result<Vec<CoreEvent>, UiError> {
        let mut history = Vec::new();
        self.each_history_page(id, |page| history.extend(page))?;
        Ok(history)
    }

    /// Hand a stored session's history view to `take` a part at a time, in order: neither the raw
    /// log nor the view is held whole here.
    pub fn each_history_page(
        &self,
        id: &str,
        mut take: impl FnMut(Vec<CoreEvent>),
    ) -> Result<(), UiError> {
        let undone = self.undone(id)?;
        let hidden = |event: &CoreEvent| is_undone(&undone, event.sequence);
        let mut take = |mut view: Vec<CoreEvent>| {
            view.retain(|event| !hidden(event));
            if !view.is_empty() {
                take(view);
            }
        };
        let mut view = HistoryView::default();
        self.each_stored_page(id, 0, u64::MAX, |page| {
            page.into_iter().for_each(|event| view.push(event));
            take(view.take_settled());
        })?;
        take(view.finish());
        Ok(())
    }

    /// The sequences, first to last, of the events of session `id` that a restore hides.
    fn undone(&self, id: &str) -> Result<Vec<(u64, u64)>, UiError> {
        if let Ok(session) = self.session(id) {
            return Ok(session.undone());
        }
        let state = self.inner.store.load_state(id).map_err(ui_store_error)?;
        Ok(state.map(|state| state.undone).unwrap_or_default())
    }

    /// Close a session (`close` event reason `closed`); its log stays.
    /// Returns what the close could not wait for ([`CLOSE_LIMIT`]).
    pub async fn close_session(&self, id: &str) -> Result<Vec<String>, UiError> {
        self.close_session_with(id, "closed").await
    }

    /// Close a session with `reason` as its `session_closed` reason; its log stays.
    pub async fn close_session_with(&self, id: &str, reason: &str) -> Result<Vec<String>, UiError> {
        if reason == store::DELETED {
            // it would be taken for a delete to finish
            return Err(UiError::invalid_request(
                "the reason 'deleted' is that of a delete",
            ));
        }
        let session = self.session(id)?;
        Ok(session.close_with(reason).await)
    }

    /// Delete a session: it closes with reason `deleted`, whereby its jobs end, but for those in an
    /// isolated sandbox that outlive a close (`jobs_not_ended` names them); then its stored outputs,
    /// its state and its log are removed. The answer names what is left: it is remembered, and looked at again when a host opens the store
    /// or deletes another session. The delete runs to its end on a task of its own; one that the end
    /// of the process cuts short is finished when a host next opens the store.
    pub async fn delete_session(&self, id: &str) -> Result<SessionDeleted, UiError> {
        let host = self.clone();
        let id = id.to_string();
        detached(async move { host.delete_detached(&id).await })
            .await
            .unwrap_or_else(|| Err(shutting_down()))
    }

    /// Whether session `id` is stored whole and is this agent's, also when its delete was begun.
    fn known_deletable(&self, id: &str) -> Result<bool, UiError> {
        let owner = self.factory().agent_info().0;
        let store = &self.inner.store;
        store.deletable_for(id, &owner).map_err(ui_store_error)
    }

    /// The delete of a session that is not stored whole: what a delete of this host was stopped at
    /// is removed.
    async fn delete_again(&self, id: &str) -> Result<SessionDeleted, UiError> {
        let (host, factory, of) = (self.inner.clone(), self.factory.clone(), id.to_string());
        let finished = checkpoints::blocking(move || {
            if !host.left_undone(&of)? {
                return Ok(None);
            }
            let mark = host.claim_open(&of)?;
            let warnings = host.finish_delete(&of, factory.as_ref());
            drop(mark);
            let released = host.store.release(&of, &host.owner);
            let warnings = warnings.map_err(ui_store_error)?;
            released.map_err(ui_store_error)?;
            Ok(Some(warnings))
        });
        let Some(warnings) = finished.await? else {
            return Err(UiError::session_not_found(id));
        };
        Ok(SessionDeleted {
            jobs_not_ended: Vec::new(),
            warnings,
        })
    }

    async fn delete_detached(&self, id: &str) -> Result<SessionDeleted, UiError> {
        // as a close: an open in progress gives up starting its MCP servers
        let opening = self.inner.live.lock().get(id).cloned();
        if let Some(session) = opening {
            self.known(id)?;
            session.closing.cancel();
        }
        let _load_guard = self.inner.lock_session(id).await;
        let live = self.inner.live.lock().get(id).cloned();
        let (session, unread_jobs) = match live {
            Some(session) => {
                // it may have become live while this waited for the lock
                self.known(id)?;
                (session, None)
            }
            None => {
                if !self.known_deletable(id)? {
                    return self.delete_again(id).await;
                }
                let loaded = self
                    .load_session_locked(id, Some(Vec::new()).into(), None, false, true)
                    .await?;
                (loaded.session, loaded.unread_jobs)
            }
        };
        let mut unlisted = Unlisted(Some(session.clone()));
        // a session of which a part could not be read writes nothing
        let writes = !session.state_sealed.load(Ordering::SeqCst);
        let left = session.close_for_delete().await;
        // a restore that outlasted the close still needs the rows and the copies
        session.whole_ended().await;
        // The session goes here, under the load lock: a load of this id finds it either whole or
        // gone, and a delete the store refused before anything went is the caller's answer (the session
        // stays stored, closed). Its files go before its rows: as long as the rows are there, they name the files
        // and a delete cut short can be finished ([`HostInner::finish_deletes`]). Only the log of a
        // session that still has readers outlives this call, until they have drained it (a bounded
        // wait); nothing can load a session from a log alone.
        let draining = session.cursors.load(Ordering::SeqCst) != 0;
        let jobs = session.state.lock().jobs.clone();
        let host = &self.inner;
        // A restore that was cut short is ended first: without its rows and copies nobody can. Then the
        // row says that the delete was begun, also of a session that writes nothing itself.
        let mut undone = Undone(Some(id));
        let begun = {
            let (host, of) = (host.clone(), id.to_string());
            let begun = checkpoints::blocking(move || {
                let notes = host.end_restore(&of)?;
                host.mark_deleted(&of).map_err(ui_store_error)?;
                Ok(notes)
            });
            begun.await
        };
        // from here the owner row stays until all is removed, here or by the next host that opens the store
        unlisted.0 = None;
        if begun.is_err() {
            undone.0 = None;
        }
        let removed = match begun {
            Err(error) => Ok(Err(error)),
            Ok(notes) => {
                let (host, of, jobs) = (host.clone(), id.to_string(), jobs.clone());
                let results = session.mcp_outputs.clone();
                tokio::task::spawn_blocking(move || {
                    let removed = host.remove_stored(&of, &jobs, &left, &results, draining);
                    let mut removed = removed.map_err(ui_store_error)?;
                    removed.warnings.extend(notes);
                    Ok::<_, UiError>(removed)
                })
                .await
            }
        };
        let removed = match removed {
            Ok(removed) => removed,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => return Err(shutting_down()),
        };
        undone.0 = None;
        let deletes::Removed { mut warnings, rows } = match removed {
            Ok(removed) => removed,
            Err(error) => {
                // nothing was removed: closed as any other, for a later host must not finish a
                // delete that was said to have failed
                let state = {
                    let mut state = session.state.lock();
                    state.closed_reason = Some("closed".into());
                    state.clone()
                };
                if writes {
                    match host.store.save_state(id, &state, &host.owner.host) {
                        Ok(()) | Err(store::StoreError::NotOwner) => {}
                        Err(error) => report(format_args!("cannot keep session {id}: {error}")),
                    }
                }
                session.open_mark.lock().take();
                host.give_back(id, &session.runtime);
                return Err(error);
            }
        };
        let mark = session.open_mark.lock().take();
        warnings.extend(unread_jobs);
        warnings.extend(session.cut_short.lock().iter().cloned());
        let rows_removed = rows.is_ok();
        if draining {
            let host = host.clone();
            let id = id.to_string();
            let tail = session.clone();
            let read_out = ReadOut::new(&host, &id);
            tokio::spawn(async move {
                let _read_out = read_out;
                for _ in 0..100 {
                    if tail.cursors.load(Ordering::SeqCst) == 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                if let Err(error) = host.store.delete_events(&id) {
                    report(format_args!("cannot remove the log of {id}: {error}"));
                }
                drop(mark);
            });
        } else {
            drop(mark);
            if rows.is_err() {
                // given up, so that a host that looks for deletes to finish can take it
                host.give_back(id, &session.runtime);
            }
        }
        // (rows that are left are removed later, and the host is told then)
        if draining || rows_removed {
            self.factory.session_deleted(id);
        }
        // what another delete left may be free by now
        let (host, factory, id) = (self.inner.clone(), self.factory.clone(), id.to_string());
        drop(tokio::task::spawn_blocking(move || {
            host.finish_deletes(&factory, Some(&id));
        }));
        let jobs = jobs.iter().filter(|job| job.may_run());
        Ok(SessionDeleted {
            jobs_not_ended: jobs.map(JobRecord::info).collect(),
            warnings,
        })
    }

    /// Close every live session (process shutdown), all at the same time: one that is slow to
    /// close holds up no other.
    pub async fn shutdown(&self) {
        let sessions: Vec<_> = self.inner.live.lock().values().cloned().collect();
        futures::future::join_all(sessions.iter().map(|session| session.close_with("closed")))
            .await;
    }
}

/// The result of a call whose process ended while it ran or waited, when none is stored.
fn interrupted_call() -> String {
    crate::history_shape::unfinished_call_result("interrupted")
}

/// What the model reads for a call that needs an answer nobody can give.
const NOT_INTERACTIVE: &str =
    "Nobody can answer permission requests in this session (option `interactive` is off).";

/// Logs the open requests of a session: what is asked, and how it ended.
struct RequestLog(Weak<Session>);

impl pause::PauseObserver for RequestLog {
    fn opened(&self, request: &PauseRequest) -> bool {
        let Some(session) = self.0.upgrade() else {
            return false;
        };
        let (opened, _) = request.kinds();
        if let Ask::Plan(ask) = &request.ask {
            let plan = plan::presented(request, ask);
            let stored = session.commit::<_, UiError>(|state, events| {
                state.plan = Some(plan);
                events.push((opened.to_string(), request.payload()));
                Ok(())
            });
            return stored.is_ok();
        }
        let parent = request.parent_call.clone();
        let event = session.emit_with(opened, request.payload(), parent, None);
        !event.event_id.is_empty()
    }

    fn settled(&self, request: &PauseRequest, how: &Settled) -> Result<(), PauseError> {
        let stored = |stored: bool| stored.then_some(()).ok_or(PauseError::Unstored);
        let Some(session) = self.0.upgrade() else {
            return stored(false);
        };
        let (_, settled) = request.kinds();
        if !matches!(request.ask, Ask::Plan(_)) {
            let parent = request.parent_call.clone();
            let event = session.emit_with(settled, request.resolution(how), parent, None);
            return stored(!event.event_id.is_empty());
        }
        let approved = match how {
            Settled::Answered(Answer::Plan(PlanDecision::Approved { mode })) => Some(*mode),
            _ => None,
        };
        // In one write: the session is never in the new mode without the approval, nor the
        // other way round.
        let (mut late, cancelled) = (false, Settled::Cancelled);
        let written = session.commit::<_, UiError>(|state, events| {
            // The mode was changed just now: that is what holds, and the plan is not approved.
            late = approved.is_some() && Mode::parse(&state.mode) != Some(Mode::Plan);
            let (how, approved) = match late {
                true => (&cancelled, None),
                false => (how, approved),
            };
            if let Some(plan) = state.plan.as_mut().filter(|p| p.request_id == request.id) {
                plan::decided(plan, how);
            }
            events.push((settled.to_string(), request.resolution(how)));
            if let Some(mode) = approved {
                let mode = Mode::from(mode).as_str();
                state.mode = mode.to_string();
                let reason = ModeReason::PlanApproved;
                events.push((
                    kind::MODE_CHANGED.to_string(),
                    json!({"mode": mode, "reason": reason}),
                ));
            }
            Ok(())
        });
        stored(written.is_ok())?;
        if late {
            return Err(PauseError::Overtaken);
        }
        if approved.is_some() {
            session.sandbox_changed();
            session.rebuild_turn();
        }
        Ok(())
    }

    fn mask(&self, text: &str) -> String {
        let session = self.0.upgrade();
        session.map_or_else(String::new, |session| session.mask(text))
    }
}

/// The ACP clients that follow a session.
#[derive(Default)]
struct Clients {
    /// The number the last one got.
    last: u64,
    /// Whether each of them shows forms.
    here: HashMap<u64, bool>,
    /// The connection that opened the session is gone and wanted it closed, waiting at most this
    /// long: whoever leaves last does it.
    close: Option<Duration>,
}

/// The turn slot's holder: the running turn, or one about to start.
struct ActiveTurn {
    cancel: CancellationToken,
    /// Cancelled when the turn stops being the running one: whoever looks later still sees it.
    done: Arc<CancellationToken>,
    /// A compaction on request, or the load of the session, holds the slot: no turn that a message
    /// could steer.
    compaction: bool,
}

impl ActiveTurn {
    fn new(cancel: CancellationToken) -> (Self, turn::Slot) {
        let done = Arc::new(CancellationToken::new());
        let turn = Self {
            cancel: cancel.clone(),
            done: done.clone(),
            compaction: false,
        };
        (turn, turn::Slot { cancel, done })
    }
}

/// Events that were not stored, without an id.
struct Unstored {
    events: Vec<CoreEvent>,
    /// Why the store did not take a state without events. The session goes on.
    refused: Option<store::StoreError>,
}

/// An event before it has its place in the log.
struct NewEvent {
    kind: String,
    payload: Value,
    parent_tool_call_id: Option<String>,
    child_sequence: Option<u64>,
}

/// A call the engine started (from its `tool_start`), until its `tool_end`.
pub(crate) struct InFlightCall {
    pub id: String,
    pub name: String,
    pub path: Option<String>,
    pub old_text: Option<String>,
    pub kind: ish_data_plane::events::ToolKind,
    pub locations: Vec<Value>,
    pub gated: bool,
    /// Why it did not run.
    pub refused: Option<RefusedBy>,
    /// The ACP client's terminal running the call's command (a delegated `bash`).
    pub terminal_id: Option<String>,
    /// The signal that ended the command in that terminal.
    pub signal: Option<String>,
    /// That command did not finish: a signal ended it, or the terminal gave no exit code.
    pub unfinished: bool,
}

/// What this machine can confine is tried out once, by a process: not on a runtime's worker.
async fn confinement_known() {
    let _ = tokio::task::spawn_blocking(ish_caps::confine::status).await;
}

fn unconfined_refusal() -> UiError {
    UiError::forbidden(
        "allow_unconfined",
        "the clients of this server do not run commands outside the sandbox; the host of this \
         server allows it with the server option allow_unconfined",
    )
}

/// The refusal of a request that would change a closed session.
fn closed_refusal(id: &str) -> UiError {
    UiError::invalid_request(format!("session '{id}' is closed"))
}

#[cfg(test)]
type ControlHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Wait until the turn `done` belongs to has ended.
async fn turn_ended(done: &CancellationToken) {
    done.cancelled().await;
}

/// One session.
pub struct Session {
    // Lock order, where more than one is held: `active`, `save`, `state`, `log`.
    pub(crate) host: Arc<HostInner>,
    /// Builds its turns: the factory of the host value that started or loaded it.
    factory: Mutex<Arc<dyn SessionFactory>>,
    id: String,
    /// Says "open in this process" to every process that shares the store, until the session closes.
    open_mark: Mutex<Option<open_mark::OpenMark>>,
    pub(crate) state: Mutex<SessionState>,
    /// Held by one save at a time, from taking the state to writing it: saves land in the order they took it.
    save: Mutex<()>,
    log: Mutex<u64>,
    seq_tx: watch::Sender<u64>,
    active: Mutex<Option<ActiveTurn>>,
    /// Every open request to the user: permissions, questions and plans.
    pub(crate) pauses: Arc<Pauses>,
    pub(crate) in_flight: Mutex<Vec<InFlightCall>>,
    pub(crate) call_hooks: gate::CallHooks,
    sandbox: sandbox::Sandbox,
    /// The settings files, folders and hooks as they were last read.
    settings: in_force::Kept,
    /// What the session changes in its folders.
    recorder: checkpoints::Recorder,
    pub(crate) plan_arguments: Mutex<HashMap<String, Value>>,
    pub(crate) usage_streamed: AtomicBool,
    /// The running turn is to be built again at its next safe point ([`Session::rebuild_turn`]).
    rebuild: AtomicBool,
    /// The secret masker of the last turn built: what is stored of a conversation is masked with
    /// it, as the results of its tools are.
    masker: Mutex<Option<ish_data_plane::masking::SecretMasker>>,
    /// The [`Self::redactor`] for what the session's calls leave in files, and what is shown of a job's output:
    /// there once an agent was built, whose secrets it then knows.
    output_masker: Mutex<Option<Arc<Redactor>>>,
    /// The secrets the files of the session were last masked with, and the thread that does it.
    hidden_in_files: Mutex<(Vec<String>, Option<std::thread::JoinHandle<()>>)>,
    /// The same until then: a job of an earlier process may end before any agent is built.
    _early_masker: Arc<Redactor>,
    /// What the agents built for each sender mask with, the last one first.
    maskers: Mutex<Vec<(Option<Value>, Option<ish_data_plane::masking::SecretMasker>)>>,
    turn_owner: Mutex<queue_ops::TurnOwner>,
    /// The texts the running turn and its subagents are streaming.
    streams: Mutex<HashMap<String, turn::ChunkStream>>,
    /// Shows what the running calls' commands print.
    live_calls: live_output::LiveCalls,
    /// Hides secrets in everything the session stores and shows.
    redactor: Redactor,
    meter: Arc<meter::SessionMeter>,
    /// The compaction the log says was started and has not ended.
    compaction: Mutex<Option<String>>,
    pub(crate) mcp: tokio::sync::Mutex<Vec<mcp::McpConnection>>,
    clients: Mutex<Clients>,
    /// The cut results of the session's MCP servers, whichever list started them.
    mcp_outputs: Arc<ish_caps::mcp::McpOutputStore>,
    /// Where the full outputs of its commands and tools are.
    outputs: SessionOutputs,
    closed: AtomicBool,
    /// Cancelled to give up starting MCP servers ([`Session::close_unless_held`]); a child of
    /// `closing`.
    starts: Mutex<CancellationToken>,
    /// A start was given up.
    start_given_up: AtomicBool,
    /// Cancelled when a close starts: what a turn's host requests stop waiting on.
    closing: CancellationToken,
    /// What its writes may wait once it closes.
    close_waits: Arc<store::CloseWaits>,
    /// What the close did not wait for to its end.
    cut_short: Mutex<Vec<String>>,
    /// The warnings of the close, with the processes each names, until its last writes.
    close_notices: Mutex<Vec<(String, Vec<u32>)>>,
    /// The log of this open has ended (its `session_closed` is stored, or an event could not be
    /// stored): it takes no more events and its state is saved no more. Set under the `log` lock.
    log_ended: AtomicBool,
    /// The close of this open has logged (or tried to log) its `session_closed`: the stored state
    /// is no longer this open's to write. Set under the `log` lock.
    state_sealed: AtomicBool,
    /// Why the log of this open ended early: an event the store refused. Every reader gets it as
    /// its last event.
    log_failure: Mutex<Option<String>>,
    /// Decides the addresses of the connections to the HTTP MCP servers a client named.
    mcp_guard: Mutex<Option<AddressGuard>>,
    /// Told of every request for the user; one whose server is gone is told no more.
    request_notices: Mutex<Vec<Notified>>,
    /// Notified each time a turn has ended.
    turn_over: tokio::sync::Notify,
    cursors: AtomicUsize,
    /// [`SessionHold`]s on it: owners outside the session host (an SDK handle).
    holds: AtomicUsize,
    /// [`activity_clock_ms`] of the last event or client request.
    last_activity_ms: std::sync::atomic::AtomicU64,
    client: Mutex<Option<Arc<dyn ClientBackend>>>,
    /// The runtime the session was made on, for work started from a thread without one.
    runtime: tokio::runtime::Handle,
    /// Cancelled once the close has finished: `session_closed` is in the log and the session left
    /// the live map.
    shutdown: CancellationToken,
    /// Called by a control at `checked` (it found the session open) and `written` (its change is
    /// written and not yet logged), and by a close at `closing` (its last state is saved, its end
    /// is not logged yet).
    #[cfg(test)]
    control_hook: Mutex<Option<ControlHook>>,
    weak: Weak<Session>,
}

/// An owner of a session outside its host (an SDK handle): a server does not close a held session
/// when it closes or when the session is idle.
pub struct SessionHold(Arc<Session>);

impl Drop for SessionHold {
    fn drop(&mut self) {
        self.0.holds.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A session that is being deleted and that no list of live sessions names. A delete that panics
/// gives its ownership back, or every other host would be refused for as long as this one runs.
struct Unlisted(Option<Arc<Session>>);

impl Drop for Unlisted {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.closed.store(true, Ordering::SeqCst);
            session.closing.cancel();
            drop(CloseFinish {
                session: &session,
                release: true,
            });
        }
    }
}

/// Says that a delete stopped after it was begun and before the files went, by a panic or with its
/// runtime.
struct Undone<'a>(Option<&'a str>);

impl Drop for Undone<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            report(format_args!(
                "the delete of {id} was stopped before its files were removed: delete it again, or \
                 the next host that opens the store after this one ended removes them"
            ));
        }
    }
}

/// The log of a deleted session while its last readers have it.
struct ReadOut(Arc<HostInner>, String);

impl ReadOut {
    fn new(host: &Arc<HostInner>, id: &str) -> Self {
        host.read_out.lock().insert(id.to_string());
        Self(host.clone(), id.to_string())
    }
}

impl Drop for ReadOut {
    fn drop(&mut self) {
        self.0.read_out.lock().remove(&self.1);
    }
}

/// Ends a close however it ends (a panic included): the session leaves the live map if it is still
/// the entry of its id, and the close is announced as finished.
struct CloseFinish<'a> {
    session: &'a Session,
    /// False for a delete, which removes the owner with the rows: released first, another
    /// process could open the session in between.
    release: bool,
}

impl Drop for CloseFinish<'_> {
    fn drop(&mut self) {
        let session = self.session;
        {
            let mut live = session.host.live.lock();
            if live
                .get(&session.id)
                .is_some_and(|entry| std::ptr::eq(Arc::as_ptr(entry), session))
            {
                live.remove(&session.id);
            }
        }
        // A close that panicked half way logged no `session_closed`: the log and the state of
        // this open end here all the same, so nothing of it is written into a later open's.
        {
            let _log = session.log.lock();
            session.log_ended.store(true, Ordering::SeqCst);
            session.state_sealed.store(true, Ordering::SeqCst);
        }
        // the session is no longer live here: another host may open it (a delete gives the mark
        // and the row up once the session's rows are gone; one whose close panics leaves no
        // delete to do it)
        if self.release || std::thread::panicking() {
            session.open_mark.lock().take();
            let (host, id) = (&session.host, &session.id);
            let released = (session.close_waits)
                .limited(|hurry| host.store.release_unless(id, &host.owner, hurry));
            host.release_again(id, &session.runtime, released);
        }
        session.shutdown.cancel();
    }
}

impl Session {
    fn new(
        host: Arc<HostInner>,
        factory: Arc<dyn SessionFactory>,
        id: String,
        state: SessionState,
        last_sequence: u64,
        mark: Option<open_mark::OpenMark>,
    ) -> Arc<Self> {
        factory.session_opened(&id, state.cwd.as_deref());
        let mcp_outputs = Arc::new(open_mark::mcp_outputs(&host.store, &id));
        let outputs = open_mark::outputs(&host.store, &id);
        let meter = meter::SessionMeter::new(state.meter());
        let redactor = Redactor::new(factory.secrets());
        let sandbox = sandbox::Sandbox::open(&host.store, &*factory, &id, &state);
        redactor.learn(state.mcp_servers.iter().flat_map(mcp::secrets));
        let early_masker = Arc::new(redactor.clone());
        let reach = ish_caps::output_mask::Reach::Forms;
        ish_caps::jobs::set_output_masker(&id, &early_masker, reach);
        let (seq_tx, _) = watch::channel(last_sequence);
        let closing = CancellationToken::new();
        Arc::new_cyclic(|weak: &Weak<Self>| Self {
            open_mark: Mutex::new(mark),
            host,
            factory: Mutex::new(factory),
            id,
            state: Mutex::new(state),
            save: Mutex::new(()),
            log: Mutex::new(last_sequence),
            seq_tx,
            active: Mutex::new(None),
            pauses: Pauses::new(Arc::new(RequestLog(weak.clone()))),
            clients: Mutex::default(),
            in_flight: Mutex::new(Vec::new()),
            call_hooks: gate::CallHooks::default(),
            sandbox,
            settings: in_force::Kept::default(),
            recorder: checkpoints::Recorder::default(),
            plan_arguments: Mutex::new(HashMap::new()),
            usage_streamed: AtomicBool::new(false),
            rebuild: AtomicBool::new(false),
            masker: Mutex::new(None),
            output_masker: Mutex::new(None),
            hidden_in_files: Mutex::default(),
            _early_masker: early_masker,
            streams: Mutex::default(),
            live_calls: Default::default(),
            maskers: Mutex::default(),
            turn_owner: Mutex::default(),
            redactor,
            meter,
            compaction: Mutex::new(None),
            mcp: tokio::sync::Mutex::new(Vec::new()),
            mcp_outputs,
            outputs,
            closed: AtomicBool::new(false),
            starts: Mutex::new(closing.child_token()),
            start_given_up: AtomicBool::new(false),
            close_waits: Arc::new(store::CloseWaits::new(closing.clone())),
            cut_short: Mutex::default(),
            close_notices: Mutex::default(),
            closing,
            log_ended: AtomicBool::new(false),
            state_sealed: AtomicBool::new(false),
            log_failure: Mutex::new(None),
            mcp_guard: Mutex::new(None),
            request_notices: Mutex::default(),
            turn_over: tokio::sync::Notify::new(),
            cursors: AtomicUsize::new(0),
            holds: AtomicUsize::new(0),
            last_activity_ms: std::sync::atomic::AtomicU64::new(activity_clock_ms()),
            client: Mutex::new(None),
            // a session is made on the runtime that runs it
            runtime: tokio::runtime::Handle::current(),
            shutdown: CancellationToken::new(),
            #[cfg(test)]
            control_hook: Mutex::new(None),
            weak: weak.clone(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Hides the secrets this session knows of.
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn last_sequence(&self) -> u64 {
        *self.log.lock()
    }

    #[cfg(test)]
    fn control_at(&self, point: &str) {
        let hook = self.control_hook.lock().clone();
        if let Some(hook) = hook {
            hook(point);
        }
    }

    fn factory(&self) -> Arc<dyn SessionFactory> {
        self.factory.lock().clone()
    }

    /// What builds the turns of this session, with the host's functions it holds, for as long as the session is
    /// open. A copy of the session is served by it too, and keeps it when this session closes.
    pub fn served_by(&self) -> Option<Arc<dyn SessionFactory>> {
        let factory = self.factory();
        // Read in this order: a close marks the session before it gives the factory up.
        (!self.is_closed()).then_some(factory)
    }

    /// What the host knows the functions that serve this session by ([`SessionFactory::functions`]).
    pub fn functions(&self) -> Option<String> {
        self.factory().functions()
    }

    fn refuse_closed(&self) -> Result<(), UiError> {
        // the log has ended: nothing done from here on would be recorded
        if let Some(message) = self.log_failure() {
            return Err(ui_store_error_text(message));
        }
        if self.is_closed() {
            return Err(closed_refusal(&self.id));
        }
        Ok(())
    }

    /// Cancelled when a close of the session starts.
    pub fn closing(&self) -> &CancellationToken {
        &self.closing
    }

    /// Notified each time a turn of the session has ended (no turn runs then).
    pub fn turn_over(&self) -> &tokio::sync::Notify {
        &self.turn_over
    }

    /// Hold the session for an owner outside its host (an SDK handle) until the hold is dropped.
    pub fn hold(self: &Arc<Self>) -> SessionHold {
        self.holds.fetch_add(1, Ordering::SeqCst);
        SessionHold(self.clone())
    }

    /// A load's own step, under the load lock. A load that takes a hold (`held`) takes it with a
    /// new token for starting MCP servers, in place of one a close of the then unheld session
    /// cancelled, both under the lock [`Session::close_unless_held`] looks and cancels under. A
    /// load without one leaves the token: a close that waits behind it goes on.
    fn hold_for_load(self: &Arc<Self>, held: bool) -> Option<SessionHold> {
        let mut starts = self.starts.lock();
        held.then(|| {
            let hold = self.hold();
            *starts = self.closing.child_token();
            hold
        })
    }

    /// Whether an owner outside the host holds the session ([`Session::hold`]).
    pub fn is_held(&self) -> bool {
        self.holds.load(Ordering::SeqCst) > 0
    }

    /// Record client activity (a request that names the session).
    pub fn touch(&self) {
        self.last_activity_ms
            .store(activity_clock_ms(), Ordering::SeqCst);
    }

    /// Whether the session has been idle for at least `limit`: no turn running, no event reader
    /// attached, no outside owner, and no event or client request for that long.
    pub fn is_idle_for(&self, limit: Duration) -> bool {
        let quiet =
            activity_clock_ms().saturating_sub(self.last_activity_ms.load(Ordering::SeqCst));
        !self.turn_running()
            && self.open_cursors() == 0
            && !self.is_held()
            && u128::from(quiet) >= limit.as_millis()
    }

    pub fn mode(&self) -> Mode {
        mode_of(&self.state.lock())
    }

    pub fn cwd(&self) -> Option<String> {
        self.state.lock().cwd.clone()
    }

    pub fn mcp_server_specs(&self) -> Vec<McpServerSpec> {
        self.state.lock().mcp_servers.clone()
    }

    pub fn history(&self) -> Vec<Value> {
        let history = self.state.lock().history.clone();
        history.into_iter().map(Arc::unwrap_or_clone).collect()
    }

    /// The client backend (ACP `fs` / `terminal`), set by the ACP runner after `initialize`.
    pub fn set_client_backend(&self, client: Option<Arc<dyn ClientBackend>>) {
        *self.client.lock() = client;
    }

    pub fn client_backend(&self) -> Option<Arc<dyn ClientBackend>> {
        self.client.lock().clone()
    }

    pub(crate) fn save_state(&self) {
        let save = self.save.lock();
        self.save_now(&save);
    }

    fn save_now(&self, save: &parking_lot::MutexGuard<'_, ()>) {
        let state = {
            let mut state = self.state.lock();
            state.set_meter(self.meter.to_store());
            state.clone()
        };
        self.write_state(save, &state);
    }

    /// Writes `state`, inside the save lock `_save`. One save at a time, from taking the state to
    /// writing it: of two saves (a job notice's and a job end's) the one that took the newer state
    /// writes last, so the store never ends with the older one.
    fn write_state(&self, _save: &parking_lot::MutexGuard<'_, ()>, state: &SessionState) {
        #[cfg(test)]
        let held = save_gate::before_write(&self.id);
        // A closed session writes nothing more: the session may be loaded again by then, and the
        // stored state is that open's. The log lock is held over the check and the write, so the
        // log cannot end (and the close finish) between the two.
        {
            let _log = self.log.lock();
            if !self.state_sealed.load(Ordering::SeqCst) {
                let host = &self.host.owner.host;
                let store = &self.host.store;
                let saved = (self.close_waits)
                    .limited(|hurry| store.save_state_unless(&self.id, state, host, hurry));
                if let Err(error) = saved {
                    report(format_args!("cannot save state of {}: {error}", self.id));
                }
            }
        }
        #[cfg(test)]
        save_gate::after_write(&self.id, held);
    }

    /// Record one event: next sequence, stored, then announced to readers.
    pub(crate) fn emit(&self, kind: &str, payload: Value) -> CoreEvent {
        self.emit_with(kind, payload, None, None)
    }

    pub(crate) fn emit_with(
        &self,
        kind: &str,
        payload: Value,
        parent_tool_call_id: Option<String>,
        child_sequence: Option<u64>,
    ) -> CoreEvent {
        let new = NewEvent {
            kind: kind.to_string(),
            payload,
            parent_tool_call_id,
            child_sequence,
        };
        let recorded = self.record(None, None, vec![new]);
        recorded
            .unwrap_or_else(|unstored| unstored.events)
            .pop()
            .expect("one event for one")
    }

    /// Change the state and record the events that say so, in one write: both are stored, or the
    /// change did not happen. `change` works on a copy, adds its events to the list, and may
    /// refuse. Every step of a turn that must not be half done goes through here.
    pub(crate) fn commit<T, E: From<UiError>>(
        &self,
        change: impl FnOnce(&mut SessionState, &mut Vec<(String, Value)>) -> Result<T, E>,
    ) -> Result<(T, Vec<CoreEvent>), E> {
        let _save = self.save.lock();
        let mut state = self.state.lock();
        let mut next = state.clone();
        let mut events = Vec::new();
        let out = change(&mut next, &mut events)?;
        self.tell_queue(&mut next.queue, &mut events);
        next.set_meter(self.meter.to_store());
        let events = events
            .into_iter()
            .map(|(kind, payload)| NewEvent {
                kind,
                payload,
                parent_tool_call_id: None,
                child_sequence: None,
            })
            .collect();
        #[cfg(test)]
        let held = save_gate::before_write(&self.id);
        let recorded = self.record(Some(&next), None, events);
        #[cfg(test)]
        save_gate::after_write(&self.id, held);
        match recorded {
            Ok(events) => {
                next.checkpoint_writes.0.clear();
                *state = next;
                Ok((out, events))
            }
            Err(Unstored {
                refused: Some(error),
                ..
            }) => Err(ui_store_error(error).into()),
            Err(_) => Err(self.unstored_error().into()),
        }
    }

    /// Change what is kept for a project and record the events that say so, in one write.
    /// `Ok(false)`: it is not what the change was made for any more, and nothing is stored.
    fn commit_folder(
        &self,
        write: &store::FolderWrite,
        events: Vec<(String, Value)>,
    ) -> Result<bool, UiError> {
        let new = events.into_iter().map(|(kind, payload)| NewEvent {
            kind,
            payload,
            parent_tool_call_id: None,
            child_sequence: None,
        });
        match self.record(None, Some(write), new.collect()) {
            Ok(_) => Ok(true),
            Err(_) if self.log_ended.load(Ordering::SeqCst) => Err(self.unstored_error()),
            Err(_) => Ok(false),
        }
    }

    /// Store `state` and `folder` (when given) and the events under the next sequences, all or
    /// none, then announce the events. `Err`: nothing is stored; the events carry no id.
    fn record(
        &self,
        state: Option<&SessionState>,
        folder: Option<&store::FolderWrite>,
        new: Vec<NewEvent>,
    ) -> Result<Vec<CoreEvent>, Unstored> {
        let mut next = self.log.lock();
        // `session_closed` is the last event of this open: one that comes later (a turn that
        // outlived the close's wait) is not stored and takes no sequence, which a later open of the
        // session may be using by now.
        let ended = self.log_ended.load(Ordering::SeqCst);
        let closes = new.iter().any(|event| event.kind == kind::SESSION_CLOSED);
        if closes {
            self.state_sealed.store(true, Ordering::SeqCst);
        }
        let first = next.saturating_add(1);
        let mut events: Vec<CoreEvent> = new
            .into_iter()
            .zip(first..)
            .map(|(event, sequence)| CoreEvent {
                event_id: CoreEvent::event_id_for(&self.id, sequence),
                session_id: self.id.clone(),
                sequence,
                kind: event.kind,
                payload: {
                    let mut payload = event.payload;
                    self.redactor.mask_value(&mut payload);
                    payload
                },
                time_ms: SessionStore::now_ms(),
                parent_tool_call_id: event.parent_tool_call_id,
                child_sequence: event.child_sequence,
            })
            .collect();
        #[cfg(test)]
        events.iter().for_each(crate::event_schemas::session);
        let unstored = |mut events: Vec<CoreEvent>, last: u64| {
            for event in &mut events {
                event.event_id = String::new();
                event.sequence = last;
            }
            Err(Unstored {
                events,
                refused: None,
            })
        };
        if ended {
            return unstored(events, *next);
        }
        let host = &self.host.owner.host;
        let mask = |text: &str| self.hider().mask(text);
        let store = &self.host.store;
        let stored = (self.close_waits).limited(|hurry| match (state, events.as_slice()) {
            (None, [event]) if folder.is_none() => {
                store.append_event_unless(event, host, hurry, &mask)
            }
            _ => store.commit_unless(&self.id, host, hurry, state, folder, &events, &mask),
        });
        if matches!(stored, Err(store::StoreError::FolderChanged)) {
            return unstored(events, *next);
        }
        if let Err(error) = stored {
            let Some(event) = events.first() else {
                report(format_args!("cannot save state of {}: {error}", self.id));
                return Err(Unstored {
                    events,
                    refused: Some(error),
                });
            };
            // The event is not in the log, so it has no sequence: the log of this open ends at the
            // last stored event, its readers are told why, the running turn is stopped and the
            // session closes (it can be loaded again once the store takes writes).
            self.log_ended.store(true, Ordering::SeqCst);
            let message = format!("cannot append event {first} ('{}'): {error}", event.kind);
            report(format_args!("{}: {message}", self.id));
            *self.log_failure.lock() = Some(message);
            let last = *next;
            drop(next);
            self.seq_tx.send_modify(|_| {});
            self.close_after_log_failure();
            return unstored(events, last);
        }
        if let Some(event) = events.last_mut() {
            *next = event.sequence;
            if closes {
                self.log_ended.store(true, Ordering::SeqCst);
            }
            self.seq_tx.send_replace(event.sequence);
            self.touch();
        }
        self.tell_requests(&events);
        Ok(events)
    }

    /// Tell `notice` of the requests for the user that are open and of every later one, however its
    /// turn began. Told of each once, also when it is given more than once, and for as long as its
    /// owner keeps it. Those open now are read from the store on a thread of its own, which the
    /// caller may wait for; `None` when there is nothing to read. A read that failed is made again
    /// the next time the notice is given.
    pub(crate) fn tell_requests_to(
        &self,
        notice: &Arc<RequestNotice>,
    ) -> Option<tokio::task::JoinHandle<Result<(), store::StoreError>>> {
        let given = Arc::downgrade(notice);
        // What is left to read of a notice that is known; taken, so one caller reads it.
        let known = |notices: &mut [Notified]| {
            let mut notices = notices.iter_mut();
            let known = notices.find(|known| known.notice.ptr_eq(&given))?;
            Some(known.unread.take())
        };
        let left = known(&mut self.request_notices.lock());
        let last = match left {
            Some(unread) => unread?,
            None => {
                // Under the log's lock: a request up to `last` is told from the store, a later one
                // as it is recorded.
                let log = self.log.lock();
                let mut notices = self.request_notices.lock();
                if let Some(unread) = known(&mut notices) {
                    unread?
                } else {
                    notices.retain(|known| known.notice.strong_count() > 0);
                    notices.push(Notified {
                        notice: given.clone(),
                        unread: None,
                    });
                    *log
                }
            }
        };
        let (store, id, session) = (self.host.store.clone(), self.id.clone(), self.weak.clone());
        Some(self.runtime.spawn_blocking(move || {
            // as the log stood then: one that is answered by now is told of all the same
            let turn = open_turn(&store, &id, last).inspect_err(|error| {
                report(format_args!("{id}: cannot read its open requests: {error}"));
                if let Some(session) = session.upgrade() {
                    let mut notices = session.request_notices.lock();
                    let mut notices = notices.iter_mut();
                    if let Some(known) = notices.find(|known| known.notice.ptr_eq(&given)) {
                        known.unread = Some(last);
                    }
                }
            })?;
            for request in turn.into_iter().flat_map(|turn| turn.pending) {
                if let Some(notice) = given.upgrade() {
                    notice(&request);
                }
            }
            Ok(())
        }))
    }

    fn tell_requests(&self, events: &[CoreEvent]) {
        for event in events {
            if matches!(
                event.kind.as_str(),
                kind::PERMISSION_REQUESTED | kind::QUESTION_REQUESTED | kind::PLAN_PRESENTED
            ) {
                for known in self.request_notices.lock().iter() {
                    if let Some(notice) = known.notice.upgrade() {
                        notice(event);
                    }
                }
            }
        }
    }

    /// Why the log of this open ended before its `session_closed`: the store refused an event.
    pub fn log_failure(&self) -> Option<String> {
        self.log_failure.lock().clone()
    }

    /// Why an event of this session was not stored.
    fn unstored_error(&self) -> UiError {
        match self.log_failure() {
            Some(message) => ui_store_error_text(message),
            None => closed_refusal(&self.id),
        }
    }

    /// What cancels the turn that runs now.
    pub(crate) fn turn_cancel(&self) -> Option<CancellationToken> {
        self.active.lock().as_ref().map(|turn| turn.cancel.clone())
    }

    /// The store refused an event: stop the turn and close the session (reason `store_failed`),
    /// on a task of the session's runtime: the caller may be a thread of the host language, the
    /// turn, the close itself, or hold the turn slot.
    fn close_after_log_failure(&self) {
        // At once when the slot is free, so the turn starts nothing more; the task makes sure.
        if let Some(turn) = self
            .active
            .try_lock()
            .as_ref()
            .and_then(|slot| slot.as_ref())
        {
            turn.cancel.cancel();
        }
        let Some(session) = self.weak.upgrade() else {
            return;
        };
        self.runtime.spawn(async move {
            let token = session
                .active
                .lock()
                .as_ref()
                .map(|turn| turn.cancel.clone());
            if let Some(token) = token {
                token.cancel();
            }
            if !session.is_closed() {
                session.close_with("store_failed").await;
            }
        });
    }

    // ----- reading -----

    /// The events after `after_sequence` (all when `None`), then live ones, until the session
    /// closes.
    pub fn events(self: &Arc<Self>, after_sequence: Option<u64>) -> EventCursor {
        EventCursor::new(self.clone(), after_sequence.unwrap_or(0), None)
    }

    // ----- controls -----

    /// Run a turn. Returns once the turn has started; the handle yields the turn's events.
    pub async fn prompt(self: &Arc<Self>, parts: Vec<ContentPart>) -> Result<TurnHandle, UiError> {
        let turn_id = uuid::Uuid::new_v4().to_string();
        self.prompt_cancellable(parts, CancellationToken::new(), turn_id)
            .await
    }

    /// [`Self::prompt`] for a turn that `cancel` cancels: cancelled before the turn started, the
    /// prompt leaves nothing behind ([`turn::is_prompt_cancelled`]).
    pub(crate) async fn prompt_cancellable(
        self: &Arc<Self>,
        parts: Vec<ContentPart>,
        cancel: CancellationToken,
        turn_id: String,
    ) -> Result<TurnHandle, UiError> {
        let origin = queue_ops::origin();
        self.refuse_closed()?;
        if parts.is_empty() {
            return Err(UiError::invalid_request(
                "a prompt needs at least one content part",
            ));
        }
        let parts = turn::decodable_prompt(parts).await?;
        let slot = {
            let mut active = self.active.lock();
            // Checked again with the turn slot held: a close that began meanwhile either sees this
            // turn (and ends it) or is seen here.
            self.refuse_closed()?;
            if active.is_some() {
                return Err(UiError::turn_running());
            }
            let (turn, slot) = ActiveTurn::new(cancel);
            *active = Some(turn);
            turn::Preparing::new(self, slot)
        };
        #[cfg(test)]
        self.control_at("preparing");
        let (message, start) = match self
            .start_prompt(parts, &slot.cancel, turn_id, origin)
            .await
        {
            Ok(started) => started,
            Err(refused) => {
                if turn::is_prompt_cancelled(&refused) {
                    // As a cancel of a running turn: what waits, waits on.
                    let _ = self.commit::<_, UiError>(|state, _| {
                        state.queue.hold(queue::HoldReason::Cancelled);
                        Ok(())
                    });
                }
                // (Which `slot` lets go of.)
                return Err(refused);
            }
        };
        let handle = self.spawn_turn(slot.started(), message);
        let cursor = EventCursor::new(self.clone(), start.saturating_sub(1), Some(kind::TURN_END));
        Ok(TurnHandle {
            cursor,
            task: Some(handle),
        })
    }

    /// The turn whose `done` this is stops being the running one (nothing when it already
    /// stopped), and whoever waits for its end is woken.
    pub(super) fn finish_turn(&self, done: &Arc<CancellationToken>) {
        let finished = {
            let mut active = self.active.lock();
            match active.as_ref() {
                Some(turn) if Arc::ptr_eq(&turn.done, done) => active.take(),
                _ => None,
            }
        };
        if finished.is_some() {
            done.cancel();
            self.turn_over.notify_waiters();
        }
    }

    pub(super) fn end_panicked_turn(
        &self,
        turn_id: &str,
        done: &Arc<CancellationToken>,
        panic: &(dyn std::any::Any + Send),
    ) {
        self.settings_turn_over();
        let what = panic
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "no message".to_string());
        let message = format!("the turn stopped on an internal error: {what}");
        self.pauses.withdraw_all(Withdrawal::Cancelled);
        self.end_open_calls("failed");
        self.plan_arguments.lock().clear();
        self.usage_streamed.store(false, Ordering::SeqCst);
        let reason = ish_data_plane::events::StopReason::Error.as_str();
        let payload = json!({"turn_id": turn_id, "stop_reason": reason, "message": message,
                             "error": {"code": "unclassified_error", "message": message},
                             "result": {"content": "", "stop_reason": reason,
                                        "tool_calls_count": 0, "jobs": self.jobs()}});
        let settled = self.settled_results();
        // the slot is freed as the end is recorded, as for any other turn (`end_turn`)
        let finished = {
            let mut active = self.active.lock();
            let finished = match active.as_ref() {
                Some(turn) if Arc::ptr_eq(&turn.done, done) => active.take(),
                _ => None,
            };
            let _ = self.commit::<_, UiError>(|state, events| {
                state
                    .queue
                    .turn_ended(ish_data_plane::events::StopReason::Error);
                state
                    .answer_open_calls_from(&settled, crate::history_shape::UNFINISHED_CALL_RESULT);
                events.push((kind::TURN_END.to_string(), payload));
                Ok(())
            });
            finished
        };
        if finished.is_some() {
            done.cancel();
            self.turn_over.notify_waiters();
        }
    }

    /// Cancel the running turn (none: nothing happens). The session stays usable.
    pub fn cancel(&self) {
        let token = self.active.lock().as_ref().map(|turn| turn.cancel.clone());
        if let Some(token) = token {
            token.cancel();
        }
        self.pauses.withdraw_all(Withdrawal::Cancelled);
    }

    /// Cancel the running turn because of request `id`, which cannot be answered. Nothing happens
    /// when the request was settled meanwhile: the turn went on.
    pub(crate) fn cancel_for(&self, id: &str) {
        let token = self.active.lock().as_ref().map(|turn| turn.cancel.clone());
        let open = self.pauses.withdraw(id, || {
            if let Some(token) = &token {
                token.cancel();
            }
        });
        if open {
            self.pauses.withdraw_all(Withdrawal::Cancelled);
        }
    }

    /// How many event readers (cursors, turn streams) are attached right now.
    pub fn open_cursors(&self) -> usize {
        self.cursors.load(Ordering::SeqCst)
    }

    pub fn turn_running(&self) -> bool {
        self.active.lock().is_some()
    }

    /// Answer a permission request with one of its options. An unknown option keeps the request
    /// pending (`unknown_permission_option`).
    pub fn answer_permission(&self, request_id: &str, option_id: &str) -> Result<(), UiError> {
        self.answer_permission_from(request_id, option_id, true, true)
    }

    /// [`Self::answer_permission`] of a caller that may let a command run outside the sandbox
    /// only when `unconfined`, and keep a rule for a project only when `may_trust`.
    pub(crate) fn answer_permission_from(
        &self,
        request_id: &str,
        option_id: &str,
        unconfined: bool,
        may_trust: bool,
    ) -> Result<(), UiError> {
        let open = self.pauses.pending().into_iter();
        let ask = open
            .filter(|request| request.id == request_id)
            .find_map(|request| match request.ask {
                Ask::Permission(ask) => Some(ask),
                _ => None,
            });
        let Some(ask) = ask else {
            return Err(UiError::item_not_found(ItemKind::Permission, request_id));
        };
        if ask.unconfined.is_some() && option_id.starts_with("allow") {
            self.allow_unconfined(unconfined)?;
        }
        if option_id == ish_data_plane::events::PermissionOption::ALLOW_PROJECT && !may_trust {
            return Err(permissions::project_rule_refusal());
        }
        match self
            .pauses
            .answer(request_id, &json!({ "option_id": option_id }))
        {
            Ok(()) => Ok(()),
            Err(PauseError::InvalidAnswer { .. }) => Err(UiError::new(
                UiErrorCode::UnknownPermissionOption,
                format!("unknown permission option '{option_id}'"),
            )
            .with_details(json!({"request_id": request_id, "options": ask.options}))),
            // settled just now by someone else
            Err(_) => Err(UiError::item_not_found(ItemKind::Permission, request_id)),
        }
    }

    /// The server this session belongs to lets its clients run commands outside the sandbox.
    /// `client`: whether the caller itself may.
    fn allow_unconfined(&self, client: bool) -> Result<(), UiError> {
        if client && self.state.lock().unconfined_allowed {
            return Ok(());
        }
        Err(unconfined_refusal())
    }

    /// The sequences a restore hides, as `(first, last)`.
    pub(crate) fn undone(&self) -> Vec<(u64, u64)> {
        self.state.lock().undone.clone()
    }

    /// The ids of the requests (permissions, questions, plans) that wait for an answer.
    pub fn open_requests(&self) -> Vec<String> {
        let open = self.pauses.pending().into_iter();
        open.map(|request| request.id).collect()
    }

    pub fn pending_permissions(&self) -> Vec<String> {
        let open = self.pauses.pending().into_iter();
        open.filter(|request| matches!(request.ask, Ask::Permission(_)))
            .map(|request| request.id)
            .collect()
    }

    /// Switch mode; acts on a running turn too (the tool list of the next model request).
    pub fn set_mode(&self, mode: &str) -> Result<(), UiError> {
        self.refuse_closed()?;
        let parsed = Mode::parse(mode).ok_or_else(|| {
            UiError::new(
                UiErrorCode::InvalidOptionValue,
                format!("unknown mode '{}'", self.redactor.mask(mode)),
            )
            .with_details(json!({"allowed_values": Mode::ALL.map(|mode| mode.as_str())}))
        })?;
        #[cfg(test)]
        self.control_at("checked");
        // Who chooses a mode while a plan waits has decided on the plan.
        let decision = match parsed {
            Mode::Auto => PlanDecision::Approved {
                mode: pause::StartMode::Auto,
            },
            Mode::Ask => PlanDecision::Approved {
                mode: pause::StartMode::Ask,
            },
            Mode::Plan | Mode::Readonly => PlanDecision::Rejected { text: None },
        };
        let approves = matches!(decision, PlanDecision::Approved { .. });
        let decided = self.pauses.decide_plan(decision);
        match decided {
            Ok(true) if approves => return Ok(()),
            // Another switch came first; this one is the later.
            Ok(_) | Err(PauseError::Overtaken) => {}
            Err(_) => return Err(self.unstored_error()),
        }
        self.commit(|state, events| {
            state.mode = parsed.as_str().to_string();
            events.push((
                kind::MODE_CHANGED.into(),
                json!({"mode": parsed.as_str(), "reason": "set"}),
            ));
            #[cfg(test)]
            self.control_at("changing");
            Ok::<_, UiError>(())
        })?;
        self.sandbox_changed();
        Ok(())
    }

    /// Every option with its current value and allowed values.
    pub fn config(&self) -> Vec<ConfigOption> {
        self.config_of(&self.state.lock())
    }

    fn config_of(&self, state: &SessionState) -> Vec<ConfigOption> {
        let factory = self.factory();
        let mut options = options_of(&*factory, &self.context_of(state), state);
        // (a list the program was started with counts before that of the files)
        if let (Some(read), false) = (self.settings_read(), factory.given("models")) {
            read.offer_models(&mut options, &*factory);
        }
        options
    }

    pub fn set_config(&self, key: &str, value: Value) -> Result<ConfigOption, UiError> {
        self.set_config_from(key, value, true)
    }

    /// [`Self::set_config`] of a caller that may turn the sandbox off only when `unconfined`.
    pub(crate) fn set_config_from(
        &self,
        key: &str,
        value: Value,
        unconfined: bool,
    ) -> Result<ConfigOption, UiError> {
        self.refuse_closed()?;
        let mut options = self.config();
        let Some(index) = options.iter().position(|o| o.key == key) else {
            let fixed = (key == "model").then(|| self.factory().fixed_model().map(str::to_string));
            if let Some(why) = fixed.flatten() {
                return Err(UiError::new(UiErrorCode::InvalidArgument, why));
            }
            return Err(UiError::new(
                UiErrorCode::UnknownOption,
                format!("unknown option '{key}'"),
            )
            .with_details(
                json!({"options": options.iter().map(|o| o.key.clone()).collect::<Vec<_>>()}),
            ));
        };
        if key == "sandbox" {
            self.factory()
                .files()
                .check_mode(apart::asked_mode(&value))?;
        }
        options[index].validate(&value)?;
        // No name is no model: the next turn would call another than `config()` says. An empty one is taken where
        // it says something: it is what the factory offers, or stands for its default.
        let blank = value.as_str().is_some_and(|name| name.trim().is_empty());
        let means = || {
            let factory = self.factory();
            let context = self.context_of(&self.state.lock().clone());
            let own = factory.config_options(&context);
            factory.takes_blank_model()
                || own
                    .iter()
                    .any(|own| own.key == "model" && own.value == value)
        };
        if key == "model" && blank && !(value.as_str() == Some("") && means()) {
            return Err(options[index].refused());
        }
        if let Some(model) = value.as_str().filter(|_| key == "model" && !blank) {
            let read = self.factory().check_model(model);
            read.map_err(|why| UiError::new(UiErrorCode::InvalidArgument, why))?;
        }
        if key == "sandbox" && value.as_str() == Some(SandboxMode::Off.as_str()) {
            self.allow_unconfined(unconfined)?;
        }
        let switched = key == "model" && options[index].value != value;
        options[index].value = value.clone();
        self.commit(|state, events| {
            state.config.insert(key.to_string(), value.clone());
            // the client's choice: it outlives a load under a definition with another default
            state.config_set.insert(key.to_string());
            if switched {
                let read = self.settings_read();
                let factory = self.factory();
                let of_files = read.as_deref().and_then(|read| read.effort(&*factory));
                let context = self.context_of(state);
                fit_effort(&*factory, &context, state, of_files);
            }
            // from the held state: another option changed meanwhile is listed with its new value
            let all = self.config_of(state);
            events.push((
                kind::CONFIG_CHANGED.into(),
                json!({"key": key, "value": value, "options": all}),
            ));
            Ok::<_, UiError>(())
        })?;
        if key == "sandbox" {
            self.sandbox_changed();
        }
        if key == features::SKILLS {
            self.announce_commands();
        }
        Ok(options.swap_remove(index))
    }

    /// The session's jobs. Waits for the calls of its own that were cancelled and have not returned.
    pub fn jobs(&self) -> Vec<JobInfo> {
        self.masked_jobs(off_the_worker(|| self.host.jobs.list(&self.id)))
    }

    /// [`Self::jobs`] on the blocking pool, for a task: nothing else waits with it, on any runtime.
    pub(super) async fn jobs_listed(&self) -> Vec<JobInfo> {
        let (jobs, id) = (self.host.jobs.clone(), self.id.clone());
        match tokio::task::spawn_blocking(move || jobs.list(&id)).await {
            Ok(listed) => self.masked_jobs(listed),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // the runtime shuts down
            Err(_) => Vec::new(),
        }
    }

    /// A job's command as the session stores and lists it: without secrets. A job host has the command as it
    /// runs.
    fn masked_command(&self, command: &str) -> String {
        let masked = self.hider().mask(command);
        // A long command is listed cut, and the cut may go through a secret.
        match masked.strip_suffix('…') {
            Some(body) => self.redactor.mask_cut(body) + "…",
            None => masked,
        }
    }

    fn masked_jobs(&self, mut jobs: Vec<JobInfo>) -> Vec<JobInfo> {
        for job in &mut jobs {
            job.command = self.masked_command(&job.command);
        }
        jobs
    }

    /// What is stored to take a job over ([`store::JobRecord::control`]), without secrets. Its supervisor and
    /// processes are found by their address and identity, not by these texts. The shell's command line is compared
    /// with what a process shows, which a masked one never equals: one that holds a secret is left out, and such a
    /// job keeps the call's command when no supervisor answers.
    fn masked_control(&self, control: Option<Value>) -> Option<Value> {
        let mut control = control?;
        let mask = |command: &mut Value| {
            if let Value::String(text) = command {
                *text = self.masked_command(text);
            }
        };
        if let Some(command) = control.get_mut("command") {
            mask(command);
        }
        let jobs = control.get_mut("jobs").and_then(Value::as_array_mut);
        for job in jobs.into_iter().flatten() {
            if let Some(command) = job.get_mut("command") {
                mask(command);
            }
        }
        if let Some(line) = control.get_mut("shell_line") {
            let secret = line.as_str().is_some_and(|l| self.hider().mask(l) != l);
            if secret {
                *line = Value::Null;
            }
        }
        Some(control)
    }

    /// End a background job; emits `background_job_ended`. Ending waits for the job's processes
    /// (seconds), so it runs on the blocking pool.
    pub async fn end_job(&self, job_id: &str) -> Result<JobEnd, UiError> {
        self.refuse_closed()?;
        let (jobs, id, job) = (self.host.jobs.clone(), self.id.clone(), job_id.to_string());
        let ending = move || (jobs.now(&id), jobs.end(&id, &job));
        let end = match tokio::task::spawn_blocking(ending).await {
            Ok((now, end)) => {
                // the listener may be behind: the job's start is in the log before its end
                self.catch_up_jobs(now);
                end?
            }
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => return Err(shutting_down()),
        };
        self.record_job_end(&end.job_id, end.exit_code, end.signal.clone());
        Ok(end)
    }

    /// Record that a job of this session started. The listener, `end_job` and the close can all come
    /// here: only the first writes it.
    fn record_job_start(
        &self,
        job: JobInfo,
        start_token: Option<String>,
        control: Option<Value>,
        procs: Vec<(u32, u64)>,
    ) {
        let command = self.masked_command(&job.command);
        let control = self.masked_control(control);
        let _ = self.commit(|state, events| {
            if state.jobs.iter().any(|known| known.job_id == job.job_id) {
                return Ok(());
            }
            events.push((
                kind::BACKGROUND_JOB_STARTED.into(),
                json!({"job_id": job.job_id, "pid": job.pid, "command": command,
                       "started_at": job.started_at}),
            ));
            state.jobs.push(JobRecord {
                job_id: job.job_id,
                pid: job.pid,
                command,
                started_at: job.started_at,
                start_token,
                state: "running".into(),
                exit_code: None,
                signal: None,
                tracking: job.tracking,
                control,
                procs,
                log_path: job.log_path,
            });
            Ok::<_, UiError>(())
        });
    }

    fn record_job_end(&self, job_id: &str, exit_code: Option<i64>, signal: Option<String>) {
        // The job listener and `end_job` can both come here: the second finds the end stored. A
        // store that refuses it ends the session's log, which says why.
        let _ = self.commit(|state, events| {
            // The end of a job whose start is not in the log is not told either.
            let known = state.jobs.iter_mut().find(|j| j.job_id == job_id);
            let Some(job) = known.filter(|job| job.state != "exited") else {
                return Ok(());
            };
            job.state = "exited".into();
            job.exit_code = exit_code;
            job.signal = signal.clone();
            events.push((
                kind::BACKGROUND_JOB_ENDED.into(),
                json!({"job_id": job_id, "exit_code": exit_code, "signal": signal}),
            ));
            Ok::<_, UiError>(())
        });
        self.job_ended();
    }

    /// Record the starts and ends in `now` ([`JobHost::now`]) that this session has not recorded.
    fn catch_up_jobs(&self, now: Vec<JobNotice>) {
        for notice in now {
            let state_of = |id: &str| {
                let state = self.state.lock();
                let job = state.jobs.iter().find(|job| job.job_id == id);
                job.map(|job| job.state.clone())
            };
            match notice {
                JobNotice::Started {
                    job,
                    start_token,
                    control,
                    procs,
                    ..
                } if state_of(&job.job_id).is_none() => {
                    self.record_job_start(job, start_token, control, procs);
                }
                JobNotice::Ended {
                    job_id,
                    exit_code,
                    signal,
                    ..
                } if state_of(&job_id).is_some_and(|state| state != "exited") => {
                    self.record_job_end(&job_id, exit_code, signal);
                }
                _ => {}
            }
        }
    }

    /// Notices of the job host were lost: record what they said, as far as the host still knows it.
    async fn recover_job_notices(&self) {
        // Before the host is asked: a job that it does not know then has ended. One without
        // `control` that was found after a restart is not the host's to know.
        let running: Vec<String> = {
            let state = self.state.lock();
            let jobs = state.jobs.iter();
            jobs.filter(|job| {
                job.state == "running" || (job.state == "orphaned" && job.control.is_some())
            })
            .map(|job| job.job_id.clone())
            .collect()
        };
        let (jobs, id) = (self.host.jobs.clone(), self.id.clone());
        let Ok(now) = tokio::task::spawn_blocking(move || jobs.now(&id)).await else {
            return;
        };
        let known: HashSet<String> = now
            .iter()
            .filter_map(|notice| match notice {
                JobNotice::Started { job, .. } => Some(job.job_id.clone()),
                _ => None,
            })
            .collect();
        self.catch_up_jobs(now);
        for job_id in running.iter().filter(|id| !known.contains(*id)) {
            self.record_job_end(job_id, None, None);
        }
    }

    /// The running turn's cancel token and the token that says it ended.
    fn running_turn(&self) -> Option<(CancellationToken, Arc<CancellationToken>)> {
        self.active
            .lock()
            .as_ref()
            .map(|turn| (turn.cancel.clone(), turn.done.clone()))
    }

    /// Close the session (reason `closed`) and wait until it has closed, however long that takes: a
    /// caller that ends its process next cuts nothing short.
    pub async fn close(&self) {
        if let Some(close) = self.closing_task("closed") {
            let _ = close.await;
        }
    }

    /// Close with `reason` as the `session_closed` reason. A caller waits at most [`CLOSE_LIMIT`]:
    /// returns what the close could not wait for, or that it goes on.
    pub(crate) async fn close_with(&self, reason: &str) -> Vec<String> {
        let until = tokio::time::Instant::now() + self.close_waits.limits().answer;
        let Some(close) = self.closing_task(reason) else {
            return Vec::new();
        };
        // A restore of files is not cut short, nor is an open or a delete that has the lock.
        if tokio::time::timeout_at(until, close).await.is_err() {
            let still = "the session was still closing when the time of its close was over: it \
                         goes on, and the session is closed when it has ended";
            report(format_args!("session {}: {still}", self.id));
            let mut said = self.cut_short.lock().clone();
            said.push(still.to_string());
            return said;
        }
        self.cut_short.lock().clone()
    }

    /// Begin the close. It holds the load lock of the session's id (a load or delete of the same id
    /// waits for it) and runs to its end on a task of its own, so a caller that stops waiting does
    /// not leave the session half closed. A second close waits for the first.
    fn closing_task(&self, reason: &str) -> Option<impl std::future::Future<Output = Option<()>>> {
        let session = self.weak.upgrade()?;
        // Told first: an open that still holds the lock gives up starting its MCP servers.
        session.closing.cancel();
        let reason = reason.to_string();
        let life = session.host.life.upgrade();
        Some(detached(async move {
            let _life = life;
            let _load_guard = session.host.lock_session(&session.id).await;
            session.close_locked(&reason).await;
        }))
    }

    /// Say what the close did not wait for: in the log and in its answer.
    fn cut_short(&self, message: String, pids: &[u32]) {
        self.cut_short.lock().push(message.clone());
        self.close_notice(message, pids);
    }

    /// A warning of the close. Its event is stored with the last writes: one stored before would
    /// wait for a locked store on their account, and end the log if it could not be stored.
    fn close_notice(&self, message: String, pids: &[u32]) {
        report(format_args!("session {}: {message}", self.id));
        self.close_notices.lock().push((message, pids.to_vec()));
    }

    /// Close the session (reason `closed`) unless an owner outside the host holds it
    /// ([`Session::hold`]). The hold is looked at under the lock a load takes its own hold under
    /// ([`LoadedSession::hold`]): a session loaded meanwhile is not closed under its new owner.
    /// `true`: the session is closed.
    pub async fn close_unless_held(&self) -> bool {
        let Some(session) = self.weak.upgrade() else {
            return true;
        };
        // nobody to start servers for: a load or create in progress stops waiting for them
        {
            let starts = session.starts.lock();
            if !session.is_held() {
                starts.cancel();
            }
        }
        let life = session.host.life.upgrade();
        detached(async move {
            let _life = life;
            let _load_guard = session.host.lock_session(&session.id).await;
            if session.is_held() {
                // taken into a handle after all: what was given up is started now
                *session.starts.lock() = session.closing.child_token();
                if session.start_given_up.swap(false, Ordering::SeqCst) && !session.is_closed() {
                    session.start_mcp_servers().await;
                }
                return false;
            }
            session.close_locked("closed").await;
            true
        })
        .await
        .unwrap_or(true)
    }

    /// Whether a close of the session has finished: its `session_closed` is logged and it left
    /// the live sessions.
    pub fn close_finished(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    /// Close the session (reason `idle`) if it still is idle for `limit` once the close can
    /// begin: a turn, a reader, a holder or a request that came since it was found idle keeps it.
    /// `true`: this call closed it.
    pub async fn close_if_idle(&self, limit: Duration) -> bool {
        let Some(session) = self.weak.upgrade() else {
            return false;
        };
        let life = session.host.life.upgrade();
        detached(async move {
            let _life = life;
            let _load_guard = session.host.lock_session(&session.id).await;
            if !session.is_idle_for(limit) || session.closed.swap(true, Ordering::SeqCst) {
                return false;
            }
            session.wind_down("idle", true).await;
            true
        })
        .await
        .unwrap_or(false)
    }

    /// The close, for a caller that holds the load lock of the session's id.
    async fn close_locked(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.wind_down(reason, true).await;
    }

    /// [`Self::close_locked`] for a delete, which removes the owner row with the session's rows and
    /// lets no job outlive the session. Returns the processes that could not be ended.
    async fn close_for_delete(&self) -> Vec<u32> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Vec::new();
        }
        self.wind_down(store::DELETED, false).await
    }

    /// Everything a close does, once `closed` is set. `release`: give up the ownership at the
    /// end; a delete keeps it, and ends every job. Returns the processes that could not be ended.
    async fn wind_down(&self, reason: &str, release: bool) -> Vec<u32> {
        let _finish = CloseFinish {
            session: self,
            release,
        };
        self.close_waits.close_begins();
        self.closing.cancel();
        let limits = self.close_waits.limits();
        let left_until = |end| self.close_waits.left(end);
        // stop a running turn and wait for its end event
        let turn = self.running_turn();
        if let Some((cancel, done)) = &turn {
            cancel.cancel();
            self.pauses.withdraw_all(Withdrawal::Closed);
            let _ = tokio::time::timeout(left_until(limits.turn), turn_ended(done)).await;
        }
        if self.whole_ended().await {
            self.close_waits.held_up();
            // the turn (of an `/undo`) can come to its end only now
            if let Some((_, done)) = &turn {
                let _ = tokio::time::timeout(left_until(limits.turn), turn_ended(done)).await;
            }
        }
        if turn.is_some_and(|(_, done)| !done.is_cancelled()) {
            let message = "the cancelled turn had not ended when the session closed";
            self.cut_short(message.into(), &[]);
        }
        self.pauses.withdraw_all(Withdrawal::Closed);
        // The turn may have used both, so they come after it; neither needs the other.
        let (left, ()) = tokio::join!(
            self.end_jobs(release, left_until(limits.stop)),
            self.stop_servers(left_until(limits.stop)),
        );
        let recorded = self.close_record();
        if (tokio::time::timeout(left_until(limits.record), recorded).await).is_err() {
            let message =
                "the record of the changed files was not complete when the session closed";
            self.cut_short(message.into(), &[]);
        }
        // The state is held from the last save to `session_closed`: a control that meets the
        // close is written before both, or refused and not written.
        self.close_waits.last_writes();
        let factory = self.factory();
        {
            let save = self.save.lock();
            let mut state = self.state.lock();
            state.closed_reason = Some(reason.to_string());
            state.set_meter(self.meter.to_store());
            self.write_state(&save, &state);
            #[cfg(test)]
            self.control_at("closing");
            for (message, pids) in std::mem::take(&mut *self.close_notices.lock()) {
                self.emit(
                    kind::WARNING,
                    json!({"code": "cleanup_incomplete", "message": message, "pids": pids}),
                );
            }
            self.emit(kind::SESSION_CLOSED, json!({"reason": reason}));
            factory.session_closed(&self.id);
        }
        // A closed session builds no turn: what its factory holds (a host's functions) goes now, also
        // while a reader of its log keeps the session itself, and outside every lock (the host hears
        // that they are gone).
        let closed = Arc::new(ClosedFactory(self.config()));
        let last = std::mem::replace(&mut *self.factory.lock(), closed);
        drop((factory, last));
        left
    }

    /// For a close: end the tool calls that have not returned (or, in a session that keeps its jobs,
    /// cancel and wait for them), then the jobs. Ending waits for processes, so it runs on the blocking
    /// pool, where it goes on when `within` is over. Returns the processes that could not be ended.
    async fn end_jobs(&self, release: bool, within: Duration) -> Vec<u32> {
        let (jobs, id) = (self.host.jobs.clone(), self.id.clone());
        let ends = !release || self.factory().end_jobs_on_close();
        let ending = move || {
            if !ends {
                jobs.cancel_calls(&id);
                return (jobs.now(&id), JobsEnded::default());
            }
            // The listener may be behind, and a call that is cancelled here can leave a job: the
            // start of each is in the log before its end.
            let mut now = jobs.now(&id);
            let done = jobs.end_all(&id, within.mul_f32(0.9));
            now.extend(jobs.now(&id));
            (now, done)
        };
        let ending = tokio::task::spawn_blocking(ending);
        let done = match tokio::time::timeout(within, ending).await {
            Ok(Ok((now, done))) => {
                self.catch_up_jobs(now);
                done
            }
            Ok(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Ok(Err(_)) => JobsEnded::default(),
            Err(_) if !ends => {
                let message = "the cancelled tool calls had not returned when the session closed";
                self.cut_short(message.into(), &[]);
                JobsEnded::default()
            }
            Err(_) => {
                let state = self.state.lock();
                let running = state.jobs.iter().filter(|job| job.state != "exited");
                let mut left: Vec<u32> = running
                    .filter_map(|job| u32::try_from(job.pid).ok())
                    .collect();
                drop(state);
                if !release {
                    left.extend(self.untaken_processes());
                    left.sort_unstable();
                    left.dedup();
                }
                let message = "the end of the session's jobs was still going on when it closed";
                self.cut_short(message.into(), &left);
                return left;
            }
        };
        if !ends {
            return Vec::new();
        }
        for end in done.ended {
            self.record_job_end(&end.job_id, end.exit_code, end.signal);
        }
        for message in done.warnings {
            self.cut_short(message, &[]);
        }
        let mut left = done.left;
        if !release {
            left.extend(self.untaken_processes());
            left.sort_unstable();
            left.dedup();
        }
        if !left.is_empty() {
            let message = format!("processes could not be ended: {left:?}");
            // a delete names the processes itself
            if release {
                self.cut_short(message, &left);
            } else {
                self.close_notice(message, &left);
            }
        }
        left
    }

    /// For a close: stop the MCP servers. The stops go on when `within` is over.
    async fn stop_servers(&self, within: Duration) {
        let Some(session) = self.weak.upgrade() else {
            return;
        };
        let within = within.min(mcp::STOP_DEADLINE);
        // (a turn that did not end may have the lock)
        let stopping = tokio::spawn(async move {
            let connections = std::mem::take(&mut *session.mcp.lock().await);
            mcp::stop_within(connections, within).await
        });
        // The stops keep to `within` themselves: only the lock is waited for here.
        let grace = Duration::from_millis(100);
        let message = match tokio::time::timeout(within + grace, stopping).await {
            Ok(Ok(late)) if late.is_empty() => return,
            Ok(Ok(late)) => format!(
                "these MCP servers had not stopped when the session closed: {}",
                late.join(", ")
            ),
            Ok(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Ok(Err(_)) => return,
            Err(_) => "the MCP servers had not stopped when the session closed".into(),
        };
        self.cut_short(message, &[]);
    }

    /// An ACP client follows this session from now on; `forms`: it shows questions
    /// (`elicitation/create`). The answer names it for [`Self::detach_client`].
    pub fn attach_client(&self, forms: bool) -> u64 {
        let mut clients = self.clients.lock();
        clients.last += 1;
        let id = clients.last;
        clients.here.insert(id, forms);
        id
    }

    /// That client left. When no client is left that shows forms, the open questions end as
    /// cancelled and the turn goes on. True when another client still follows the session.
    pub fn detach_client(&self, id: u64) -> bool {
        let (left, unanswerable) = {
            let mut clients = self.clients.lock();
            let forms = clients.here.remove(&id) == Some(true);
            let others = clients.here.values().any(|forms| *forms);
            (!clients.here.is_empty(), forms && !others)
        };
        if unanswerable {
            self.pauses.withdraw_questions();
        }
        left
    }

    /// The connection that opened the session leaves and would close it. True when no client is
    /// left; otherwise the last one to leave closes it ([`Self::left_to_close`]).
    pub(crate) fn close_after_clients(&self, limit: Duration) -> bool {
        let mut clients = self.clients.lock();
        let last = clients.here.is_empty();
        clients.close = (!last).then_some(limit);
        last
    }

    /// How long to wait for the close that was left to the last client, when none is left.
    pub(crate) fn left_to_close(&self) -> Option<Duration> {
        let mut clients = self.clients.lock();
        let last = clients.here.is_empty();
        clients.close.take_if(|_| last)
    }

    /// Whether the model may ask a question now: in an `interactive` session someone answers, unless
    /// ACP clients are attached and none of them shows forms.
    pub fn can_ask_questions(&self) -> bool {
        let clients = self.clients.lock();
        let shown = clients.here.is_empty() || clients.here.values().any(|forms| *forms);
        drop(clients);
        shown && self.state.lock().options.interactive
    }

    /// The running processes of the session's jobs that ish could not take over from an earlier
    /// process, and so cannot end.
    fn untaken_processes(&self) -> Vec<u32> {
        let state = self.state.lock();
        let jobs = state.jobs.iter().filter(|job| job.state == "orphaned");
        jobs.flat_map(|job| job.procs.iter())
            .filter(|(pid, start)| ish_caps::jobs::procid::may_be_alive(*pid, *start))
            .map(|(pid, _)| *pid)
            .collect()
    }

    // ----- permission gate -----

    /// The model reads a refusal as the result of `call`: its `tool_end` says why, and an event
    /// before it does when nobody was asked.
    pub(crate) fn record_refusal(&self, call: &gate::GatedCall<'_>, refusal: &gate::Refusal) {
        let id = if gate::in_subagent() {
            let mut refused = self.call_hooks.refused_children.lock();
            refused.insert(call.id.to_string(), refusal.by);
            call.id.to_string()
        } else {
            let mut calls = self.in_flight.lock();
            // A tool called outside the loop has no id: the first open call of this tool.
            let open = match calls.iter().position(|c| c.id == call.id) {
                Some(at) => calls.get_mut(at),
                None => calls
                    .iter_mut()
                    .find(|c| c.name == call.tool && c.refused.is_none()),
            };
            match open {
                Some(open) => {
                    open.refused = Some(refusal.by);
                    open.id.clone()
                }
                // a subagent's call: its events carry the call's own id
                None => call.id.to_string(),
            }
        };
        if let Some(outcome) = refusal.by.outcome() {
            self.emit(
                kind::PERMISSION_RESOLVED,
                payload(&PermissionResolved {
                    request_id: None,
                    tool_call_id: Some(id).filter(|id| !id.is_empty()),
                    outcome,
                    rule_id: refusal.rule_id.clone(),
                    hook_id: refusal.hook_id.clone(),
                }),
            );
        }
    }

    /// How long the user may take to answer a request of this session.
    pub(crate) fn answer_limit(&self) -> Option<Duration> {
        let asked = self.state.lock().options.answer_timeout_seconds;
        let longest = self.factory().longest_answer_wait();
        asked.map(Duration::from_secs_f64).map_or(longest, |asked| {
            Some(longest.map_or(asked, |longest| asked.min(longest)))
        })
    }

    // ----- jobs -----

    fn spawn_job_listener(self: &Arc<Self>, mut rx: broadcast::Receiver<JobNotice>) {
        let weak = Arc::downgrade(self);
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            // After a loss: how many notices were still there. They are taken first, since they can
            // say what the host has forgotten by now.
            let mut after_loss: Option<usize> = None;
            loop {
                if after_loss == Some(0) {
                    after_loss = None;
                    let Some(session) = weak.upgrade() else {
                        return;
                    };
                    session.recover_job_notices().await;
                }
                let notice = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    notice = rx.recv() => notice,
                };
                let Some(session) = weak.upgrade() else {
                    return;
                };
                if notice.is_ok() {
                    after_loss = after_loss.map(|left| left - 1);
                }
                match notice {
                    Ok(JobNotice::Started {
                        session_id,
                        job,
                        start_token,
                        control,
                        procs,
                    }) if session_id == session.id => {
                        session.record_job_start(job, start_token, control, procs);
                    }
                    Ok(JobNotice::Ended {
                        session_id,
                        job_id,
                        exit_code,
                        signal,
                    }) if session_id == session.id => {
                        session.record_job_end(&job_id, exit_code, signal);
                    }
                    Ok(JobNotice::Warning {
                        session_id,
                        code,
                        message,
                        pids,
                    }) if session_id == session.id => {
                        session.emit(
                            kind::WARNING,
                            json!({"code": code, "message": message, "pids": pids}),
                        );
                    }
                    Ok(JobNotice::Updated {
                        session_id,
                        job,
                        control,
                        procs,
                    }) if session_id == session.id => {
                        // Kept current so a later process finds every process of the job, not only the
                        // ones it had when it started.
                        let command = session.masked_command(&job.command);
                        let control = session.masked_control(control);
                        let changed = {
                            let mut state = session.state.lock();
                            match state
                                .jobs
                                .iter_mut()
                                .find(|j| j.job_id == job.job_id && j.state != "exited")
                            {
                                Some(record) => {
                                    record.command = command;
                                    record.control = control;
                                    record.procs = procs;
                                    if job.log_path.is_some() {
                                        record.log_path = job.log_path.clone();
                                    }
                                    true
                                }
                                None => false,
                            }
                        };
                        if changed {
                            session.save_state();
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => after_loss = Some(rx.len()),
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    /// Checking a recorded job asks the system about its processes (and may wait for one), so it
    /// runs on the blocking pool.
    async fn adopt_jobs(&self) {
        let folders = self.state.lock().all_folders();
        self.host.jobs.opened(&self.id, &folders);
        let recorded = self.state.lock().jobs.clone();
        if recorded.is_empty() {
            return;
        }
        let (jobs, id, asked) = (self.host.jobs.clone(), self.id.clone(), recorded.clone());
        let mut checked = match tokio::task::spawn_blocking(move || jobs.adopt(&id, &asked)).await {
            Ok(checked) => checked,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => return,
        };
        for job in &mut checked {
            job.command = self.masked_command(&job.command);
        }
        let take = |state: &mut SessionState| {
            let mut ended = Vec::new();
            for after in &checked {
                let known = state.jobs.iter_mut().find(|j| j.job_id == after.job_id);
                // one ended meanwhile stays as it is recorded
                let Some(job) = known.filter(|job| job.state != "exited") else {
                    continue;
                };
                if after.state == "exited" {
                    let how = json!({"job_id": after.job_id, "exit_code": after.exit_code,
                                     "signal": after.signal});
                    ended.push((kind::BACKGROUND_JOB_ENDED.to_string(), how));
                }
                job.clone_from(after);
            }
            ended
        };
        let stored = self.commit::<_, UiError>(|state, events| {
            events.extend(take(state));
            Ok(())
        });
        if stored.is_err() {
            // a session that writes nothing (a delete opened it) goes by what was found all the same
            take(&mut self.state.lock());
        }
    }

    // ----- interrupted load -----

    /// A session whose process ended mid-turn: end the turn, its in-flight calls and its open
    /// requests as `interrupted`, appended as ordinary events (in that order).
    fn apply_interrupted_rules(&self, turn: OpenTurn) {
        let OpenTurn {
            turn_id,
            pending,
            calls,
        } = turn;
        for request in &pending {
            let Some((kind, resolved)) = PauseRequest::interrupted(request) else {
                continue;
            };
            let id = request.payload_str("request_id");
            // (what a subagent asked says so)
            if let Some(parent) = request.parent_tool_call_id.clone() {
                self.emit_with(kind, resolved, Some(parent), None);
                continue;
            }
            let _ = self.commit::<_, UiError>(|state, events| {
                if let Some(plan) = &mut state.plan {
                    if Some(plan.request_id.as_str()) == id {
                        plan::decided(plan, &Settled::Closed);
                    }
                }
                events.push((kind.to_string(), resolved));
                Ok(())
            });
        }
        for call in calls {
            self.emit_with(
                kind::TOOL_END,
                json!({"id": call.payload_str("id"), "name": call.payload_str("name"),
                       "status": "interrupted",
                       "kind": call.payload.get("kind").cloned().unwrap_or(json!("other")),
                       "locations": call.payload.get("locations").cloned().unwrap_or(json!([])),
                       "result": interrupted_call()}),
                call.parent_tool_call_id.clone(),
                None,
            );
        }
        self.meter.interrupted();
        let end = json!({"turn_id": turn_id, "stop_reason": "interrupted",
                         "message": "the session's process ended during this turn"});
        let _ = self.commit::<_, UiError>(|_, events| {
            events.push((kind::TURN_END.to_string(), end));
            Ok(())
        });
    }

    // ----- MCP -----

    async fn start_mcp_servers(&self) {
        let (specs, cwd, from_client) = {
            let state = self.state.lock();
            (
                state.mcp_servers.clone(),
                state.cwd.clone(),
                state.client_set.mcp_servers,
            )
        };
        // They are programs of this machine: they start in no folder that commands of a sandbox apart can change.
        let cwd = match self.factory().files() {
            SessionFiles::Machine => cwd,
            _ => self.folder_apart(),
        };
        // servers a client named connect only where the server's rule lets its clients connect
        let guard = from_client.then(|| self.mcp_guard.lock().clone()).flatten();
        // All at once, on a task of its own: one server that does not answer holds up no other,
        // and a close need not wait for any.
        let mut starting = tokio::spawn({
            let (specs, cwd) = (specs.clone(), cwd.clone());
            async move {
                let start = |spec| mcp::ServerStart::new(spec, cwd.as_deref());
                let servers: Vec<_> = specs.into_iter().map(start).collect();
                mcp::start_all(&servers, !from_client, guard.as_ref()).await
            }
        });
        let give_up = self.starts.lock().clone();
        // A close that begins gives up the start: a server that comes up anyway is stopped.
        let outcomes = tokio::select! {
            outcomes = &mut starting => outcomes.unwrap_or_else(|error| {
                specs.iter().map(|_| Err(error.to_string())).collect()
            }),
            () = give_up.cancelled() => {
                self.start_given_up.store(true, Ordering::SeqCst);
                tokio::spawn(async move {
                    if let Ok(outcomes) = starting.await {
                        mcp::stop_all(outcomes.into_iter().filter_map(Result::ok).collect()).await;
                    }
                });
                Vec::new()
            }
        };
        let mut started = Vec::new();
        // in the listed order
        for (spec, outcome) in specs.iter().zip(outcomes) {
            started.extend(self.told_of_start(&spec.name, outcome));
        }
        let old = {
            let mut connections = self.mcp.lock().await;
            // A close that began while the servers were starting has taken the connections it
            // stops: these came too late for it and are stopped here, not kept by a closed session.
            if self.is_closed() {
                started
            } else {
                // those of the settings files stay
                let (file, old) = std::mem::take(&mut *connections)
                    .into_iter()
                    .partition(|connection| connection.file.is_some());
                *connections = started;
                connections.extend::<Vec<_>>(file);
                old
            }
        };
        mcp::stop_all(old).await;
    }

    /// Says how the start of a server went; the connection, when it did.
    fn told_of_start(
        &self,
        server: &str,
        outcome: Result<mcp::McpConnection, String>,
    ) -> Option<mcp::McpConnection> {
        match outcome {
            Ok(connection) => {
                connection.keep_results_in(self.mcp_outputs.clone());
                for (tool, message) in &connection.rejected {
                    self.emit(
                        kind::ERROR,
                        json!({"code": "mcp_tool_rejected", "server": server, "tool": tool, "message": message}),
                    );
                }
                Some(connection)
            }
            Err(message) => {
                self.emit(
                    kind::ERROR,
                    json!({"code": "mcp_server_failed", "server": server, "message": message}),
                );
                None
            }
        }
    }

    async fn replace_mcp_servers(
        &self,
        servers: Vec<McpServerSpec>,
        origin: Option<&ClientOrigin>,
    ) {
        {
            let mut state = self.state.lock();
            state.client_set.mcp_servers = origin.is_some() && !servers.is_empty();
            self.redactor.learn(servers.iter().flat_map(mcp::secrets));
            state.mcp_servers = servers;
        }
        self.hide_new_secrets();
        *self.mcp_guard.lock() = origin.and_then(|origin| origin.mcp_guard.clone());
        self.save_state();
        self.start_mcp_servers().await;
    }
}

/// Reads a session's log: stored events after a sequence, then live ones, with no gap or repeat
/// at the boundary (the store is the one source; the sequence announcement only wakes the reader).
pub struct EventCursor {
    session: Arc<Session>,
    after: u64,
    buffer: std::collections::VecDeque<CoreEvent>,
    rx: watch::Receiver<u64>,
    stop_after: Option<&'static str>,
    finished: bool,
}

impl EventCursor {
    fn new(session: Arc<Session>, after: u64, stop_after: Option<&'static str>) -> Self {
        session.cursors.fetch_add(1, Ordering::SeqCst);
        let rx = session.seq_tx.subscribe();
        Self {
            session,
            after,
            buffer: Default::default(),
            rx,
            stop_after,
            finished: false,
        }
    }

    /// The next event, waiting for one; `None` once the session closed and was drained, or (for a
    /// turn cursor) after the turn's `turn_end`.
    /// A failure to read the session's stored events is one last `error` event (code and message
    /// as the store errors of the session API), after which the cursor ends.
    pub async fn next(&mut self) -> Option<CoreEvent> {
        loop {
            if let Some(event) = self.buffer.pop_front() {
                self.after = event.sequence;
                if Some(event.kind.as_str()) == self.stop_after {
                    self.finished = true;
                    self.buffer.clear();
                }
                return Some(event);
            }
            if self.finished {
                return None;
            }
            // mark the announcement seen before reading, so an append after the read wakes us
            self.rx.borrow_and_update();
            // Looked at before the read: once the close has finished (or the store refused an
            // event) nothing more is appended, so what the read below returns is the rest of the
            // log, and an empty read is its end, whatever the store holds.
            let ended = self.session.shutdown.is_cancelled();
            let failure = self.session.log_failure();
            let rows = match self.session.host.store.events_after(
                &self.session.id,
                self.after,
                STORED_PAGE,
            ) {
                Ok(rows) => rows,
                // the reader sees the failure and its cursor ends; it is not a stored event
                Err(error) => {
                    self.finished = true;
                    return Some(self.failure_event(ui_store_error(error)));
                }
            };
            let mut rows = rows;
            if ended || failure.is_some() {
                // the log of this open ends with its close: what follows is a later open's
                let last = self.session.last_sequence();
                rows.retain(|event| event.sequence <= last);
            }
            if !rows.is_empty() {
                self.buffer.extend(rows);
                continue;
            }
            if let Some(message) = failure {
                // the reader is told why the log stops short; it is not a stored event
                self.finished = true;
                return Some(self.failure_event(ui_store_error_text(message)));
            }
            // The log ends once the close has finished (after `session_closed`), not when it
            // starts: the events of the close itself come first.
            if ended {
                self.finished = true;
                return None;
            }
            tokio::select! {
                changed = self.rx.changed() => if changed.is_err() {
                    return None;
                },
                () = self.session.shutdown.cancelled() => {}
            }
        }
    }

    /// The `error` event a reader gets when the store cannot be read, or refused an event of the
    /// session: not stored, with an empty `event_id` and the sequence of the last event delivered
    /// (a resume starts after it).
    fn failure_event(&self, error: UiError) -> CoreEvent {
        CoreEvent {
            event_id: String::new(),
            session_id: self.session.id.clone(),
            sequence: self.after,
            kind: kind::ERROR.to_string(),
            payload: json!({"code": error.code.as_str(), "message": error.message}),
            time_ms: SessionStore::now_ms(),
            parent_tool_call_id: None,
            child_sequence: None,
        }
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// The sequence of the last event this cursor answered (where it starts, before the first).
    pub fn position(&self) -> u64 {
        self.after
    }

    /// Drain this cursor as a `futures::Stream`.
    pub fn into_stream(self) -> impl futures::Stream<Item = CoreEvent> {
        futures::stream::unfold(self, |mut cursor| async move {
            cursor.next().await.map(|event| (event, cursor))
        })
    }
}

impl Drop for EventCursor {
    fn drop(&mut self) {
        self.session.cursors.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A session's stored events, read from the store a page at a time ([`SessionHost::stored_reader`]).
pub struct StoredEvents {
    store: Arc<SessionStore>,
    id: String,
    after: u64,
    buffer: std::collections::VecDeque<CoreEvent>,
    finished: bool,
}

impl StoredEvents {
    /// The next stored event; `None` after the last one. A failure to read the store is one last
    /// `error` event (not stored, as [`EventCursor::next`] reports it), after which the reader ends.
    pub fn next_event(&mut self) -> Option<CoreEvent> {
        if let Some(event) = self.buffer.pop_front() {
            self.after = event.sequence;
            return Some(event);
        }
        if self.finished {
            return None;
        }
        match self.store.events_after(&self.id, self.after, STORED_PAGE) {
            Ok(rows) if rows.is_empty() => {
                self.finished = true;
                None
            }
            Ok(rows) => {
                self.buffer.extend(rows);
                self.next_event()
            }
            Err(error) => {
                self.finished = true;
                let error = ui_store_error(error);
                Some(CoreEvent {
                    event_id: String::new(),
                    session_id: self.id.clone(),
                    sequence: self.after,
                    kind: kind::ERROR.to_string(),
                    payload: json!({"code": error.code.as_str(), "message": error.message}),
                    time_ms: SessionStore::now_ms(),
                    parent_tool_call_id: None,
                    child_sequence: None,
                })
            }
        }
    }
}

/// A running turn: its events, then its outcome.
pub struct TurnHandle {
    cursor: EventCursor,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl TurnHandle {
    pub async fn next(&mut self) -> Option<CoreEvent> {
        self.cursor.next().await
    }

    /// Wait for the turn to finish; its `turn_end` event.
    pub async fn finish(mut self) -> Option<CoreEvent> {
        let mut last = None;
        while let Some(event) = self.cursor.next().await {
            if event.kind == kind::TURN_END {
                last = Some(event);
            }
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        last
    }

    pub fn into_cursor(self) -> EventCursor {
        self.cursor
    }
}

/// The mode of a session in `state`.
fn mode_of(state: &SessionState) -> Mode {
    Mode::parse(&state.mode).unwrap_or(Mode::Auto)
}

/// The efforts `model` takes; `None`: not known.
fn efforts_of(
    factory: &dyn SessionFactory,
    context: &SessionContext,
    model: &str,
) -> Option<Vec<&'static str>> {
    let (api, model) = factory.called_model(context, model)?;
    ish_models::effort::offered(&api, &model)
}

/// Whether `value` of the option `key`, stored or of a settings file, can be the option's: for `model`, whether it
/// names one.
pub(super) fn model_reads(factory: &dyn SessionFactory, key: &str, value: &Value) -> bool {
    let model = value
        .as_str()
        .filter(|model| key == "model" && !model.is_empty());
    model.is_none_or(|model| !model.trim().is_empty() && factory.check_model(model).is_ok())
}

/// Whether the model of `state` takes the effort `value`; also where the model's efforts are not known.
fn takes_effort(
    factory: &dyn SessionFactory,
    context: &SessionContext,
    state: &SessionState,
    value: &Value,
) -> bool {
    let options = factory.config_options(context);
    let model = options.iter().find(|option| option.key == "model");
    let model = state.config.get("model").or(model.map(|o| &o.value));
    let model = model.and_then(Value::as_str).unwrap_or_default();
    let Some(taken) = efforts_of(factory, context, model) else {
        return true;
    };
    // `off` and `minimal` are other names of two that are offered
    value.as_str().is_some_and(|value| {
        let value = match value {
            "off" => "none",
            "minimal" => "low",
            value => value,
        };
        taken.contains(&value)
    })
}

/// For a model or an effort that was just put in `state`: resets an effort the model does not take, to that of the settings files (`of_files`), else of the
/// definition, else `default`, the first the model takes. It is no choice of the client any more.
fn fit_effort(
    factory: &dyn SessionFactory,
    context: &SessionContext,
    state: &mut SessionState,
    of_files: Option<&str>,
) {
    let options = factory.config_options(context);
    let Some(effort) = options.iter().find(|option| option.key == "effort") else {
        return;
    };
    let current = state.config.get("effort").unwrap_or(&effort.value);
    if takes_effort(factory, context, state, current) {
        return;
    }
    let takes = |value: &Value| takes_effort(factory, context, state, value);
    let of_files = of_files.map(|value| json!(value));
    let wanted = [of_files, Some(effort.value.clone()), Some(json!("default"))];
    let wanted = wanted
        .into_iter()
        .flatten()
        .find(|value| takes(value) && effort.validate(value).is_ok());
    if let Some(wanted) = wanted {
        state.config.insert("effort".into(), wanted);
        state.config_set.remove("effort");
    }
}

/// The options of a session in `state` with their values. `effort` offers what the model of the next turn takes, and the
/// value it has, which may be from before another model was chosen.
fn options_of(
    factory: &dyn SessionFactory,
    context: &SessionContext,
    state: &SessionState,
) -> Vec<ConfigOption> {
    let mut options = factory.config_options(context);
    for option in &mut options {
        if let Some(value) = state.config.get(&option.key) {
            option.value = value.clone();
        }
    }
    let model = options.iter().find(|option| option.key == "model");
    let model = model.and_then(|option| option.value.as_str());
    let offered = efforts_of(factory, context, model.unwrap_or_default());
    let effort = options.iter_mut().find(|option| option.key == "effort");
    if let (Some(offered), Some(option)) = (offered, effort) {
        let current = option.value.clone();
        option.allowed_values.retain(|value| {
            *value == current || value.as_str().is_some_and(|value| offered.contains(&value))
        });
    }
    let files = factory.files();
    options
        .iter_mut()
        .for_each(|option| files.fix_option(option));
    options
}

type BuildFn = Arc<dyn Fn(&TurnBuild<'_>) -> Result<TurnAgent, UiError> + Send + Sync>;

/// The factory of a closed session: only its option ids are still asked for.
struct ClosedFactory(Vec<ConfigOption>);

impl SessionFactory for ClosedFactory {
    fn config_options(&self, _context: &SessionContext) -> Vec<ConfigOption> {
        self.0.clone()
    }
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        Err(UiError::invalid_request("the session is closed"))
    }
}

/// A [`SessionFactory`] from a closure: how a host that already holds an agent definition (the
/// SDKs' `Agent`, `ish code`) plugs into the session runtime.
pub struct FnSessionFactory {
    /// Beside `sandbox`, which every session has.
    pub options: Vec<ConfigOption>,
    /// See [`SessionFactory::fixed_model`].
    pub fixed_model: Option<String>,
    pub build: BuildFn,
    /// See [`SessionFactory::workspace`].
    pub workspace: Arc<dyn commands::WorkspaceCommands>,
    pub auth_env_names: Vec<String>,
    pub info: (String, String),
    pub end_jobs_on_close: bool,
    /// See [`SessionFactory::functions`].
    pub functions: Option<String>,
    /// See [`SessionFactory::default_settings`].
    pub settings: SessionSettings,
    /// See [`SessionFactory::command_places`].
    pub places: CommandPlaces,
    /// See [`SessionFactory::tools_root`], for a session without a `cwd`.
    pub tools_root: Option<Result<PathBuf, String>>,
    /// See [`SessionFactory::secret_env_names`].
    pub secret_env_names: Vec<String>,
    /// See [`SessionFactory::secrets`].
    pub secrets: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// The folder a session that asks for this one keeps, or why it is refused.
    pub folder: Option<FolderFn>,
    /// See [`SessionFactory::files`].
    pub files: SessionFiles,
    /// The agent's name, for [`SessionFactory::rules_owner`]; else the one of `info`.
    pub rules_owner: Option<String>,
    /// The API and the name a turn calls with the `model` option's value, or why it names no model:
    /// [`SessionFactory::called_model`] and [`SessionFactory::check_model`].
    pub model_reader: Option<ModelReader>,
}

/// Where the files are that a session's tools change, for the change a finished call shows.
#[derive(Clone, Debug, Default)]
pub enum SessionFiles {
    /// On this machine, under the names the calls use.
    #[default]
    Machine,
    /// In a sandbox apart from it, which knows what its tools changed.
    Sandbox(ish_caps::backend::SeparateSandbox),
    /// In more than one place: a name alone does not say which file is meant, and none is looked for. With the sandboxes,
    /// the agent's own first, when none of the places is a folder of this machine; else with none.
    Several(Vec<ish_caps::backend::SeparateSandbox>),
}

impl SessionFiles {
    /// Whether `path` is an absolute path where the files are: inside a sandbox paths are POSIX paths, whatever this
    /// machine is.
    pub(crate) fn is_absolute(&self, path: &str) -> bool {
        match self {
            SessionFiles::Machine => std::path::Path::new(path).is_absolute(),
            SessionFiles::Sandbox(sandbox) if sandbox.mounts_workspace() => {
                std::path::Path::new(path).is_absolute()
            }
            SessionFiles::Sandbox(_) => path.starts_with('/'),
            SessionFiles::Several(_) => {
                path.starts_with('/') || std::path::Path::new(path).is_absolute()
            }
        }
    }
}

pub type ModelReader = Arc<dyn Fn(&str) -> Result<(String, String), String> + Send + Sync>;

pub type FolderFn = Arc<dyn Fn(&str) -> Result<String, UiError> + Send + Sync>;

impl FnSessionFactory {
    pub fn new(
        build: impl Fn(&TurnBuild<'_>) -> Result<TurnAgent, UiError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            options: Vec::new(),
            fixed_model: None,
            build: Arc::new(build),
            workspace: Arc::new(commands::NoWorkspace),
            auth_env_names: Vec::new(),
            info: ("ish".to_string(), env!("CARGO_PKG_VERSION").to_string()),
            end_jobs_on_close: true,
            functions: None,
            settings: SessionSettings::default(),
            places: CommandPlaces::default(),
            tools_root: None,
            secret_env_names: Vec::new(),
            secrets: Arc::new(Vec::new),
            folder: None,
            files: SessionFiles::Machine,
            rules_owner: None,
            model_reader: None,
        }
    }
}

impl SessionFactory for FnSessionFactory {
    fn fixed_model(&self) -> Option<&str> {
        self.fixed_model.as_deref()
    }
    fn check_model(&self, model: &str) -> Result<(), String> {
        match &self.model_reader {
            Some(read) => read(model).map(drop),
            None => Ok(()),
        }
    }
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        let sandbox = sandbox_option(context.sandbox.unwrap_or(self.places.sandbox));
        self.options.iter().cloned().chain([sandbox]).collect()
    }
    fn admit(
        &self,
        _agent: Option<&Value>,
        cwd: Option<&str>,
        _mcp_servers: &[McpServerSpec],
    ) -> Result<Option<String>, UiError> {
        cwd.map(|cwd| match &self.folder {
            Some(folder) => folder(cwd),
            None => Ok(cwd.to_string()),
        })
        .transpose()
    }
    fn admit_folder(&self, path: &str) -> Result<(), UiError> {
        match &self.folder {
            Some(folder) if !matches!(self.files, SessionFiles::Machine) => folder(path).map(drop),
            _ => Ok(()),
        }
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        (self.build)(build)
    }
    fn called_model(&self, _context: &SessionContext, model: &str) -> Option<(String, String)> {
        self.model_reader.as_ref()?(model).ok()
    }
    fn workspace(&self, _context: &SessionContext) -> Arc<dyn commands::WorkspaceCommands> {
        self.workspace.clone()
    }
    fn auth_env_names(&self) -> Vec<String> {
        self.auth_env_names.clone()
    }
    fn agent_info(&self) -> (String, String) {
        self.info.clone()
    }
    fn rules_owner(&self) -> String {
        self.rules_owner
            .clone()
            .unwrap_or_else(|| self.info.0.clone())
    }
    fn end_jobs_on_close(&self) -> bool {
        self.end_jobs_on_close
    }
    fn functions(&self) -> Option<String> {
        self.functions.clone()
    }
    fn files(&self) -> SessionFiles {
        self.files.clone()
    }
    fn default_settings(&self) -> SessionSettings {
        self.settings.clone()
    }
    fn command_places(&self, _context: &SessionContext) -> CommandPlaces {
        self.places.clone()
    }
    fn tools_root(&self, cwd: Option<&str>) -> Result<Option<PathBuf>, String> {
        // A session that names a `cwd` has its tools work there; else they work where the agent put them.
        match (cwd, &self.tools_root) {
            (None, Some(root)) => root.clone().map(Some),
            (cwd, _) => Ok(cwd.map(PathBuf::from)),
        }
    }
    fn secret_env_names(&self) -> Vec<String> {
        self.secret_env_names.clone()
    }
    fn secrets(&self) -> Vec<String> {
        (self.secrets)()
    }
}

#[cfg(test)]
mod archives_tests;
#[cfg(test)]
mod change_event_tests;
#[cfg(test)]
mod delete_tests;
#[cfg(test)]
pub(crate) mod integrity_tests;
#[cfg(test)]
pub(crate) mod lifecycle_tests;
#[cfg(test)]
mod load_tests;
#[cfg(test)]
mod pause_tests;
#[cfg(all(test, unix))]
mod permission_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod refused_tests;
#[cfg(test)]
mod sandbox_tests;
#[cfg(test)]
mod shared_history_tests;
#[cfg(test)]
mod store_wait_tests;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod turn_order_tests;
#[cfg(test)]
mod two_sessions_tests;
#[cfg(all(test, unix))]
mod wire_tests;

/// Tests only: holds a session's first save between taking its state and writing it, until another save of that
/// session has been written (or a second has passed), so a test can tell which of two saves lands last.
#[cfg(test)]
pub(crate) mod save_gate {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct Gate {
        session: Option<String>,
        holding: bool,
        /// Stays set once the save was held, also after it went on.
        held: bool,
        later_written: bool,
    }

    static GATE: Mutex<Gate> = Mutex::new(Gate {
        session: None,
        holding: false,
        held: false,
        later_written: false,
    });
    static WAKE: Condvar = Condvar::new();

    /// One test at a time uses the gate: the returned guard is held until the test ends.
    static USER: Mutex<()> = Mutex::new(());

    /// Holds the next save of `session`, for as long as the returned guard lives (other tests wait for it).
    pub(crate) fn hold_next_save(session: &str) -> std::sync::MutexGuard<'static, ()> {
        let user = USER.lock().unwrap_or_else(|e| e.into_inner());
        *GATE.lock().unwrap() = Gate {
            session: Some(session.to_string()),
            ..Gate::default()
        };
        user
    }

    /// Returns once the save is held; fails the test when no save comes.
    pub(crate) fn wait_until_held() {
        let (gate, _) = WAKE
            .wait_timeout_while(GATE.lock().unwrap(), Duration::from_secs(30), |g| !g.held)
            .unwrap();
        let held = gate.held;
        drop(gate);
        assert!(held, "the save this test holds never reached the store");
    }

    /// Returns whether this save is the held one (after holding it).
    pub(super) fn before_write(session: &str) -> bool {
        let mut gate = GATE.lock().unwrap();
        if gate.session.as_deref() != Some(session) || gate.holding || gate.later_written {
            return false;
        }
        gate.holding = true;
        gate.held = true;
        WAKE.notify_all();
        let (mut gate, _) = WAKE
            .wait_timeout_while(gate, Duration::from_secs(1), |g| !g.later_written)
            .unwrap();
        gate.session = None;
        gate.holding = false;
        true
    }

    pub(super) fn after_write(session: &str, held: bool) {
        let mut gate = GATE.lock().unwrap();
        if !held && gate.holding && gate.session.as_deref() == Some(session) {
            gate.later_written = true;
            WAKE.notify_all();
        }
    }
}

#[cfg(test)]
mod turn_end_tests {
    use super::*;
    use crate::session::tests::{host_with, text, ScriptModel, TestFactory};

    /// A turn that ends between a close looking at it and the close starting to wait is seen as
    /// ended: the close does not sit out its whole wait.
    #[tokio::test]
    async fn a_turn_that_ended_before_the_wait_began_is_not_waited_for() {
        let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host.start_session(Default::default()).await.unwrap();
        let turn = session.prompt(text("go")).await.unwrap();
        let (_, done) = session.running_turn().expect("a turn is running");
        turn.finish().await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), turn_ended(&done))
            .await
            .expect("the ended turn is seen");
    }
}

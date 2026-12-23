//! The wired session runtime (0.2.1, F): several concurrent sessions per process, each with a
//! durable event log, controls that act on a running turn, modes, per-session "always" decisions,
//! config options, background jobs and session-scoped MCP servers.
//!
//! Every adapter (ACP, the HTTP/SSE servers, the SDK streaming API) is a thin layer over
//! [`SessionHost`] and [`Session`].

mod delegate;
pub mod gate;
pub mod jobs;
pub mod mcp;
#[cfg(test)]
pub(crate) mod process_jobs;
pub mod store;
pub mod supervised_jobs;
mod turn;

pub use jobs::{JobEnd, JobHost, JobNotice, NoJobs};
#[cfg(test)]
pub(crate) use process_jobs::ProcessJobs;
pub use store::{default_store_path, JobRecord, SessionState, SessionStore, SessionSummary};
pub use supervised_jobs::SupervisedJobs;
pub use turn::{current_scope, forward_child_event, SessionScope};

use crate::models::ModelBackend;
use crate::RunnerConfig;
use async_trait::async_trait;
use ish_data_plane::events::{
    history_view, kind, permission_options, ConfigOption, ContentPart, CoreEvent, JobInfo,
    McpServerSpec, Mode, SessionOptions, UiError, UiErrorCode,
};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

/// What a session needs to build for one turn.
pub struct TurnAgent {
    pub model: Arc<dyn ModelBackend>,
    /// The agent's own tools (sandbox, host tools); the session adds its MCP tools and wraps all.
    pub tools: Vec<Arc<dyn ToolBackend>>,
    pub config: RunnerConfig,
    pub system_prompt: Option<String>,
}

/// The session's current settings, handed to the factory for each turn.
pub struct TurnBuild<'a> {
    pub session_id: &'a str,
    pub mode: Mode,
    pub config: &'a BTreeMap<String, Value>,
    pub cwd: Option<&'a str>,
    /// `SessionOptions.agent` (ish-server sessions).
    pub agent: Option<&'a Value>,
    /// The ACP client's `fs` / `terminal` delegation, when the client advertised it.
    pub client: Option<Arc<dyn ClientBackend>>,
}

/// Builds the agent for each turn from the session's settings (model id, effort, mode, ...). The
/// config options, defaults and allowed values come from the factory; an option set on the session
/// reaches the next turn here.
pub trait SessionFactory: Send + Sync {
    fn config_options(&self) -> Vec<ConfigOption> {
        Vec::new()
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError>;
    /// `available_commands` for a new or loaded session.
    fn available_commands(&self) -> Vec<Value> {
        Vec::new()
    }
    /// The credential environment variables the provider reads (ACP `authMethods`).
    fn auth_env_names(&self) -> Vec<String> {
        Vec::new()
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
    /// Whether closing a session ends its background jobs (false in an isolated sandbox).
    fn end_jobs_on_close(&self) -> bool {
        true
    }
    /// Called once session `id` was deleted (closed, its log and state being removed): the place
    /// to remove what the factory kept for it, such as its stored tool-output folder.
    fn session_deleted(&self, _id: &str) {}
    /// A server's policy on what a client may ask for, checked on the parsed options before a
    /// session is created or loaded (whatever route or spelling reached it): its `agent` options
    /// and the MCP servers it will start. Default: everything is accepted.
    fn admit(&self, _agent: Option<&Value>, _mcp_servers: &[McpServerSpec]) -> Result<(), UiError> {
        Ok(())
    }
}

/// The ACP client's file and terminal capabilities, used when it advertised them in `initialize`.
#[async_trait]
pub trait ClientBackend: Send + Sync {
    fn has_fs(&self) -> bool;
    fn has_terminal(&self) -> bool;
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
    /// Run a command in the client's terminal; returns its output and exit code.
    async fn run_command(
        &self,
        session_id: &str,
        command: &str,
        cwd: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<(String, Option<i64>), String>;
}

pub struct SessionHostConfig {
    pub store: Arc<SessionStore>,
    pub factory: Arc<dyn SessionFactory>,
    pub jobs: Arc<dyn JobHost>,
}

pub(crate) struct HostInner {
    store: Arc<SessionStore>,
    factory: Arc<dyn SessionFactory>,
    jobs: Arc<dyn JobHost>,
    live: Mutex<HashMap<String, Arc<Session>>>,
    /// One async lock per session id being loaded or deleted, with the number of callers that hold
    /// or wait for it; an entry exists exactly while that number is above zero.
    load_locks: Mutex<HashMap<String, LoadLock>>,
}

struct LoadLock {
    mutex: Arc<tokio::sync::Mutex<()>>,
    users: usize,
}

/// Many sessions, one store.
#[derive(Clone)]
pub struct SessionHost {
    inner: Arc<HostInner>,
}

/// One caller's claim on the load lock of a session id, taken before it waits for the lock and
/// given back after it has released it (or stopped waiting). The map entry goes with the last claim,
/// so everyone who uses the lock of an id at the same time uses the same mutex.
struct LoadClaim {
    host: Arc<HostInner>,
    id: String,
}

impl Drop for LoadClaim {
    fn drop(&mut self) {
        let mut locks = self.host.load_locks.lock();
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

impl HostInner {
    /// Serialize loads and deletes of one session id; other ids are not held up.
    async fn lock_session(self: &Arc<Self>, id: &str) -> LoadGuard {
        // The claim is made with the count, before any await: a caller cancelled while waiting
        // gives it back too.
        let (mutex, claim) = {
            let mut locks = self.load_locks.lock();
            let entry = locks.entry(id.to_string()).or_insert_with(|| LoadLock {
                mutex: Arc::new(tokio::sync::Mutex::new(())),
                users: 0,
            });
            entry.users += 1;
            let claim = LoadClaim {
                host: self.clone(),
                id: id.to_string(),
            };
            (entry.mutex.clone(), claim)
        };
        let guard = mutex.lock_owned().await;
        LoadGuard {
            guard: Some(guard),
            _claim: claim,
        }
    }
}

/// A loaded session and where its log ends.
pub struct LoadedSession {
    pub session: Arc<Session>,
    pub last_sequence: u64,
}

fn ui_store_error(error: store::StoreError) -> UiError {
    UiError::new(
        UiErrorCode::InvalidRequest,
        format!("session store: {error}"),
    )
}

impl SessionHost {
    pub fn new(config: SessionHostConfig) -> Self {
        Self {
            inner: Arc::new(HostInner {
                store: config.store,
                factory: config.factory,
                jobs: config.jobs,
                live: Mutex::new(HashMap::new()),
                load_locks: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn store(&self) -> &Arc<SessionStore> {
        &self.inner.store
    }

    pub fn factory(&self) -> &Arc<dyn SessionFactory> {
        &self.inner.factory
    }

    pub fn jobs(&self) -> &Arc<dyn JobHost> {
        &self.inner.jobs
    }

    /// Start a new session. MCP servers in the options are started and scoped to it.
    pub async fn start_session(&self, options: SessionOptions) -> Result<Arc<Session>, UiError> {
        let mode = match options.mode.as_deref() {
            None => Mode::Auto,
            Some(text) => Mode::parse(text).ok_or_else(|| {
                UiError::new(
                    UiErrorCode::InvalidOptionValue,
                    format!("unknown mode '{text}'"),
                )
            })?,
        };
        for server in &options.mcp_servers {
            server.validate()?;
        }
        self.inner
            .factory
            .admit(options.agent.as_ref(), &options.mcp_servers)?;
        let mut state = SessionState {
            mode: mode.as_str().into(),
            cwd: options.cwd.clone(),
            agent: options.agent.clone(),
            mcp_servers: options.mcp_servers.clone(),
            ..SessionState::default()
        };
        for option in self.inner.factory.config_options() {
            state
                .config
                .insert(option.key.clone(), option.value.clone());
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.inner
            .store
            .create_session(&id, &state)
            .map_err(ui_store_error)?;
        let session = Session::new(self.inner.clone(), id.clone(), state, 0);
        self.inner.live.lock().insert(id, session.clone());
        session.spawn_job_listener();
        session.start_mcp_servers().await;
        Ok(session)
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
    /// live is returned as it is.
    pub async fn load_session(
        &self,
        id: &str,
        mcp_servers: Option<Vec<McpServerSpec>>,
    ) -> Result<LoadedSession, UiError> {
        if let Some(servers) = &mcp_servers {
            for server in servers {
                server.validate()?;
            }
            self.inner.factory.admit(None, servers)?;
        }
        let _load_guard = self.inner.lock_session(id).await;
        self.load_session_locked(id, mcp_servers).await
    }

    /// `load_session` for a caller that already holds the load lock of `id`.
    async fn load_session_locked(
        &self,
        id: &str,
        mcp_servers: Option<Vec<McpServerSpec>>,
    ) -> Result<LoadedSession, UiError> {
        let live = self.inner.live.lock().get(id).cloned();
        if let Some(session) = live {
            if !session.is_closed() {
                if let Some(servers) = mcp_servers {
                    session.replace_mcp_servers(servers).await;
                }
                let last = session.last_sequence();
                return Ok(LoadedSession {
                    session,
                    last_sequence: last,
                });
            }
        }
        let state = self
            .inner
            .store
            .load_state(id)
            .map_err(ui_store_error)?
            .ok_or_else(|| UiError::session_not_found(id))?;
        // a stored session is checked again: its saved servers and agent options may predate the
        // server's current policy
        self.inner.factory.admit(
            state.agent.as_ref(),
            mcp_servers.as_deref().unwrap_or(&state.mcp_servers),
        )?;
        let last = self.inner.store.last_sequence(id).map_err(ui_store_error)?;
        let mut state = state;
        state.closed_reason = None;
        let session = Session::new(self.inner.clone(), id.to_string(), state, last);
        self.inner
            .live
            .lock()
            .insert(id.to_string(), session.clone());
        session.apply_interrupted_rules();
        session.adopt_jobs();
        session.spawn_job_listener();
        if let Some(servers) = mcp_servers {
            session.state.lock().mcp_servers = servers;
            session.save_state();
        }
        session.start_mcp_servers().await;
        let last_sequence = session.last_sequence();
        Ok(LoadedSession {
            session,
            last_sequence,
        })
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, UiError> {
        self.inner.store.list().map_err(ui_store_error)
    }

    pub fn summary(&self, id: &str) -> Result<SessionSummary, UiError> {
        self.inner
            .store
            .summary(id)
            .map_err(ui_store_error)?
            .ok_or_else(|| UiError::session_not_found(id))
    }

    /// The stored events of any session (live or not), `after` a sequence.
    pub fn stored_events(&self, id: &str, after: u64) -> Result<Vec<CoreEvent>, UiError> {
        if !self.inner.store.exists(id).map_err(ui_store_error)? {
            return Err(UiError::session_not_found(id));
        }
        self.inner
            .store
            .events_after(id, after, usize::MAX >> 1)
            .map_err(ui_store_error)
    }

    /// A stored session's history view (superseded chunks dropped).
    pub fn stored_history(&self, id: &str) -> Result<Vec<CoreEvent>, UiError> {
        Ok(history_view(&self.stored_events(id, 0)?))
    }

    pub fn fork_session(&self, id: &str) -> Result<String, UiError> {
        let new_id = uuid::Uuid::new_v4().to_string();
        if self.inner.store.fork(id, &new_id).map_err(ui_store_error)? {
            Ok(new_id)
        } else {
            Err(UiError::session_not_found(id))
        }
    }

    /// Close a session (`close` event reason `closed`); its log stays.
    pub async fn close_session(&self, id: &str) -> Result<(), UiError> {
        let session = self.session(id)?;
        session.close_with("closed").await;
        Ok(())
    }

    /// Delete a session: it closes with reason `deleted`, then its log and state are removed.
    pub async fn delete_session(&self, id: &str) -> Result<(), UiError> {
        let _load_guard = self.inner.lock_session(id).await;
        let live = self.inner.live.lock().get(id).cloned();
        let session = match live {
            Some(session) => session,
            None => {
                if !self.inner.store.exists(id).map_err(ui_store_error)? {
                    return Err(UiError::session_not_found(id));
                }
                self.load_session_locked(id, Some(Vec::new()))
                    .await?
                    .session
            }
        };
        session.close_with("deleted").await;
        self.inner.factory.session_deleted(id);
        let store = self.inner.store.clone();
        let id = id.to_string();
        let tail = session.clone();
        tokio::spawn(async move {
            // readers still draining the log keep it until they are done
            for _ in 0..100 {
                if tail.cursors.load(Ordering::SeqCst) == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = store.delete(&id);
        });
        Ok(())
    }

    /// Close every live session (process shutdown).
    pub async fn shutdown(&self) {
        let sessions: Vec<_> = self.inner.live.lock().values().cloned().collect();
        for session in sessions {
            if !session.is_closed() {
                session.close_with("closed").await;
            }
        }
    }
}

struct PendingPermission {
    tx: oneshot::Sender<String>,
    tool_call_id: String,
}

struct ActiveTurn {
    cancel: CancellationToken,
    done: Arc<tokio::sync::Notify>,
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
    pub rejected: bool,
}

/// One session.
pub struct Session {
    pub(crate) host: Arc<HostInner>,
    id: String,
    pub(crate) state: Mutex<SessionState>,
    /// Held by one save at a time, from taking the state to writing it: saves land in the order they took it.
    save: Mutex<()>,
    log: Mutex<u64>,
    seq_tx: watch::Sender<u64>,
    active: Mutex<Option<ActiveTurn>>,
    pending: Mutex<HashMap<String, PendingPermission>>,
    pub(crate) in_flight: Mutex<Vec<InFlightCall>>,
    pub(crate) plan_arguments: Mutex<HashMap<String, Value>>,
    pub(crate) usage_streamed: AtomicBool,
    pub(crate) mcp: tokio::sync::Mutex<Vec<mcp::McpConnection>>,
    closed: AtomicBool,
    cursors: AtomicUsize,
    client: Mutex<Option<Arc<dyn ClientBackend>>>,
    shutdown: CancellationToken,
    weak: Mutex<Weak<Session>>,
}

impl Session {
    fn new(host: Arc<HostInner>, id: String, state: SessionState, last_sequence: u64) -> Arc<Self> {
        let (seq_tx, _) = watch::channel(last_sequence);
        let session = Arc::new(Self {
            host,
            id,
            state: Mutex::new(state),
            save: Mutex::new(()),
            log: Mutex::new(last_sequence),
            seq_tx,
            active: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(Vec::new()),
            plan_arguments: Mutex::new(HashMap::new()),
            usage_streamed: AtomicBool::new(false),
            mcp: tokio::sync::Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            cursors: AtomicUsize::new(0),
            client: Mutex::new(None),
            shutdown: CancellationToken::new(),
            weak: Mutex::new(Weak::new()),
        });
        *session.weak.lock() = Arc::downgrade(&session);
        session
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn last_sequence(&self) -> u64 {
        *self.log.lock()
    }

    pub fn mode(&self) -> Mode {
        Mode::parse(&self.state.lock().mode).unwrap_or(Mode::Auto)
    }

    pub(crate) fn mode_is_readonly(&self) -> bool {
        self.mode() == Mode::Readonly
    }

    pub fn cwd(&self) -> Option<String> {
        self.state.lock().cwd.clone()
    }

    pub fn mcp_server_specs(&self) -> Vec<McpServerSpec> {
        self.state.lock().mcp_servers.clone()
    }

    pub fn always_decisions(&self) -> BTreeMap<String, String> {
        self.state.lock().always.clone()
    }

    pub fn history(&self) -> Vec<Value> {
        self.state.lock().history.clone()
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
        self.write_state(&save);
    }

    /// Writes the state, inside the save lock `_save`. One save at a time, from taking the state to writing it:
    /// of two saves (a job notice's and a job end's) the one that took the newer state writes last, so the store
    /// never ends with the older one. The state itself is not held during the write.
    fn write_state(&self, _save: &parking_lot::MutexGuard<'_, ()>) {
        let state = self.state.lock().clone();
        #[cfg(test)]
        let held = save_gate::before_write(&self.id);
        if let Err(error) = self.host.store.save_state(&self.id, &state) {
            eprintln!(
                "ish session store: cannot save state of {}: {error}",
                self.id
            );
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
        let mut next = self.log.lock();
        *next += 1;
        let sequence = *next;
        let event = CoreEvent {
            event_id: CoreEvent::event_id_for(&self.id, sequence),
            session_id: self.id.clone(),
            sequence,
            kind: kind.to_string(),
            payload,
            time_ms: SessionStore::now_ms(),
            parent_tool_call_id,
            child_sequence,
        };
        if let Err(error) = self.host.store.append_event(&event) {
            eprintln!(
                "ish session store: cannot append event {sequence} of {}: {error}",
                self.id
            );
        }
        self.seq_tx.send_replace(sequence);
        event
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
        if self.is_closed() {
            return Err(UiError::invalid_request(format!(
                "session '{}' is closed",
                self.id
            )));
        }
        if parts.is_empty() {
            return Err(UiError::invalid_request(
                "a prompt needs at least one content part",
            ));
        }
        let cancel = CancellationToken::new();
        let done = Arc::new(tokio::sync::Notify::new());
        {
            let mut active = self.active.lock();
            if active.is_some() {
                return Err(UiError::invalid_request(
                    "a turn is already running in this session",
                ));
            }
            *active = Some(ActiveTurn {
                cancel: cancel.clone(),
                done: done.clone(),
            });
        }
        let turn_id = uuid::Uuid::new_v4().to_string();
        let start = self.emit(
            kind::TURN_START,
            json!({"turn_id": turn_id, "prompt": parts}),
        );
        let cursor = EventCursor::new(self.clone(), start.sequence - 1, Some(kind::TURN_END));
        let session = self.clone();
        let handle = tokio::spawn(async move {
            session.run_turn(turn_id, parts, cancel).await;
            *session.active.lock() = None;
            done.notify_waiters();
        });
        Ok(TurnHandle {
            cursor,
            task: Some(handle),
        })
    }

    /// Cancel the running turn (none: nothing happens). The session stays usable.
    pub fn cancel(&self) {
        let token = self.active.lock().as_ref().map(|turn| turn.cancel.clone());
        if let Some(token) = token {
            token.cancel();
        }
        self.cancel_pending_permissions();
    }

    /// How many event readers (cursors, turn streams) are attached right now.
    pub fn open_cursors(&self) -> usize {
        self.cursors.load(Ordering::SeqCst)
    }

    pub fn turn_running(&self) -> bool {
        self.active.lock().is_some()
    }

    fn cancel_pending_permissions(&self) {
        let pending: Vec<(String, PendingPermission)> = self.pending.lock().drain().collect();
        for (request_id, request) in pending {
            self.emit(
                kind::PERMISSION_RESOLVED,
                json!({"request_id": request_id, "tool_call_id": request.tool_call_id,
                       "outcome": "cancelled"}),
            );
            drop(request.tx);
        }
    }

    /// Answer a permission request with one of its options. An unknown option keeps the request
    /// pending (`unknown_permission_option`).
    pub fn answer_permission(&self, request_id: &str, option_id: &str) -> Result<(), UiError> {
        let valid = permission_options()
            .as_array()
            .into_iter()
            .flatten()
            .any(|o| o["option_id"] == option_id);
        let mut pending = self.pending.lock();
        if !pending.contains_key(request_id) {
            return Err(UiError::invalid_request(format!(
                "no pending permission request '{request_id}'"
            )));
        }
        if !valid {
            return Err(UiError::new(
                UiErrorCode::UnknownPermissionOption,
                format!("unknown permission option '{option_id}'"),
            )
            .with_details(json!({"request_id": request_id, "options": permission_options()})));
        }
        let request = pending.remove(request_id).expect("checked");
        drop(pending);
        let _ = request.tx.send(option_id.to_string());
        Ok(())
    }

    pub fn pending_permissions(&self) -> Vec<String> {
        self.pending.lock().keys().cloned().collect()
    }

    /// Switch mode; acts on a running turn too (the tool list of the next model request).
    pub fn set_mode(&self, mode: &str) -> Result<(), UiError> {
        let parsed = Mode::parse(mode).ok_or_else(|| {
            UiError::new(
                UiErrorCode::InvalidOptionValue,
                format!("unknown mode '{mode}'"),
            )
            .with_details(json!({"allowed_values": ["auto", "ask", "readonly"]}))
        })?;
        {
            let mut state = self.state.lock();
            state.mode = parsed.as_str().to_string();
        }
        self.save_state();
        self.emit(kind::MODE_CHANGED, json!({"mode": parsed.as_str()}));
        Ok(())
    }

    /// Every option with its current value and allowed values.
    pub fn config(&self) -> Vec<ConfigOption> {
        let state = self.state.lock();
        self.host
            .factory
            .config_options()
            .into_iter()
            .map(|mut option| {
                if let Some(value) = state.config.get(&option.key) {
                    option.value = value.clone();
                }
                option
            })
            .collect()
    }

    pub fn set_config(&self, key: &str, value: Value) -> Result<ConfigOption, UiError> {
        let mut options = self.config();
        let Some(index) = options.iter().position(|o| o.key == key) else {
            return Err(UiError::new(
                UiErrorCode::UnknownOption,
                format!("unknown option '{key}'"),
            )
            .with_details(
                json!({"options": options.iter().map(|o| o.key.clone()).collect::<Vec<_>>()}),
            ));
        };
        options[index].validate(&value)?;
        self.state
            .lock()
            .config
            .insert(key.to_string(), value.clone());
        self.save_state();
        options[index].value = value.clone();
        let all = self.config();
        self.emit(
            kind::CONFIG_CHANGED,
            json!({"key": key, "value": value, "options": all}),
        );
        Ok(options.swap_remove(index))
    }

    pub fn jobs(&self) -> Vec<JobInfo> {
        self.host.jobs.list(&self.id)
    }

    /// End a background job; emits `background_job_ended`.
    pub fn end_job(&self, job_id: &str) -> Result<JobEnd, UiError> {
        let end = self.host.jobs.end(&self.id, job_id)?;
        self.record_job_end(&end.job_id, end.exit_code, end.signal.clone());
        Ok(end)
    }

    fn record_job_end(&self, job_id: &str, exit_code: Option<i64>, signal: Option<String>) {
        // The end is recorded and written inside the save lock: an end already recorded (by the job listener
        // and by `end_job` alike) is in the store, not only in memory, before either returns.
        let save = self.save.lock();
        {
            let mut state = self.state.lock();
            match state.jobs.iter_mut().find(|j| j.job_id == job_id) {
                Some(job) if job.state == "exited" => return,
                Some(job) => {
                    job.state = "exited".into();
                    job.exit_code = exit_code;
                }
                None => {}
            }
        }
        self.write_state(&save);
        drop(save);
        self.emit(
            kind::BACKGROUND_JOB_ENDED,
            json!({"job_id": job_id, "exit_code": exit_code, "signal": signal}),
        );
    }

    pub async fn close(&self) {
        self.close_with("closed").await;
    }

    pub(crate) async fn close_with(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // stop a running turn and wait for its end event
        let active = self
            .active
            .lock()
            .as_ref()
            .map(|t| (t.cancel.clone(), t.done.clone()));
        if let Some((cancel, done)) = active {
            let waiting = done.notified();
            cancel.cancel();
            self.cancel_pending_permissions();
            let _ = tokio::time::timeout(Duration::from_secs(10), waiting).await;
        }
        self.cancel_pending_permissions();
        if self.host.factory.end_jobs_on_close() {
            // Ending a job waits for its processes (seconds), so it runs on the blocking pool.
            let (jobs, id) = (self.host.jobs.clone(), self.id.clone());
            let ended = match tokio::task::spawn_blocking(move || jobs.end_all(&id)).await {
                Ok(ended) => ended,
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => Vec::new(),
            };
            for end in ended {
                self.record_job_end(&end.job_id, end.exit_code, end.signal);
            }
        }
        let connections = std::mem::take(&mut *self.mcp.lock().await);
        mcp::stop_all(connections).await;
        self.state.lock().closed_reason = Some(reason.to_string());
        self.save_state();
        self.emit(kind::SESSION_CLOSED, json!({"reason": reason}));
        self.shutdown.cancel();
        self.host.live.lock().remove(&self.id);
    }

    // ----- permission gate -----

    /// Called by a gated tool before it runs. `Err(message)` is the result the model sees.
    pub(crate) async fn gate_call(
        &self,
        tool: &str,
        arguments: &Value,
        read_only: bool,
    ) -> Result<(), String> {
        let outcome = self.gate_call_inner(tool, arguments, read_only).await;
        if outcome.is_err() {
            let mut calls = self.in_flight.lock();
            if let Some(call) = calls.iter_mut().find(|c| c.name == tool && !c.rejected) {
                call.rejected = true;
            }
        }
        outcome
    }

    async fn gate_call_inner(
        &self,
        tool: &str,
        arguments: &Value,
        read_only: bool,
    ) -> Result<(), String> {
        let mode = self.mode();
        if mode == Mode::Readonly && !read_only {
            return Err(format!("Tool '{tool}' is not available in read-only mode."));
        }
        if mode != Mode::Ask || read_only {
            return Ok(());
        }
        let decision = self.state.lock().always.get(tool).cloned();
        match decision.as_deref() {
            Some("allow") => return Ok(()),
            Some(_) => {
                return Err(format!(
                    "Permission denied: '{tool}' is always rejected in this session."
                ))
            }
            None => {}
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let tool_call_id = {
            let mut calls = self.in_flight.lock();
            match calls.iter_mut().find(|c| !c.gated && c.name == tool) {
                Some(call) => {
                    call.gated = true;
                    call.id.clone()
                }
                None => String::new(),
            }
        };
        let (tx, rx) = oneshot::channel();
        let (kind_text, locations) = {
            let calls = self.in_flight.lock();
            calls
                .iter()
                .find(|c| c.id == tool_call_id)
                .map(|c| (c.kind.as_str().to_string(), c.locations.clone()))
                .unwrap_or_else(|| {
                    (
                        ish_data_plane::events::ToolKind::of_tool(tool)
                            .as_str()
                            .to_string(),
                        ish_data_plane::events::tool_locations(arguments),
                    )
                })
        };
        self.pending.lock().insert(
            request_id.clone(),
            PendingPermission {
                tx,
                tool_call_id: tool_call_id.clone(),
            },
        );
        self.emit(
            kind::PERMISSION_REQUESTED,
            json!({
                "request_id": request_id,
                "tool_call_id": tool_call_id,
                "tool": tool,
                "kind": kind_text,
                "title": turn::tool_title(tool, arguments),
                "arguments": arguments,
                "locations": locations,
                "options": permission_options(),
            }),
        );
        let option = match rx.await {
            Ok(option) => option,
            // withdrawn by a cancel (already announced as `permission_resolved`)
            Err(_) => return Err("The permission request was cancelled.".to_string()),
        };
        self.emit(
            kind::PERMISSION_RESOLVED,
            json!({"request_id": request_id, "tool_call_id": tool_call_id,
                   "outcome": option, "option_id": option}),
        );
        match option.as_str() {
            "allow_once" => Ok(()),
            "allow_always" => {
                self.state
                    .lock()
                    .always
                    .insert(tool.to_string(), "allow".into());
                self.save_state();
                Ok(())
            }
            "reject_always" => {
                self.state
                    .lock()
                    .always
                    .insert(tool.to_string(), "reject".into());
                self.save_state();
                Err(format!(
                    "Permission denied: the user rejected '{tool}' for this session."
                ))
            }
            _ => Err(format!(
                "Permission denied: the user rejected this '{tool}' call."
            )),
        }
    }

    // ----- jobs -----

    fn spawn_job_listener(self: &Arc<Self>) {
        let mut rx = self.host.jobs.subscribe();
        let weak = Arc::downgrade(self);
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                let notice = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    notice = rx.recv() => notice,
                };
                let Some(session) = weak.upgrade() else {
                    return;
                };
                match notice {
                    Ok(JobNotice::Started {
                        session_id,
                        job,
                        start_token,
                        control,
                        procs,
                    }) if session_id == session.id => {
                        {
                            let mut state = session.state.lock();
                            state.jobs.retain(|j| j.job_id != job.job_id);
                            state.jobs.push(JobRecord {
                                job_id: job.job_id.clone(),
                                pid: job.pid,
                                command: job.command.clone(),
                                started_at: job.started_at,
                                start_token,
                                state: "running".into(),
                                exit_code: None,
                                tracking: job.tracking.clone(),
                                control,
                                procs,
                            });
                        }
                        session.save_state();
                        session.emit(
                            kind::BACKGROUND_JOB_STARTED,
                            json!({"job_id": job.job_id, "pid": job.pid, "command": job.command,
                                   "started_at": job.started_at}),
                        );
                    }
                    Ok(JobNotice::Ended {
                        session_id,
                        job_id,
                        exit_code,
                        signal,
                    }) if session_id == session.id => {
                        session.record_job_end(&job_id, exit_code, signal);
                    }
                    Ok(JobNotice::Updated {
                        session_id,
                        job,
                        control,
                        procs,
                    }) if session_id == session.id => {
                        // Kept current so a later process finds every process of the job, not only the
                        // ones it had when it started.
                        let changed = {
                            let mut state = session.state.lock();
                            match state
                                .jobs
                                .iter_mut()
                                .find(|j| j.job_id == job.job_id && j.state != "exited")
                            {
                                Some(record) => {
                                    record.command = job.command.clone();
                                    record.control = control;
                                    record.procs = procs;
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
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    fn adopt_jobs(&self) {
        let recorded = self.state.lock().jobs.clone();
        if recorded.is_empty() {
            return;
        }
        let checked = self.host.jobs.adopt(&self.id, &recorded);
        let newly_gone: Vec<String> = recorded
            .iter()
            .zip(&checked)
            .filter(|(before, after)| before.state != "exited" && after.state == "exited")
            .map(|(_, after)| after.job_id.clone())
            .collect();
        self.state.lock().jobs = checked;
        self.save_state();
        for job_id in newly_gone {
            self.emit(
                kind::BACKGROUND_JOB_ENDED,
                json!({"job_id": job_id, "exit_code": null, "signal": null}),
            );
        }
    }

    // ----- interrupted load -----

    /// A session whose process ended mid-turn: end the turn, its in-flight calls and its pending
    /// permission requests as `interrupted`, appended as ordinary events (in that order).
    fn apply_interrupted_rules(&self) {
        let events = match self.host.store.all_events(&self.id) {
            Ok(events) => events,
            Err(_) => return,
        };
        let Some(open) = events.iter().rposition(|e| e.kind == kind::TURN_START) else {
            return;
        };
        if events[open + 1..].iter().any(|e| e.kind == kind::TURN_END) {
            return;
        }
        let turn = &events[open..];
        let mut pending: Vec<&CoreEvent> = Vec::new();
        let mut calls: Vec<&CoreEvent> = Vec::new();
        for event in turn {
            match event.kind.as_str() {
                kind::PERMISSION_REQUESTED => pending.push(event),
                kind::PERMISSION_RESOLVED => {
                    let id = event.payload_str("request_id");
                    pending.retain(|p| p.payload_str("request_id") != id);
                }
                kind::TOOL_START => calls.push(event),
                kind::TOOL_END => {
                    let id = event.payload_str("id");
                    calls.retain(|c| c.payload_str("id") != id);
                }
                _ => {}
            }
        }
        for request in pending {
            self.emit(
                kind::PERMISSION_RESOLVED,
                json!({"request_id": request.payload_str("request_id"),
                       "tool_call_id": request.payload_str("tool_call_id"),
                       "outcome": "interrupted"}),
            );
        }
        for call in calls {
            self.emit_with(
                kind::TOOL_END,
                json!({"id": call.payload_str("id"), "name": call.payload_str("name"),
                       "status": "interrupted", "kind": call.payload.get("kind"),
                       "locations": call.payload.get("locations").cloned().unwrap_or(json!([])),
                       "result": "interrupted: the process ended before this call finished"}),
                call.parent_tool_call_id.clone(),
                None,
            );
        }
        self.emit(
            kind::TURN_END,
            json!({"turn_id": turn[0].payload.get("turn_id"), "stop_reason": "interrupted",
                   "message": "the session's process ended during this turn"}),
        );
    }

    // ----- MCP -----

    async fn start_mcp_servers(&self) {
        let specs = self.state.lock().mcp_servers.clone();
        let cwd = self.state.lock().cwd.clone();
        let mut started = Vec::new();
        for spec in &specs {
            match mcp::start_server(spec, cwd.as_deref()).await {
                Ok(connection) => started.push(connection),
                Err(message) => {
                    self.emit(
                        kind::ERROR,
                        json!({"code": "mcp_server_failed", "server": spec.name, "message": message}),
                    );
                }
            }
        }
        let old = std::mem::replace(&mut *self.mcp.lock().await, started);
        mcp::stop_all(old).await;
    }

    async fn replace_mcp_servers(&self, servers: Vec<McpServerSpec>) {
        self.state.lock().mcp_servers = servers;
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
                if event.kind == kind::SESSION_CLOSED
                    || Some(event.kind.as_str()) == self.stop_after
                {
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
            let rows = match self
                .session
                .host
                .store
                .events_after(&self.session.id, self.after, 512)
            {
                Ok(rows) => rows,
                // the reader sees the failure and its cursor ends; it is not a stored event
                Err(error) => {
                    self.finished = true;
                    return Some(self.read_failure(error));
                }
            };
            if !rows.is_empty() {
                self.buffer.extend(rows);
                continue;
            }
            if self.session.is_closed() && self.session.last_sequence() <= self.after {
                self.finished = true;
                return None;
            }
            if self.rx.changed().await.is_err() {
                return None;
            }
        }
    }

    /// The `error` event a reader gets when the store cannot be read: not stored, with an empty
    /// `event_id` and the sequence of the last event delivered (a resume starts after it).
    fn read_failure(&self, error: store::StoreError) -> CoreEvent {
        let error = ui_store_error(error);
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

type BuildFn = Arc<dyn Fn(&TurnBuild<'_>) -> Result<TurnAgent, UiError> + Send + Sync>;

/// A [`SessionFactory`] from a closure: how a host that already holds an agent definition (the
/// SDKs' `Agent`, `ish code`) plugs into the session runtime.
pub struct FnSessionFactory {
    pub options: Vec<ConfigOption>,
    pub build: BuildFn,
    pub commands: Vec<Value>,
    pub auth_env_names: Vec<String>,
    pub info: (String, String),
    pub end_jobs_on_close: bool,
}

impl FnSessionFactory {
    pub fn new(
        build: impl Fn(&TurnBuild<'_>) -> Result<TurnAgent, UiError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            options: Vec::new(),
            build: Arc::new(build),
            commands: Vec::new(),
            auth_env_names: Vec::new(),
            info: ("ish".to_string(), env!("CARGO_PKG_VERSION").to_string()),
            end_jobs_on_close: true,
        }
    }
}

impl SessionFactory for FnSessionFactory {
    fn config_options(&self) -> Vec<ConfigOption> {
        self.options.clone()
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        (self.build)(build)
    }
    fn available_commands(&self) -> Vec<Value> {
        self.commands.clone()
    }
    fn auth_env_names(&self) -> Vec<String> {
        self.auth_env_names.clone()
    }
    fn agent_info(&self) -> (String, String) {
        self.info.clone()
    }
    fn end_jobs_on_close(&self) -> bool {
        self.end_jobs_on_close
    }
}

#[cfg(test)]
pub(crate) mod tests;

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
        later_written: bool,
    }

    static GATE: Mutex<Gate> = Mutex::new(Gate {
        session: None,
        holding: false,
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

    /// Whether the held save is waiting now.
    pub(crate) fn holding(session: &str) -> bool {
        let gate = GATE.lock().unwrap();
        gate.holding && gate.session.as_deref() == Some(session)
    }

    /// Returns whether this save is the held one (after holding it).
    pub(super) fn before_write(session: &str) -> bool {
        let mut gate = GATE.lock().unwrap();
        if gate.session.as_deref() != Some(session) || gate.holding || gate.later_written {
            return false;
        }
        gate.holding = true;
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

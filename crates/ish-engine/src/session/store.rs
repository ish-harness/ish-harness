//! The durable session store: every core event of a session in an append-only log plus the
//! session's state (mode, options, permission rules, MCP server definitions,
//! the conversation and background jobs), in one SQLite database.
//!
//! Location: the agent's `persistence` path when set, else `<platform data dir>/ish/sessions.db`;
//! `ish code` passes its config folder.
//!
//! A session is owned by one session host at a time, and only its owner writes it. Processes that
//! share one store file must be able to see each other (one machine and one process table): an
//! owner that cannot be seen is taken to be gone. A load still refuses while that owner holds the
//! session's open mark, a lock on a file beside the store (containers on one machine share it).
//! Only where the mark cannot be made or locked is the session taken over by the next load, after
//! which the previous owner's writes are refused and its session closes. A store shared between
//! machines or between containers is not supported for one session.

mod folders;
pub(crate) use folders::FolderWrite;
#[cfg(test)]
pub(crate) use folders::MAX_ANSWERS;

use super::search::Mask;
use crate::blocking::off_the_worker;
use crate::types::ChatMessage;
use ish_data_plane::events::{
    kind, CoreEvent, JobInfo, McpServerSpec, Rule, SandboxMode, SessionPlan, SessionSettings,
    TitleSource,
};
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// A background job recorded with its session (checked by pid and start token after a restart).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub pid: i64,
    pub command: String,
    pub started_at: i64,
    /// Identity of the process besides its pid (platform start time), when known.
    #[serde(default)]
    pub start_token: Option<String>,
    /// `running`, `orphaned` or `exited`.
    pub state: String,
    #[serde(default)]
    pub exit_code: Option<i64>,
    /// The signal that ended it, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(default)]
    pub tracking: Option<String>,
    /// What a later process needs to take the job over: its call's supervisor (socket, pid and start time)
    /// and the job's processes, each by pid and start time (an `ish_caps::jobs::PersistedCall`), kept
    /// current while the job runs. `None` for a job no later process can take over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Value>,
    /// For a job no later process can take over (process-group control): each of its processes by pid and
    /// start time, kept current while it runs, so a restarted ish can tell whether any of them still runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub procs: Vec<(u32, u64)>,
    /// The log its output goes to, for as long as that is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

impl JobRecord {
    /// Whether a process of the job may still run.
    pub(crate) fn may_run(&self) -> bool {
        use ish_caps::jobs::procid::may_be_alive;
        if self.state == "exited" {
            return false;
        }
        if !self.procs.is_empty() {
            return self.procs.iter().any(|(pid, at)| may_be_alive(*pid, *at));
        }
        let start = self.start_token.as_ref().and_then(|at| at.parse().ok());
        match (u32::try_from(self.pid), start) {
            (Ok(pid), Some(start)) => may_be_alive(pid, start),
            _ => true,
        }
    }

    pub(crate) fn info(&self) -> JobInfo {
        JobInfo {
            job_id: self.job_id.clone(),
            pid: self.pid,
            command: self.command.clone(),
            started_at: self.started_at,
            state: self.state.clone(),
            exit_code: self.exit_code,
            tracking: self.tracking.clone(),
            log_path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkedFrom {
    pub session_id: String,
    #[serde(default)]
    pub checkpoint_id: Option<String>,
}

/// The copies of changed files kept for a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFiles {
    pub bytes: u64,
    /// The user was told that they are large; not again before they are cleared.
    pub notice_sent: bool,
}

/// Rows of checkpoints on their way into the store.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CheckpointWrites(pub(crate) Vec<crate::changes::CheckpointWrite>);

/// The state saved with a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    pub mode: String,
    /// The start options in force.
    #[serde(default)]
    pub options: SessionSettings,
    /// What the start options asked for as the sandbox; `None`: what the settings say.
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    /// The kind of sandbox apart from this machine its tools have worked in since its start, whether an option named it
    /// or not; `None`: on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apart: Option<SandboxMode>,
    /// The session this one is a copy of, once the model was told that the files are in that one's sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told_of_files: Option<String>,
    #[serde(default)]
    pub config: BTreeMap<String, Value>,
    /// The permission rules kept for this session.
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Saved without the values of environment variables and headers (`mcp::saved_specs`).
    #[serde(default, with = "super::mcp::saved_specs")]
    pub mcp_servers: Vec<McpServerSpec>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// The folders added to `cwd`, in the order they were added.
    #[serde(default)]
    pub folders: Vec<String>,
    /// The plan presented last.
    #[serde(default)]
    pub plan: Option<SessionPlan>,
    /// The agent members of `SessionOptions.agent` (ish-server sessions).
    #[serde(default)]
    pub agent: Option<Value>,
    /// The conversation (`ChatMessage` JSON) as of the last safe point of the running turn, or
    /// the end of the last one. Kept in rows of its own (`ui_history`), so a step adds what is new
    /// instead of writing all of it again; a row written before that holds it here. Its messages
    /// never change, so a copy of the state shares them.
    #[serde(default, skip_serializing)]
    pub history: Vec<Arc<Value>>,
    /// Which rewriting of the conversation `history` is, counted from 0.
    #[serde(default)]
    pub history_epoch: i64,
    /// What the conversation held before the prompt of the last turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_mark: Option<super::fork::PromptMark>,
    /// The sequences a restore hides, as `(first, last)`.
    #[serde(default)]
    pub undone: Vec<(u64, u64)>,
    /// The files that went back without the conversation, which the next message to the model
    /// names. Sorted, with secrets masked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored_files: Vec<String>,
    /// Messages that wait for a turn or for the running one. They have rows of their own
    /// (`ui_queue`); the state holds why they are held.
    #[serde(default, rename = "queue_held", with = "super::queue::held")]
    pub queue: super::queue::QueueState,
    /// What `history` takes of the context window.
    #[serde(default)]
    pub context: super::meter::ContextUse,
    /// What the session has cost.
    #[serde(default)]
    pub cost: super::meter::Cost,
    #[serde(default)]
    pub jobs: Vec<JobRecord>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub title_source: Option<TitleSource>,
    /// The session and checkpoint this one was forked from.
    #[serde(default)]
    pub forked_from: Option<ForkedFrom>,
    #[serde(default)]
    pub checkpoint_files: CheckpointFiles,
    /// Rows of checkpoints to be written with this state; empty once it is.
    #[serde(skip)]
    pub checkpoint_writes: CheckpointWrites,
    /// Set when the session was closed, to why: `closed`, `deleted`, `idle`, `server_closed` or
    /// `store_failed`.
    #[serde(default)]
    pub closed_reason: Option<String>,
    /// The archives of the conversation's compactions, by the key the summary names
    /// (`read_context_archive` reads them in every later turn).
    /// Each under the hash of its text. They have rows of their own (`ui_archives`), written once;
    /// the state names those that count.
    #[serde(default, rename = "archive_keys", with = "archive_keys")]
    pub context_archives: BTreeMap<String, Arc<str>>,
    /// The agent whose host made the session (the name in `SessionFactory::agent_info`): a host
    /// lists only its own agent's sessions to an ACP client.
    #[serde(default)]
    pub agent_name: Option<String>,
    /// The config options the client set at run time (`set_config`): their values outlive a load
    /// under a definition with other defaults; every other option takes the definition's value.
    #[serde(default)]
    pub config_set: BTreeSet<String>,
    /// Which of the members a server's client chose. The host's `mcp_servers` are the only ones
    /// whose tools' annotations (`readOnlyHint`) are believed.
    #[serde(default = "ClientSet::unrecorded")]
    pub client_set: ClientSet,
    /// Whether the server whose client opened the session lets it run commands outside the sandbox.
    /// Each create and load sets it.
    #[serde(default = "yes")]
    pub unconfined_allowed: bool,
    /// Whether the server whose client opened the session lets it answer for a project: trust its settings, keep a rule
    /// for it. Each create and load sets it.
    #[serde(default = "yes")]
    pub trust_allowed: bool,
}

fn yes() -> bool {
    true
}

/// The members of a session's state that a server's client chose (in its create or load request),
/// as opposed to the host: a server holds them to what it lets its clients choose each time the
/// session is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClientSet {
    #[serde(default)]
    pub mcp_servers: bool,
    #[serde(default)]
    pub cwd: bool,
    #[serde(default)]
    pub folders: bool,
    #[serde(default)]
    pub sandbox: bool,
}

impl ClientSet {
    /// A stored state that does not say who gave its members: nothing says the host gave the
    /// servers, so they are held to be a client's.
    fn unrecorded() -> Self {
        Self {
            mcp_servers: true,
            ..Self::default()
        }
    }
}

impl SessionState {
    /// The folders the session works in, its working folder first.
    pub(crate) fn all_folders(&self) -> Vec<String> {
        self.cwd.iter().chain(&self.folders).cloned().collect()
    }

    /// Replace the conversation by one that does not go on from it (a compaction).
    pub(crate) fn rewrite_history(&mut self, history: Vec<Arc<Value>>) {
        self.history = history;
        self.history_epoch += 1;
    }

    /// Keep the compaction archives a run has now. An archive goes by the hash of what it holds,
    /// so one that is here already is the same.
    pub(crate) fn set_archives(&mut self, archives: &BTreeMap<String, String>) {
        let kept = &mut self.context_archives;
        kept.retain(|key, _| archives.contains_key(key));
        for (key, text) in archives {
            if !kept.contains_key(key) {
                kept.insert(key.clone(), text.as_str().into());
            }
        }
    }

    /// Give every call at the end of the conversation that has no result `result` as one: the
    /// conversation is stored before its calls run, and the turn or the process ended since.
    pub(crate) fn answer_open_calls(&mut self, result: &str) {
        self.answer_open_calls_from(&BTreeMap::new(), result);
    }

    /// [`Self::answer_open_calls`] with the result `known` has for a call's id, else `result`.
    pub(crate) fn answer_open_calls_from(
        &mut self,
        known: &BTreeMap<String, String>,
        result: &str,
    ) {
        let open: Vec<Arc<Value>> = self
            .open_calls()
            .into_iter()
            .map(|(id, name)| {
                let result = known.get(&id).map_or(result, String::as_str);
                Arc::new(json!(ChatMessage::tool(result, id, Some(name))))
            })
            .collect();
        self.history.extend(open);
    }

    /// The calls at the end of the conversation that have no result, each as `(id, name)`.
    pub(crate) fn open_calls(&self) -> Vec<(String, String)> {
        let answered = self.history.iter().rev();
        let answered = answered.take_while(|message| message["role"] == "tool");
        let answered: Vec<&Value> = answered.map(|m| &m["tool_call_id"]).collect();
        let Some(last) = self.history.iter().rev().nth(answered.len()) else {
            return Vec::new();
        };
        let calls = last["tool_calls"].as_array().into_iter().flatten();
        calls
            .filter(|call| !answered.contains(&&call["id"]))
            .map(|call| {
                let text = |member: &str| call[member].as_str().unwrap_or_default().to_string();
                (text("id"), text("name"))
            })
            .collect()
    }

    /// An older build does not know the rows of the conversation: it began with none, and kept what
    /// it added (`later`) in the state. That goes behind the stored conversation, as a new epoch.
    fn append_of_older_build(&mut self, later: Vec<Arc<Value>>) {
        if later.is_empty() {
            return;
        }
        self.answer_open_calls(&super::interrupted_call());
        let is_system =
            |message: Option<&Arc<Value>>| message.is_some_and(|m| m["role"] == "system");
        let twice = is_system(self.history.first()) && is_system(later.first());
        let mut history = std::mem::take(&mut self.history);
        history.extend(later.into_iter().skip(usize::from(twice)));
        self.rewrite_history(history);
    }
}

/// Archives in the state's row: their keys. [`read_archives`] gives them their texts.
mod archive_keys {
    use super::{Arc, BTreeMap};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        archives: &BTreeMap<String, Arc<str>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(archives.keys())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, Arc<str>>, D::Error> {
        let keys = Vec::<String>::deserialize(deserializer)?;
        Ok(keys.into_iter().map(|key| (key, "".into())).collect())
    }
}

/// Compaction archives as a run takes them.
pub(super) fn archive_texts(archives: &BTreeMap<String, Arc<str>>) -> BTreeMap<String, String> {
    let texts = archives.iter();
    texts
        .map(|(key, text)| (key.clone(), text.to_string()))
        .collect()
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            options: SessionSettings::default(),
            sandbox: None,
            unconfined_allowed: true,
            trust_allowed: true,
            config: BTreeMap::new(),
            rules: Vec::new(),
            mcp_servers: Vec::new(),
            cwd: None,
            folders: Vec::new(),
            plan: None,
            agent: None,
            history: Vec::new(),
            history_epoch: 0,
            prompt_mark: None,
            undone: Vec::new(),
            restored_files: Vec::new(),
            queue: super::queue::QueueState::default(),
            context: Default::default(),
            cost: Default::default(),
            jobs: Vec::new(),
            title: None,
            title_source: None,
            forked_from: None,
            apart: None,
            told_of_files: None,
            checkpoint_files: CheckpointFiles::default(),
            checkpoint_writes: CheckpointWrites::default(),
            closed_reason: None,
            context_archives: BTreeMap::new(),
            agent_name: None,
            config_set: BTreeSet::new(),
            client_set: ClientSet::default(),
        }
    }
}

/// One row of the session list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub title: Option<String>,
    pub last_sequence: u64,
    pub closed_reason: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("session store: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("session store: {0}")]
    Json(#[from] serde_json::Error),
    #[error("session store: {0}")]
    Io(#[from] std::io::Error),
    #[error("session store: the store has version {found} and this build of ish knows versions up to {known}; open it with a newer ish")]
    Newer { found: i64, known: i64 },
    #[error("session store: the store says it has version {VERSION} but lacks tables of it ({tables}): move it aside or give another path")]
    Incomplete { tables: String },
    /// A write of a session this host no longer owns (or that is gone): nothing was written.
    #[error("session store: another session host or process has taken this session over")]
    NotOwner,
    /// What is kept for a project changed since it was looked at: nothing was written.
    #[error("session store: the rules kept for the project changed meanwhile")]
    FolderChanged,
}

/// One session of [`SessionStore::listed`].
pub(crate) struct ListedRow {
    pub summary: SessionSummary,
    pub cwd: Option<String>,
    pub folders: Vec<String>,
}

/// The first six columns of a row of a session list.
fn summary_of_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        session_id: row.get(0)?,
        created_ms: row.get(1)?,
        updated_ms: row.get(2)?,
        title: row.get(3)?,
        closed_reason: row.get(4)?,
        last_sequence: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
    })
}

/// Who has a session live: one session host of one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOwner {
    /// The session host's own id (one per host, new at each start).
    pub host: String,
    pub pid: i64,
    /// The process's start time (`ish_caps::jobs::procid::start_time`), which with the pid names it.
    pub start_token: Option<String>,
}

/// The sessions of one database file, or of memory.
///
/// Every call is synchronous. One that has to wait, for another thread that uses this store or for
/// another process that writes the file, waits on the caller's thread for up to some seconds. On a
/// multi-thread tokio runtime the other tasks go on meanwhile; a runtime of one thread
/// (`flavor = "current_thread"`) stands still for that time, streams, cancels and timers included.
/// On a multi-thread runtime, a task of a `LocalSet` that `block_on` drives must not use the store:
/// the wait is `tokio::task::block_in_place`, which panics there.
pub struct SessionStore {
    pub(super) conn: Mutex<Connection>,
    path: Option<PathBuf>,
    /// Where the sessions of a store in memory keep copies of files: gone with the store.
    temporary: OnceLock<Option<tempfile::TempDir>>,
    warnings: Vec<ish_data_plane::types::Warning>,
    /// How long one try of a write waits for a lock ([`Self::retry_busy`]).
    busy_step_ms: AtomicU64,
    /// All the tries of one such write together ([`BUSY_LIMIT`]).
    busy_limit_ms: AtomicU64,
    /// Whether the tables of the search index are there (`search`).
    pub(super) search_ready: AtomicBool,
    /// Called each time a try that waited, or the start of a transaction, found the store locked
    /// and the write is about to try again (tests: the lock is given up here).
    #[cfg(test)]
    pub(crate) on_busy: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Called before the file system is asked where a session's folder is.
    #[cfg(test)]
    pub(crate) on_real_path: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Called at the start of each state write.
    #[cfg(test)]
    pub(crate) on_save_state: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Called at the start of each removal of a session's rows.
    #[cfg(test)]
    pub(crate) on_delete: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Called before the files of a session are removed.
    #[cfg(test)]
    pub(crate) on_remove_files: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Runs once a delete is marked as begun.
    #[cfg(test)]
    pub(crate) on_marked: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Called at the start of each read of a session's open turn.
    #[cfg(test)]
    pub(crate) on_open_turn: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Called after each piece of the events of a copy.
    #[cfg(test)]
    pub(crate) on_fork_piece: Mutex<Option<Box<dyn Fn() + Send>>>,
}

/// `<platform data dir>/ish/sessions.db`.
pub fn default_store_path() -> PathBuf {
    default_store_path_in(&|name| std::env::var_os(name))
}

/// [`default_store_path`] of the environment `env` reads.
pub fn default_store_path_in(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    ish_data_plane::paths::user_data_dir(env)
        .join("ish")
        .join("sessions.db")
}

/// The version of the store's form (`PRAGMA user_version`). A store of a newer form is not opened:
/// this build would leave out what it does not know.
const VERSION: i64 = 1;

/// The tables that hold rows of one session, besides its log, record and owner.
const SESSION_TABLES: [&str; 7] = [
    "ui_history",
    "ui_archives",
    "ui_queue",
    "ui_checkpoints",
    "ui_file_changes",
    "ui_command_periods",
    "ui_file_states",
];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ui_sessions(
    id TEXT PRIMARY KEY,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    title TEXT,
    closed_reason TEXT,
    state_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS ui_events(
    session_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    event_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    time_ms INTEGER NOT NULL,
    parent_tool_call_id TEXT,
    child_sequence INTEGER,
    PRIMARY KEY(session_id, sequence)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_history(
    session_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    position INTEGER NOT NULL,
    message_json TEXT NOT NULL,
    PRIMARY KEY(session_id, epoch, position)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_queue(
    session_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    delivery TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    origin_json TEXT,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    -- Last: a row is compared at every write of the state, and a column behind a large value
    -- is read through all of it.
    parts_json TEXT NOT NULL,
    PRIMARY KEY(session_id, message_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_archives(
    session_id TEXT NOT NULL,
    archive_key TEXT NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY(session_id, archive_key)
);
CREATE TABLE IF NOT EXISTS ui_checkpoints(
    session_id TEXT NOT NULL,
    checkpoint_id TEXT NOT NULL,
    number INTEGER NOT NULL,
    source TEXT NOT NULL,
    turn_id TEXT,
    created_ms INTEGER NOT NULL,
    before_sequence INTEGER NOT NULL,
    history_epoch INTEGER NOT NULL,
    history_len INTEGER NOT NULL,
    undone_json TEXT NOT NULL,
    prompt_json TEXT NOT NULL,
    files_json TEXT NOT NULL,
    restore_json TEXT,
    PRIMARY KEY(session_id, checkpoint_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_file_changes(
    session_id TEXT NOT NULL,
    change_id INTEGER NOT NULL,
    folder BLOB NOT NULL,
    checkpoint_id TEXT NOT NULL,
    tool_call_id TEXT,
    path BLOB NOT NULL,
    before_hash TEXT,
    after_hash TEXT,
    mode_before INTEGER,
    mode_after INTEGER,
    attribution TEXT NOT NULL,
    detail_json TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    PRIMARY KEY(session_id, change_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_command_periods(
    session_id TEXT NOT NULL,
    period_id INTEGER NOT NULL,
    checkpoint_id TEXT NOT NULL,
    tool_call_id TEXT,
    folders_json TEXT NOT NULL,
    background INTEGER NOT NULL,
    pid INTEGER,
    start_token TEXT,
    detail_json TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    PRIMARY KEY(session_id, period_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_file_states(
    session_id TEXT NOT NULL,
    folder BLOB NOT NULL,
    path BLOB NOT NULL,
    state_json TEXT NOT NULL,
    PRIMARY KEY(session_id, folder, path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_project_rules(
    project_key TEXT NOT NULL,
    rule_id TEXT NOT NULL,
    rule_json TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    PRIMARY KEY(project_key, rule_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_trusted_folders(
    project_key TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    decision TEXT NOT NULL,
    decided_ms INTEGER NOT NULL,
    PRIMARY KEY(project_key, content_hash)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ui_session_owners(
    session_id TEXT PRIMARY KEY,
    host TEXT NOT NULL,
    pid INTEGER NOT NULL,
    start_token TEXT,
    claimed_ms INTEGER NOT NULL
) WITHOUT ROWID;
";

fn schema_tables() -> impl Iterator<Item = &'static str> {
    let created = SCHEMA
        .lines()
        .filter_map(|line| line.strip_prefix("CREATE TABLE IF NOT EXISTS "));
    created.filter_map(|rest| rest.split('(').next())
}

#[cfg(test)]
thread_local! {
    /// The most events one read of the log gave this thread (that reads stay a page long).
    pub(crate) static LARGEST_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Why a session is closed whose delete was asked for. Its row is what is left to remove: only the
/// delete reads it ([`SessionStore::load_deleted`]), and nothing finds or lists it.
pub(crate) const DELETED: &str = "deleted";

/// Which rows a read of a session's state takes.
#[derive(Clone, Copy, PartialEq)]
enum Rows {
    /// Those of sessions that are there.
    Kept,
    /// Also one whose delete was begun, as long as its state is there.
    Deleted,
}

/// How long a statement outside [`SessionStore::retry_busy`] waits for another's lock.
pub(crate) const BUSY_WAIT: Duration = Duration::from_secs(5);
/// One try of a write of a session's log or state, between which the writer looks again.
const BUSY_STEP: Duration = Duration::from_secs(1);
/// All the tries of one such write together.
pub(crate) const BUSY_LIMIT: Duration = Duration::from_secs(10);
/// All the writes of a closing session together, before its last ones.
const BUSY_CLOSING: Duration = Duration::from_secs(2);
/// Its last writes together: its state, its `session_closed` and the release of its row.
const BUSY_LAST: Duration = BUSY_WAIT;

/// By when each part of a close has ended, counted from its begin. A part that ends early leaves its
/// time to the next ones; one that is late takes none of theirs.
#[derive(Clone, Copy)]
pub(crate) struct CloseLimits {
    /// The cancelled turn.
    pub(crate) turn: Duration,
    /// The jobs and the MCP servers, side by side.
    pub(crate) stop: Duration,
    /// The record of the changed files.
    pub(crate) record: Duration,
    /// The last writes: the state, `session_closed` and the release of the row.
    pub(crate) all: Duration,
    /// What the caller waits, whatever happens ([`super::CLOSE_LIMIT`]).
    pub(crate) answer: Duration,
    /// Of this, all writes before the last ones may wait for a locked store together, and the last ones.
    pub(crate) busy: [Duration; 2],
}

impl CloseLimits {
    pub(crate) const STANDARD: Self = Self {
        turn: super::CLOSE_TURN_WAIT,
        stop: Duration::from_millis(14_500),
        record: Duration::from_secs(15),
        all: Duration::from_millis(17_500),
        answer: super::CLOSE_LIMIT,
        busy: [BUSY_CLOSING, BUSY_LAST],
    };
}

/// The time a close has, and how long the writes of a closing session wait for a store that is locked, or
/// used by its other sessions: one limit for all, so that a close ends in time for a server, however many
/// writes it has and however many sessions close with it. A write that finds nothing left of it is tried once.
pub(crate) struct CloseWaits {
    closing: CancellationToken,
    /// The close has come to its last writes.
    last: AtomicBool,
    /// When the close began: what a write that runs then has waited before does not count.
    since: Mutex<Option<Began>>,
    /// What the writes before the last ones have waited, and the last ones.
    spent: Mutex<[Duration; 2]>,
    limits: Mutex<CloseLimits>,
}

/// On the clock of the writes, and on that of the async waits.
#[derive(Clone, Copy)]
struct Began(Instant, tokio::time::Instant);

impl Began {
    fn now() -> Self {
        Self(Instant::now(), tokio::time::Instant::now())
    }
}

impl CloseWaits {
    pub(crate) fn new(closing: CancellationToken) -> Self {
        Self {
            closing,
            last: AtomicBool::new(false),
            since: Mutex::new(None),
            spent: Mutex::default(),
            limits: Mutex::new(CloseLimits::STANDARD),
        }
    }

    #[cfg(test)]
    pub(crate) fn at_last_writes(&self) -> bool {
        self.last.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn set_limits(&self, limits: CloseLimits) {
        *self.limits.lock() = limits;
    }

    fn began(&self) -> Began {
        *self.since.lock().get_or_insert_with(Began::now)
    }

    pub(crate) fn close_begins(&self) {
        self.began();
    }

    pub(crate) fn limits(&self) -> CloseLimits {
        *self.limits.lock()
    }

    /// The close waited for something it may not cut short, past the time of the turn: what is left
    /// to do gets its time all the same.
    pub(crate) fn held_up(&self) {
        let turn = self.limits().turn;
        if self.began().1.elapsed() < turn {
            return;
        }
        let ago = turn / 2;
        let Began(now, tokio_now) = Began::now();
        if let (Some(at), Some(tokio_at)) = (now.checked_sub(ago), tokio_now.checked_sub(ago)) {
            *self.since.lock() = Some(Began(at, tokio_at));
        }
    }

    /// What is left of the time until `end`, counted from the begin of the close.
    pub(crate) fn left(&self, end: Duration) -> Duration {
        end.saturating_sub(self.began().1.elapsed())
    }

    pub(crate) fn last_writes(&self) {
        self.last.store(true, Ordering::SeqCst);
    }

    /// Run `write`, which asks what it may wait (`None`: the session does not close).
    pub(crate) fn limited<T>(&self, write: impl FnOnce(&dyn Fn() -> Option<Duration>) -> T) -> T {
        let begun = Instant::now();
        let last = self.last.load(Ordering::SeqCst);
        let limits = self.limits();
        let limit = limits.busy[usize::from(last)];
        let end = if last { limits.all } else { limits.record };
        let written = write(&|| {
            self.closing.is_cancelled().then(|| {
                let since = self.began().0;
                let spent = self.spent.lock()[usize::from(last)];
                limit
                    .saturating_sub(spent + begun.max(since).elapsed())
                    .min(end.saturating_sub(since.elapsed()))
            })
        });
        let since = *self.since.lock();
        if let Some(Began(since, _)) = since {
            self.spent.lock()[usize::from(last)] += begun.max(since).elapsed();
        }
        written
    }
}

pub(super) fn is_busy(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    matches!(
        error.sqlite_error_code(),
        Some(DatabaseBusy | DatabaseLocked)
    )
}

/// Run `write` on a connection that waits `wait` for another's lock: once without waiting,
/// and when the store is locked, after `locked`, again, waiting off the async worker.
pub(super) fn now_or_waiting<'a, T>(
    conn: &'a Connection,
    wait: Duration,
    locked: impl FnOnce(),
    write: impl Fn(&'a Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.busy_timeout(Duration::ZERO)?;
    let outcome = write(conn);
    conn.busy_timeout(wait)?;
    if outcome.as_ref().is_err_and(is_busy) {
        locked();
        return off_the_worker(|| write(conn));
    }
    outcome
}

pub(super) fn immediate(conn: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

/// A sequence or count as SQLite holds it: values above its range mean "past every row".
pub(super) fn sql_integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Append an event of a session `host` owns; 0 when it no longer does.
fn insert_event(
    conn: &Connection,
    event: &CoreEvent,
    payload: &str,
    host: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence) SELECT ?1,?2,?3,?4,?5,?6,?7,?8 WHERE EXISTS (SELECT 1 FROM ui_session_owners WHERE session_id=?1 AND host=?9)",
        params![
            event.session_id,
            event.sequence as i64,
            event.event_id,
            event.kind,
            payload,
            event.time_ms,
            event.parent_tool_call_id,
            event.child_sequence.map(|c| c as i64),
            host,
        ],
    )
}

/// The first row of an epoch: it says that the epoch is there, also when it has no message.
const EPOCH_START: i64 = -1;

/// The epoch of the conversation that counts: the newest.
fn last_epoch(conn: &Connection, id: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT MAX(epoch) FROM ui_history WHERE session_id=?1",
        [id],
        |row| row.get(0),
    )
}

/// Make the conversation of `state` the stored one of `id`. Rows are never changed: within an
/// epoch those behind the last stored position are appended, whatever the ones before hold; a
/// rewritten conversation ([`SessionState::rewrite_history`]) is a new epoch, and the one before
/// stays.
fn write_history(conn: &Connection, id: &str, state: &SessionState) -> rusqlite::Result<()> {
    let epoch = state.history_epoch;
    let stored: Option<i64> = conn.query_row(
        "SELECT MAX(position) FROM ui_history WHERE session_id=?1 AND epoch=?2",
        params![id, epoch],
        |row| row.get(0),
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO ui_history(session_id, epoch, position, message_json) VALUES (?1,?2,?3,?4)",
    )?;
    let last = match stored {
        Some(last) => last,
        None => {
            insert.execute(params![id, epoch, EPOCH_START, "null"])?;
            EPOCH_START
        }
    };
    for (position, message) in (0_i64..).zip(&state.history) {
        if position > last {
            insert.execute(params![id, epoch, position, message.to_string()])?;
        }
    }
    Ok(())
}

/// The epoch of a conversation and its messages.
pub(super) type StoredHistory = (i64, Vec<Arc<Value>>);

/// The stored conversation and its epoch; `None` for a session written before it had rows of its own.
fn read_history(conn: &Connection, id: &str) -> Result<Option<StoredHistory>, StoreError> {
    let Some(epoch) = last_epoch(conn, id)? else {
        return Ok(None);
    };
    let mut rows = conn.prepare(
        "SELECT message_json FROM ui_history WHERE session_id=?1 AND epoch=?2 AND position>=0 ORDER BY position",
    )?;
    let texts = rows.query_map(params![id, epoch], |row| row.get::<_, String>(0))?;
    let mut history = Vec::new();
    for text in texts {
        history.push(serde_json::from_str(&text?)?);
    }
    Ok(Some((epoch, history)))
}

/// Store the archives of `state` that have no row yet. A row is never changed: its key is the hash
/// of its text.
fn write_archives(conn: &Connection, id: &str, state: &SessionState) -> rusqlite::Result<()> {
    if state.context_archives.is_empty() {
        return Ok(());
    }
    let stored: BTreeSet<String> = conn
        .prepare_cached("SELECT archive_key FROM ui_archives WHERE session_id=?1")?
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO ui_archives(session_id, archive_key, text) VALUES (?1,?2,?3)",
    )?;
    for (key, text) in &state.context_archives {
        if !stored.contains(key) {
            insert.execute(params![id, key, text])?;
        }
    }
    Ok(())
}

/// Give the archives that a stored state names their texts.
fn read_archives(
    conn: &Connection,
    id: &str,
    archives: &mut BTreeMap<String, Arc<str>>,
) -> Result<(), StoreError> {
    let mut select =
        conn.prepare("SELECT text FROM ui_archives WHERE session_id=?1 AND archive_key=?2")?;
    for (key, text) in archives {
        let stored = select.query_row([id, key], |row| row.get(0)).optional()?;
        *text = stored.ok_or_else(|| {
            std::io::Error::other(format!("the archive {key} of {id} is missing"))
        })?;
    }
    Ok(())
}

/// The warning of a delete that cannot find all jobs of the session.
fn unread_jobs(what: &str) -> String {
    format!(
        "the stored session is damaged and {what} could not be read: processes they started may still run"
    )
}

fn has_turns(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM ui_events WHERE session_id=?1 AND kind=?2 LIMIT 1")?
        .exists([id, kind::TURN_START])
}

fn remove_rows(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    for table in SESSION_TABLES {
        conn.execute(&format!("DELETE FROM {table} WHERE session_id=?1"), [id])?;
    }
    Ok(())
}

impl SessionState {
    pub(crate) fn meter(&self) -> super::meter::Meter {
        super::meter::Meter {
            used: self.context.used,
            estimated: self.context.estimated,
            window: self.context.size,
            cost: self.cost,
        }
    }

    pub(crate) fn set_meter(&mut self, meter: super::meter::Meter) {
        self.context.used = meter.used;
        self.context.estimated = meter.estimated;
        self.context.size = meter.window;
        self.cost = meter.cost;
    }
}

impl SessionStore {
    /// Open the store at `path`: a file path or a SQLite `file:` URI (the folders of the file it names are
    /// created, and the file is owner-only).
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        ish_storage::private_fs::create_database_parent(path)?;
        // An existing database whose mode cannot be tightened (FAT, read-only or network filesystem, another
        // owner) still opens; what could not be done is kept in `warnings()`.
        let warning = ish_storage::private_fs::prepare_private_database(path)?;
        // Kept is the file that was opened, which what lies beside the store is named after. A URI of a
        // store in memory names none.
        let file = ish_storage::private_fs::database_file(path)?;
        let conn = Connection::open(path)?;
        let mut store = Self::init(conn, file)?;
        store.warnings.extend(warning);
        super::open_mark::remove_left(&store);
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::init(Connection::open_in_memory()?, None)
    }

    pub(super) fn init(conn: Connection, path: Option<PathBuf>) -> Result<Self, StoreError> {
        let _ = now_or_waiting(
            &conn,
            BUSY_WAIT,
            || (),
            |conn| conn.pragma_update(None, "journal_mode", "WAL"),
        );
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        conn.busy_timeout(BUSY_WAIT)?;
        let version = |conn: &Connection| -> Result<i64, StoreError> {
            let found = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if found > VERSION {
                return Err(StoreError::Newer {
                    found,
                    known: VERSION,
                });
            }
            Ok(found)
        };
        let exists = |conn: &Connection| -> rusqlite::Result<bool> {
            conn.prepare("SELECT 1 FROM sqlite_master WHERE name='ui_sessions'")?
                .exists([])
        };
        let mut existed = exists(&conn)?;
        if version(&conn)? < VERSION {
            let tx = now_or_waiting(&conn, BUSY_WAIT, || (), immediate)?;
            // Another process may have raised it meanwhile.
            if version(&tx)? < VERSION {
                existed = exists(&tx)?;
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", VERSION)?;
            }
            tx.commit()?;
        }
        // (a store of this version is not changed: one without a table of it is refused here, not at the first use of it)
        let mut table =
            conn.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1")?;
        let mut lacking = Vec::new();
        for name in schema_tables() {
            if !table.exists([name])? {
                lacking.push(name);
            }
        }
        drop(table);
        if !lacking.is_empty() {
            let tables = lacking.join(", ");
            return Err(StoreError::Incomplete { tables });
        }
        let warning = super::mcp::saved_specs::erase_from_database(&conn, existed)?
            .map(|message| ish_data_plane::types::Warning::new("mcp_values_not_erased", message));
        let search_ready = Self::open_search(&conn);
        Ok(Self {
            search_ready: AtomicBool::new(search_ready),
            conn: Mutex::new(conn),
            path,
            temporary: OnceLock::new(),
            warnings: warning.into_iter().collect(),
            busy_step_ms: AtomicU64::new(BUSY_STEP.as_millis() as u64),
            busy_limit_ms: AtomicU64::new(BUSY_LIMIT.as_millis() as u64),
            #[cfg(test)]
            on_busy: Mutex::new(None),
            #[cfg(test)]
            on_real_path: Mutex::new(None),
            #[cfg(test)]
            on_save_state: Mutex::new(None),
            #[cfg(test)]
            on_delete: Mutex::new(None),
            #[cfg(test)]
            on_open_turn: Mutex::new(None),
            #[cfg(test)]
            on_remove_files: Mutex::new(None),
            #[cfg(test)]
            on_marked: Mutex::new(None),
            #[cfg(test)]
            on_fork_piece: Mutex::new(None),
        })
    }

    /// Things that could not be done when the store was opened, e.g. restricting an existing database file
    /// to its owner. Empty when all went well. Every turn of a session in the store reports
    /// them in its result's `warnings`.
    pub fn warnings(&self) -> &[ish_data_plane::types::Warning] {
        &self.warnings
    }

    /// The file of the store, whatever way it was named; `None` for a store in memory.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The folder of the copies of files that the sessions changed: `<store file>.copies`. `None`
    /// when a store in memory cannot have one.
    pub(crate) fn copies(&self) -> Option<PathBuf> {
        let Some(path) = &self.path else {
            let made = self.temporary.get_or_init(|| {
                let mut folder = tempfile::Builder::new();
                folder.prefix("ish-session-files-").tempdir().ok()
            });
            return made.as_ref().map(|folder| folder.path().to_path_buf());
        };
        let mut file = path.clone().into_os_string();
        file.push(".copies");
        Some(PathBuf::from(file))
    }

    /// This store's connection. Another thread that uses it is waited for off the async worker.
    pub(super) fn connection(&self) -> MutexGuard<'_, Connection> {
        (self.conn.try_lock()).unwrap_or_else(|| off_the_worker(|| self.conn.lock()))
    }

    /// A transaction that has the write lock from its start.
    pub(super) fn begin_write<'a>(
        &self,
        conn: &'a Connection,
    ) -> rusqlite::Result<rusqlite::Transaction<'a>> {
        now_or_waiting(conn, BUSY_WAIT, || self.found_locked(), immediate)
    }

    /// A write found the store locked and is about to wait for it.
    fn found_locked(&self) {
        #[cfg(test)]
        if let Some(hook) = self.on_busy.lock().as_ref() {
            hook();
        }
    }

    /// Run `work` in a write transaction of its own, again when another process held the store.
    /// `flushed`: it is on the disk when this returns, with all that was written before.
    pub(crate) fn write<T>(
        &self,
        flushed: bool,
        work: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.write_unless(flushed, &|| None, work)
    }

    /// [`Self::write`] of a session that may be closing: `hurry` says so.
    pub(crate) fn write_unless<T>(
        &self,
        flushed: bool,
        hurry: &dyn Fn() -> Option<Duration>,
        mut work: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.retry_busy(hurry, |conn| {
            if flushed {
                conn.pragma_update(None, "synchronous", "FULL")?;
            }
            let written = immediate(conn).and_then(|tx| {
                let done = work(&tx)?;
                tx.commit().map(|()| done)
            });
            if flushed {
                conn.pragma_update(None, "synchronous", "NORMAL")?;
            }
            written
        })
    }

    pub(crate) fn read<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        work(&self.connection())
    }

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    pub fn create_session(&self, id: &str, state: &SessionState) -> Result<(), StoreError> {
        let now = Self::now_ms();
        let folders = self.folder_to_index(id, state);
        let conn = self.connection();
        let tx = self.begin_write(&conn)?;
        self.insert_session(&tx, id, state, now)?;
        self.index_row(&tx, id, state, now, &folders)?;
        tx.commit()?;
        Ok(())
    }

    /// The rows of a new session, but for its log and its place in the search index.
    pub(super) fn insert_session(
        &self,
        tx: &Connection,
        id: &str,
        state: &SessionState,
        now: i64,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO ui_sessions(id, created_ms, updated_ms, title, closed_reason, state_json) VALUES (?1,?2,?2,?3,?4,?5)",
            params![id, now, state.title, state.closed_reason, serde_json::to_string(state)?],
        )?;
        write_history(tx, id, state)?;
        write_archives(tx, id, state)?;
        super::queue::write_rows(tx, id, &state.queue)?;
        Ok(())
    }

    /// [`Self::create_session`] and the claim of `owner` on it, both or neither.
    pub(crate) fn create_session_owned(
        &self,
        id: &str,
        state: &SessionState,
        owner: &SessionOwner,
    ) -> Result<(), StoreError> {
        let now = Self::now_ms();
        let folders = self.folder_to_index(id, state);
        let conn = self.connection();
        let tx = self.begin_write(&conn)?;
        self.insert_session(&tx, id, state, now)?;
        self.index_row(&tx, id, state, now, &folders)?;
        tx.execute(
            "INSERT INTO ui_session_owners(session_id, host, pid, start_token, claimed_ms) VALUES (?1,?2,?3,?4,?5)",
            params![id, owner.host, owner.pid, owner.start_token, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Write the state of a session `host` owns ([`Self::claim`]); [`StoreError::NotOwner`] when
    /// it no longer does.
    pub fn save_state(&self, id: &str, state: &SessionState, host: &str) -> Result<(), StoreError> {
        self.save_state_unless(id, state, host, &|| None)
    }

    /// [`Self::save_state`] for a session that may be closing: `hurry` says so
    /// ([`Self::retry_busy`]).
    pub(crate) fn save_state_unless(
        &self,
        id: &str,
        state: &SessionState,
        host: &str,
        hurry: &dyn Fn() -> Option<Duration>,
    ) -> Result<(), StoreError> {
        self.commit_unless(id, host, hurry, Some(state), None, &[], &str::to_string)
    }

    /// Everything a step of a session leaves behind, in one transaction: the state with its
    /// conversation and what is kept for a project (when given), and the events that say so. All of
    /// it is stored, or none. `mask` hides the session's secrets in the text a search finds that no
    /// single event holds whole.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_unless(
        &self,
        id: &str,
        host: &str,
        hurry: &dyn Fn() -> Option<Duration>,
        state: Option<&SessionState>,
        folder: Option<&FolderWrite>,
        events: &[CoreEvent],
        mask: Mask,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        if let Some(hook) = state.and(self.on_save_state.lock().as_ref()) {
            hook();
        }
        let state = match state {
            Some(state) => {
                let folders = self.folder_to_index(id, state);
                Some((state, serde_json::to_string(state)?, folders))
            }
            None => None,
        };
        let payloads = events
            .iter()
            .map(|event| serde_json::to_string(&event.payload))
            .collect::<Result<Vec<_>, _>>()?;
        let mut as_seen = true;
        let owned = self.retry_busy(hurry, |conn| {
            let tx = immediate(conn)?;
            if let Some(folder) = folder {
                as_seen = folder.put(&tx)?;
                if !as_seen {
                    return Ok(false);
                }
            }
            if let Some((state, json, folders)) = &state {
                let now = Self::now_ms();
                let changed = tx.execute(
                    "UPDATE ui_sessions SET updated_ms=?2, title=?3, closed_reason=?4, state_json=?5 WHERE id=?1 AND EXISTS (SELECT 1 FROM ui_session_owners WHERE session_id=?1 AND host=?6)",
                    params![id, now, state.title, state.closed_reason, json, host],
                )?;
                if changed == 0 {
                    return Ok(false);
                }
                write_history(&tx, id, state)?;
                write_archives(&tx, id, state)?;
                super::queue::write_rows(&tx, id, &state.queue)?;
                let first = events.first().map_or(0, |event| event.sequence);
                crate::changes::write_rows(&tx, id, &state.checkpoint_writes.0, first)?;
                self.index_row(&tx, id, state, now, folders)?;
            }
            for (event, payload) in events.iter().zip(&payloads) {
                if insert_event(&tx, event, payload, host)? == 0 {
                    return Ok(false);
                }
                if super::search::is_indexed(&event.kind) {
                    self.index_event(&tx, event, mask)?;
                }
            }
            tx.commit()?;
            Ok(true)
        })?;
        match (as_seen, owned) {
            (false, _) => Err(StoreError::FolderChanged),
            (_, false) => Err(StoreError::NotOwner),
            _ => Ok(()),
        }
    }

    /// The state of a session; `None` also for one whose delete was begun.
    pub fn load_state(&self, id: &str) -> Result<Option<SessionState>, StoreError> {
        Self::load_state_on(&self.connection(), id)
    }

    /// [`Self::load_state`] for the delete of the session, which may have been begun before;
    /// `None` when at most a stub is left ([`Self::keep_stub`]).
    pub(crate) fn load_deleted(&self, id: &str) -> Result<Option<SessionState>, StoreError> {
        Self::load_row(&self.connection(), id, Rows::Deleted)
    }

    pub(super) fn load_state_on(
        conn: &Connection,
        id: &str,
    ) -> Result<Option<SessionState>, StoreError> {
        Self::load_row(conn, id, Rows::Kept)
    }

    fn load_row(
        conn: &Connection,
        id: &str,
        rows: Rows,
    ) -> Result<Option<SessionState>, StoreError> {
        // (a state names its mode, a stub has none)
        let row: Option<String> = conn
            .query_row(
                "SELECT state_json FROM ui_sessions WHERE id=?1 AND (closed_reason IS NOT 'deleted' OR (?2 AND json_type(state_json, '$.mode') IS NOT NULL))",
                params![id, rows == Rows::Deleted],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match row {
            Some(text) => {
                let mut saved: Value = serde_json::from_str(&text)?;
                if super::mcp::saved_specs::take_values(&mut saved)
                    && ish_storage::upgrade::keep_first_copy(conn).is_ok()
                {
                    // written before the values of MCP servers stopped being saved: they are
                    // taken out of the row now, with a copy of the database as it was
                    Self::rewrite_row(conn, id, &text, &saved);
                }
                let metered = saved.get("cost").is_some();
                let mut state: SessionState = serde_json::from_value(saved)?;
                if !metered && has_turns(conn, id)? {
                    // an older build did not count what its turns cost
                    state.cost.complete = false;
                }
                super::queue::read_rows(conn, id, &mut state.queue)?;
                read_archives(conn, id, &mut state.context_archives)?;
                if let Some((epoch, history)) = read_history(conn, id)? {
                    state.history_epoch = epoch;
                    let later = std::mem::replace(&mut state.history, history);
                    state.append_of_older_build(later);
                }
                Some(state)
            }
            None => None,
        })
    }

    /// What a delete needs of a state that [`Self::load_state`] cannot read: the jobs it can read,
    /// and what to say of those it cannot.
    pub(crate) fn jobs_of_unreadable(
        &self,
        id: &str,
    ) -> Result<(Vec<JobRecord>, Option<String>), StoreError> {
        let text: String = self.connection().query_row(
            "SELECT state_json FROM ui_sessions WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        let what = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(mut saved)) => match saved.remove("jobs") {
                None => return Ok((Vec::new(), None)),
                Some(Value::Array(rows)) => {
                    let all = rows.len();
                    let read = |row| serde_json::from_value(row).ok();
                    let jobs: Vec<JobRecord> = rows.into_iter().filter_map(read).collect();
                    let lost = all - jobs.len();
                    let what = format!("{lost} of its {all} background jobs");
                    return Ok((jobs, (lost > 0).then(|| unread_jobs(&what))));
                }
                Some(_) => "its background jobs",
            },
            _ => "its background jobs",
        };
        Ok((Vec::new(), Some(unread_jobs(what))))
    }

    /// Writes `state` (the row's own JSON, so that nothing this build does not know is lost)
    /// over the row it was read from, whose text was `read`. A row that changed
    /// since is left alone, so a state saved meanwhile is not replaced by an older one. A failure
    /// is not one of the read: the next open or read of the row tries again.
    fn rewrite_row(conn: &Connection, id: &str, read: &str, state: &Value) {
        let state = state.to_string();
        let _ = now_or_waiting(
            conn,
            BUSY_WAIT,
            || (),
            |conn| {
                conn.execute(
                    "UPDATE ui_sessions SET state_json=?2 WHERE id=?1 AND state_json=?3",
                    params![id, state, read],
                )
            },
        );
    }

    /// Whether session `id` is stored and agent `owner` made it, or an earlier version of ish that
    /// did not write down whose it was. Not one whose delete was begun.
    pub(crate) fn exists_for(&self, id: &str, owner: &str) -> Result<bool, StoreError> {
        let conn = self.connection();
        let found = conn.query_row(
            "SELECT 1 FROM ui_sessions WHERE id = ?1 AND closed_reason IS NOT 'deleted' AND CASE WHEN json_valid(state_json) THEN COALESCE(json_extract(state_json, '$.agent_name'), ?2) = ?2 ELSE 0 END",
            [id, owner],
            |_| Ok(()),
        );
        Ok(found.optional()?.is_some())
    }

    /// Whether a delete by agent `owner` can open session `id`: one that [`Self::exists_for`] finds,
    /// also when its delete was begun, but no stub ([`Self::keep_stub`]). A row that is not JSON
    /// does not say whose it is: whoever names it can delete it.
    pub(crate) fn deletable_for(&self, id: &str, owner: &str) -> Result<bool, StoreError> {
        let conn = self.connection();
        let found = conn.query_row(
            "SELECT 1 FROM ui_sessions WHERE id = ?1 AND CASE WHEN json_valid(state_json) THEN COALESCE(json_extract(state_json, '$.agent_name'), ?2) = ?2 AND (closed_reason IS NOT 'deleted' OR json_type(state_json, '$.mode') IS NOT NULL) ELSE 1 END",
            [id, owner],
            |_| Ok(()),
        );
        Ok(found.optional()?.is_some())
    }

    /// Whether there is a session `id`: not one whose delete was begun.
    pub fn exists(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT 1 FROM ui_sessions WHERE id=?1 AND closed_reason IS NOT 'deleted'",
                [id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Run a write, trying again while another process holds the store locked: a lock is no
    /// reason to end a session. It gives up after [`BUSY_LIMIT`] in all (the wait for this
    /// process's own connection included, but the first try always waits its whole step). Once
    /// the session is closing `hurry` gives the wait of the one try that is left, so a close is
    /// not held up. Any other error is returned at once.
    ///
    /// The first of all tries does not wait. The others do, off the async worker, so `write` can
    /// run again after a try that found the store locked.
    ///
    /// The caller's locks are held for that long: whoever writes while it holds a session's
    /// turn slot keeps `cancel` waiting as long as the write.
    fn retry_busy<T>(
        &self,
        hurry: &dyn Fn() -> Option<Duration>,
        mut write: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if let Some(conn) = self.conn.try_lock() {
            conn.busy_timeout(Duration::ZERO)?;
            let outcome = write(&conn);
            conn.busy_timeout(BUSY_WAIT)?;
            if !outcome.as_ref().is_err_and(is_busy) {
                return outcome;
            }
        }
        off_the_worker(|| self.retry_waiting(hurry, write))
    }

    /// The tries of [`Self::retry_busy`] that wait.
    fn retry_waiting<T>(
        &self,
        hurry: &dyn Fn() -> Option<Duration>,
        mut write: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let started = Instant::now();
        let limit = Duration::from_millis(self.busy_limit_ms.load(Ordering::Relaxed));
        let mut first = true;
        loop {
            let conn = self.conn.lock();
            let only = hurry();
            let step = only.unwrap_or_else(|| {
                Duration::from_millis(self.busy_step_ms.load(Ordering::Relaxed))
            });
            let wait = if first {
                step
            } else {
                step.min(limit.saturating_sub(started.elapsed()))
            };
            first = false;
            conn.busy_timeout(wait)?;
            let outcome = write(&conn);
            conn.busy_timeout(BUSY_WAIT)?;
            drop(conn);
            match outcome {
                Err(error) if is_busy(&error) => {
                    self.found_locked();
                    if only.is_some() || started.elapsed() >= limit {
                        return Err(error);
                    }
                }
                other => return other,
            }
        }
    }

    /// Set the wait of one try (tests: a short one).
    #[cfg(test)]
    pub(crate) fn set_busy_step(&self, step: Duration) {
        self.busy_step_ms
            .store(step.as_millis() as u64, Ordering::Relaxed);
    }

    /// Set the limit of one write (tests: a short one).
    #[cfg(test)]
    pub(crate) fn set_busy_limit(&self, limit: Duration) {
        self.busy_limit_ms
            .store(limit.as_millis() as u64, Ordering::Relaxed);
    }

    /// Run `work` while this store's connection is in use (tests).
    #[cfg(test)]
    pub(crate) fn with_connection_busy(&self, work: impl FnOnce()) {
        let _conn = self.conn.lock();
        work();
    }

    fn written(changed: usize) -> Result<(), StoreError> {
        if changed == 0 {
            return Err(StoreError::NotOwner);
        }
        Ok(())
    }

    /// Append an event of a session `host` owns; [`StoreError::NotOwner`] when it no longer does.
    pub fn append_event(&self, event: &CoreEvent, host: &str) -> Result<(), StoreError> {
        self.append_event_unless(event, host, &|| None, &str::to_string)
    }

    /// [`Self::append_event`] for a session that may be closing: `hurry` says so.
    pub(crate) fn append_event_unless(
        &self,
        event: &CoreEvent,
        host: &str,
        hurry: &dyn Fn() -> Option<Duration>,
        mask: Mask,
    ) -> Result<(), StoreError> {
        // most events (a chunk of a reply) are one statement of their own
        if super::search::is_indexed(&event.kind) {
            let events = std::slice::from_ref(event);
            return self.commit_unless(&event.session_id, host, hurry, None, None, events, mask);
        }
        let payload = serde_json::to_string(&event.payload)?;
        let changed = self.retry_busy(hurry, |conn| insert_event(conn, event, &payload, host))?;
        Self::written(changed)
    }

    /// Events with `sequence > after`, in order (at most `limit`).
    pub fn events_after(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<CoreEvent>, StoreError> {
        Self::events_after_on(&self.connection(), id, after, limit)
    }

    pub(super) fn events_after_on(
        conn: &Connection,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<CoreEvent>, StoreError> {
        let mut statement = conn.prepare_cached(
            "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3",
        )?;
        // an `after` or `limit` beyond SQLite's integers is past every row, not a negative number
        let (after, limit) = (sql_integer(after), sql_integer(limit as u64));
        let mut rows = statement.query(params![id, after, limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Self::event_of(id, row)?.0);
        }
        #[cfg(test)]
        LARGEST_READ.with(|largest| largest.set(largest.get().max(out.len())));
        Ok(out)
    }

    /// The event of a row (its columns as [`Self::events_after_on`] selects them), and the bytes
    /// its payload takes in the store.
    pub(super) fn event_of(
        id: &str,
        row: &rusqlite::Row<'_>,
    ) -> Result<(CoreEvent, usize), StoreError> {
        let payload: String = row.get(3)?;
        let event = CoreEvent {
            event_id: row.get(1)?,
            session_id: id.to_string(),
            sequence: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
            kind: row.get(2)?,
            payload: serde_json::from_str(&payload)?,
            time_ms: row.get(4)?,
            parent_tool_call_id: row.get(5)?,
            child_sequence: row.get::<_, Option<i64>>(6)?.map(|c| c as u64),
        };
        Ok((event, payload.len()))
    }

    /// The sequence of the last event of `kind` in the log of `id`.
    pub fn last_sequence_of(&self, id: &str, kind: &str) -> Result<Option<u64>, StoreError> {
        self.last_sequence_up_to(id, kind, u64::MAX)
    }

    /// [`Self::last_sequence_of`] among the events up to `last`.
    pub(crate) fn last_sequence_up_to(
        &self,
        id: &str,
        kind: &str,
        last: u64,
    ) -> Result<Option<u64>, StoreError> {
        let value: Option<i64> = self.connection()
            .query_row(
                "SELECT MAX(sequence) FROM ui_events WHERE session_id=?1 AND kind=?2 AND sequence<=?3",
                params![id, kind, sql_integer(last)],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(value.and_then(|value| u64::try_from(value).ok()))
    }

    pub fn last_sequence(&self, id: &str) -> Result<u64, StoreError> {
        Self::last_sequence_on(&self.connection(), id)
    }

    pub(super) fn last_sequence_on(conn: &Connection, id: &str) -> Result<u64, StoreError> {
        let value: Option<i64> = conn
            .query_row(
                "SELECT MAX(sequence) FROM ui_events WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(u64::try_from(value.unwrap_or(0)).unwrap_or(0))
    }

    /// The background logs of the jobs of up to `limit` sessions, those whose ids come after `after`;
    /// with the last of these ids, when there may be more. A row that cannot be read is passed over.
    pub(crate) fn job_logs(
        &self,
        after: &str,
        limit: usize,
    ) -> Result<(Vec<PathBuf>, Option<String>), StoreError> {
        let conn = self.connection();
        let mut statement = conn.prepare_cached(
            "SELECT id, CASE WHEN instr(state_json, '\"log_path\"') > 0 AND json_valid(state_json) \
             THEN json_extract(state_json, '$.jobs') END \
             FROM ui_sessions WHERE id>?1 ORDER BY id LIMIT ?2",
        )?;
        let mut rows = statement.query(params![after, sql_integer(limit as u64)])?;
        let mut logs = Vec::new();
        let mut last = None;
        let mut read = 0;
        while let Some(row) = rows.next()? {
            read += 1;
            last = Some(row.get(0)?);
            let jobs = (row.get::<_, Option<String>>(1)?)
                .and_then(|jobs| serde_json::from_str::<Value>(&jobs).ok())
                .unwrap_or_default();
            let jobs = jobs.as_array().into_iter().flatten();
            let of_session: BTreeSet<_> = jobs
                .filter_map(|job| job["log_path"].as_str().map(PathBuf::from))
                .collect();
            logs.extend(of_session);
        }
        Ok((logs, last.filter(|_| read == limit)))
    }

    /// The jobs of a session that was closed as deleted, of which something is left: the whole session, or
    /// what [`Self::keep_stub`] left. With them, what to say of those that cannot be read.
    #[allow(clippy::type_complexity)]
    pub(crate) fn deleted_jobs(
        &self,
        id: &str,
    ) -> Result<Option<(Vec<JobRecord>, Option<String>)>, StoreError> {
        let begun = self
            .connection()
            .query_row(
                "SELECT 1 FROM ui_sessions WHERE id=?1 AND closed_reason=?2",
                [id, DELETED],
                |_| Ok(()),
            )
            .optional()?;
        begun.map(|()| self.jobs_of_unreadable(id)).transpose()
    }

    /// Remove a session like [`Self::delete`], or like [`Self::delete_record`] when it is `draining`, but
    /// for a stub that names `jobs`: what could not be removed yet. The stub is a row closed as deleted
    /// whose state holds these alone.
    pub(crate) fn keep_stub(
        &self,
        id: &str,
        host: &str,
        jobs: &[JobRecord],
        draining: bool,
    ) -> Result<(), StoreError> {
        let stub = serde_json::json!({ "jobs": jobs }).to_string();
        self.removal(id, host, |tx| {
            remove_rows(tx, id)?;
            self.unindex(tx, id)?;
            tx.execute(
                "UPDATE ui_sessions SET title=NULL, closed_reason=?2, state_json=?3 WHERE id=?1",
                [id, DELETED, &stub],
            )?;
            if !draining {
                tx.execute("DELETE FROM ui_events WHERE session_id=?1", [id])?;
                tx.execute("DELETE FROM ui_session_owners WHERE session_id=?1", [id])?;
            }
            Ok(())
        })
    }

    /// Every session of the store, whichever agent made it.
    #[cfg(test)]
    pub fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT s.id, s.created_ms, s.updated_ms, s.title, s.closed_reason, COALESCE((SELECT MAX(sequence) FROM ui_events e WHERE e.session_id = s.id), 0) FROM ui_sessions s WHERE s.closed_reason IS NOT 'deleted' ORDER BY s.updated_ms DESC, s.id",
        )?;
        let rows = statement.query_map([], summary_of_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// At most `limit` sessions agent `owner` made, the most recently used first, behind the one
    /// `after` names (its `updated_ms` and id), and whether there are more. A row that is not JSON
    /// is nobody's, and is left out.
    pub(crate) fn listed(
        &self,
        owner: &str,
        cwd: Option<&str>,
        after: Option<(i64, &str)>,
        limit: u64,
    ) -> Result<(Vec<ListedRow>, bool), StoreError> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT s.id, s.created_ms, s.updated_ms, s.title, s.closed_reason, COALESCE((SELECT MAX(sequence) FROM ui_events e WHERE e.session_id = s.id), 0), CASE json_type(s.state_json, '$.cwd') WHEN 'text' THEN json_extract(s.state_json, '$.cwd') END, CASE json_type(s.state_json, '$.folders') WHEN 'array' THEN json_extract(s.state_json, '$.folders') END FROM ui_sessions s WHERE CASE WHEN json_valid(s.state_json) THEN json_extract(s.state_json, '$.agent_name') = ?1 AND (?2 IS NULL OR json_extract(s.state_json, '$.cwd') = ?2) ELSE 0 END AND s.closed_reason IS NOT 'deleted' AND (?3 IS NULL OR s.updated_ms < ?3 OR (s.updated_ms = ?3 AND s.id > ?4)) ORDER BY s.updated_ms DESC, s.id LIMIT ?5",
        )?;
        let (ms, id) = after.unzip();
        let rows = statement.query_map(
            params![owner, cwd, ms, id, sql_integer(limit.saturating_add(1))],
            |r| {
                let folders: Option<String> = r.get(7)?;
                Ok(ListedRow {
                    summary: summary_of_row(r)?,
                    cwd: r.get(6)?,
                    folders: folders
                        .and_then(|text| serde_json::from_str(&text).ok())
                        .unwrap_or_default(),
                })
            },
        )?;
        let mut rows = rows.collect::<Result<Vec<_>, _>>()?;
        let more = rows.len() as u64 > limit;
        rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok((rows, more))
    }

    pub fn summary(&self, id: &str) -> Result<Option<SessionSummary>, StoreError> {
        Ok(self.connection()
            .query_row(
                "SELECT id, created_ms, updated_ms, title, closed_reason, COALESCE((SELECT MAX(sequence) FROM ui_events WHERE session_id=?1), 0) FROM ui_sessions WHERE id=?1 AND closed_reason IS NOT 'deleted'",
                [id],
                summary_of_row,
            )
            .optional()?)
    }

    /// The transaction that removes session `id` for `host`, holding the write lock from before
    /// the owner is looked at. A session without an owner row may be removed.
    fn removal(
        &self,
        id: &str,
        host: &str,
        remove: impl Fn(&Connection) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        if let Some(hook) = self.on_delete.lock().as_ref() {
            hook();
        }
        let mut refused = Ok(());
        let done = self.retry_busy(&|| None, |conn| {
            match Self::removed(conn, id, host, &remove) {
                Err(StoreError::Sql(error)) => return Err(error),
                other => refused = other,
            }
            Ok(())
        });
        done?;
        refused
    }

    fn removed(
        conn: &Connection,
        id: &str,
        host: &str,
        remove: impl Fn(&Connection) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let tx = immediate(conn)?;
        let others: i64 = tx.query_row(
            "SELECT COUNT(*) FROM ui_session_owners WHERE session_id=?1 AND host<>?2",
            params![id, host],
            |row| row.get(0),
        )?;
        if others != 0 {
            return Err(StoreError::NotOwner);
        }
        remove(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Say in the row of session `id` that its delete was begun, when the close could not.
    pub(crate) fn begin_delete(&self, id: &str, host: &str) -> Result<(), StoreError> {
        let changed = self.retry_busy(&|| None, |conn| {
            conn.execute(
                "UPDATE ui_sessions SET closed_reason=?2, \
                 state_json=CASE WHEN json_valid(state_json) \
                 THEN json_set(state_json, '$.closed_reason', ?2) ELSE state_json END \
                 WHERE id=?1 AND EXISTS \
                 (SELECT 1 FROM ui_session_owners WHERE session_id=?1 AND host=?3)",
                [id, DELETED, host],
            )
        })?;
        if changed == 0 {
            return Err(StoreError::NotOwner);
        }
        Ok(())
    }

    /// Remove a session: its log, its state and its owner, all or nothing.
    /// [`StoreError::NotOwner`] when a host other than `host` owns it: nothing is removed.
    pub fn delete(&self, id: &str, host: &str) -> Result<(), StoreError> {
        self.removal(id, host, |tx| {
            tx.execute("DELETE FROM ui_events WHERE session_id=?1", [id])?;
            remove_rows(tx, id)?;
            self.unindex(tx, id)?;
            tx.execute("DELETE FROM ui_sessions WHERE id=?1", [id])?;
            tx.execute("DELETE FROM ui_session_owners WHERE session_id=?1", [id])?;
            Ok(())
        })
    }

    /// Remove a session's state: the session is gone (not found, not listed). Its log stays for the
    /// readers still draining it, and so does its owner, whose row says that the delete is not done
    /// ([`Self::unfinished_deletes`]), until [`Self::delete_events`].
    pub fn delete_record(&self, id: &str, host: &str) -> Result<(), StoreError> {
        self.removal(id, host, |tx| {
            remove_rows(tx, id)?;
            self.unindex(tx, id)?;
            tx.execute("DELETE FROM ui_sessions WHERE id=?1", [id])?;
            Ok(())
        })
    }

    /// The sessions whose delete was begun and is not done: closed as deleted, or with a log or an
    /// owner and no record.
    pub(crate) fn unfinished_deletes(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.connection();
        // from one session's log to the next by the key, not over every event
        let mut statement = conn.prepare(
            "WITH RECURSIVE logs(id) AS (SELECT MIN(session_id) FROM ui_events UNION ALL \
             SELECT (SELECT MIN(session_id) FROM ui_events WHERE session_id > logs.id) FROM logs \
             WHERE logs.id IS NOT NULL) \
             SELECT id FROM ui_sessions WHERE closed_reason='deleted' UNION \
             SELECT id FROM logs WHERE id IS NOT NULL AND id NOT IN (SELECT id FROM ui_sessions) \
             UNION SELECT session_id FROM ui_session_owners \
             WHERE session_id NOT IN (SELECT id FROM ui_sessions)",
        )?;
        let ids = statement.query_map([], |row| row.get(0))?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    /// The results of the calls that ended in the last turn of `id`, by call id (those of its
    /// subagents left out). With `settled`, not those of the calls that were cancelled or
    /// interrupted: such a call may have run.
    pub(crate) fn results_of_last_turn(
        &self,
        id: &str,
        settled: bool,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let conn = self.connection();
        let mut ends = conn.prepare(
            "SELECT payload_json FROM ui_events WHERE session_id=?1 AND kind=?2 AND parent_tool_call_id IS NULL AND sequence > (SELECT MAX(sequence) FROM ui_events WHERE session_id=?1 AND kind=?3) ORDER BY sequence",
        )?;
        let ends = ends.query_map([id, kind::TOOL_END, kind::TURN_START], |row| {
            row.get::<_, String>(0)
        })?;
        let mut results = BTreeMap::new();
        for end in ends {
            let end: Value = serde_json::from_str(&end?)?;
            if settled && (end["status"] == "cancelled" || end["status"] == "interrupted") {
                continue;
            }
            let result = match &end["result"] {
                Value::Null => continue,
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            results.insert(end["id"].as_str().unwrap_or_default().to_string(), result);
        }
        Ok(results)
    }

    /// Remove the log and the owner of a session whose record is gone ([`Self::delete_record`]) or
    /// is a stub, and all other rows left under its id, as by a copy that was never finished.
    /// Nothing is removed of a session that has a record: a copy can be stored between a finisher
    /// finding only its pieces and removing them.
    pub fn delete_events(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.connection();
        let tx = self.begin_write(&conn)?;
        let stored = "SELECT EXISTS(SELECT 1 FROM ui_sessions WHERE id=?1 AND closed_reason IS NOT 'deleted')";
        if tx.query_row(stored, [id], |row| row.get(0))? {
            return Ok(());
        }
        tx.execute("DELETE FROM ui_events WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM ui_session_owners WHERE session_id=?1", [id])?;
        remove_rows(&tx, id)?;
        self.unindex(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Take session `id` for `owner`, who has it live from now on. `Ok(Some(holder))`: another
    /// owner holds it and `runs` says that owner still runs; nothing changed. An owner that no
    /// longer runs (its process ended without closing the session) is replaced.
    pub fn claim(
        &self,
        id: &str,
        owner: &SessionOwner,
        runs: impl Fn(&SessionOwner) -> bool,
    ) -> Result<Option<SessionOwner>, StoreError> {
        let conn = self.connection();
        // the write lock is taken first: two processes that claim at once do so one after the other
        let tx = self.begin_write(&conn)?;
        let holder: Option<SessionOwner> = tx
            .query_row(
                "SELECT host, pid, start_token FROM ui_session_owners WHERE session_id=?1",
                [id],
                |r| {
                    Ok(SessionOwner {
                        host: r.get(0)?,
                        pid: r.get(1)?,
                        start_token: r.get(2)?,
                    })
                },
            )
            .optional()?;
        if let Some(holder) = holder.filter(|holder| holder != owner && runs(holder)) {
            return Ok(Some(holder));
        }
        tx.execute(
            "INSERT OR REPLACE INTO ui_session_owners(session_id, host, pid, start_token, claimed_ms) VALUES (?1,?2,?3,?4,?5)",
            params![id, owner.host, owner.pid, owner.start_token, Self::now_ms()],
        )?;
        tx.commit()?;
        Ok(None)
    }

    /// The owner recorded for session `id`.
    pub(crate) fn holder(&self, id: &str) -> Result<Option<SessionOwner>, StoreError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT host, pid, start_token FROM ui_session_owners WHERE session_id=?1",
                [id],
                |r| {
                    Ok(SessionOwner {
                        host: r.get(0)?,
                        pid: r.get(1)?,
                        start_token: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Give session `id` back, if `owner` holds it.
    pub fn release(&self, id: &str, owner: &SessionOwner) -> Result<(), StoreError> {
        self.release_unless(id, owner, &|| None)
    }

    /// [`Self::release`] that waits as `hurry` says.
    pub(crate) fn release_unless(
        &self,
        id: &str,
        owner: &SessionOwner,
        hurry: &dyn Fn() -> Option<Duration>,
    ) -> Result<(), StoreError> {
        self.write_unless(false, hurry, |conn| {
            conn.execute(
                "DELETE FROM ui_session_owners WHERE session_id=?1 AND host=?2 AND pid=?3",
                params![id, owner.host, owner.pid],
            )
        })?;
        Ok(())
    }

    /// The whole log of a session.
    #[cfg(test)]
    pub(crate) fn all_events(&self, id: &str) -> Result<Vec<CoreEvent>, StoreError> {
        self.events_after(id, 0, usize::MAX)
    }

    /// The rows of the archives of session `id`.
    #[cfg(test)]
    pub(crate) fn archives(&self, id: &str) -> BTreeMap<String, Arc<str>> {
        let conn = self.connection();
        let mut select = conn
            .prepare("SELECT archive_key, text FROM ui_archives WHERE session_id=?1")
            .unwrap();
        let rows = select.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)));
        rows.unwrap().collect::<Result<_, _>>().unwrap()
    }

    /// Run SQL on the store's connection (a trigger that makes a write fail).
    #[cfg(test)]
    pub(crate) fn execute_batch(&self, sql: &str) {
        self.connection().execute_batch(sql).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::super::fork::{Copied, ForkPoint, FORK_PAGE};
    use super::*;

    /// Write as the owner of the session, claiming it first.
    trait Owned {
        fn append(&self, event: &CoreEvent) -> Result<(), StoreError>;
    }

    impl Owned for SessionStore {
        fn append(&self, event: &CoreEvent) -> Result<(), StoreError> {
            self.claim(&event.session_id, &owner(), |_| false)?;
            self.append_event(event, &owner().host)
        }
    }

    fn owner() -> SessionOwner {
        SessionOwner {
            host: "test".into(),
            pid: 1,
            start_token: None,
        }
    }
    use serde_json::json;
    use std::sync::Arc;

    /// A row of a release that saved the values of MCP servers, and the state it was read as.
    fn row_with_values(store: &SessionStore, id: &str) -> String {
        store.create_session(id, &SessionState::default()).unwrap();
        let mut saved = serde_json::to_value(SessionState::default()).unwrap();
        saved["mcp_servers"] = json!([{"name": "docs", "transport": "http", "url": "http://docs",
            "headers": [{"name": "Authorization", "value": "Bearer old-token"}]}]);
        let text = saved.to_string();
        store
            .conn
            .lock()
            .execute(
                "UPDATE ui_sessions SET state_json=?2 WHERE id=?1",
                params![id, text],
            )
            .unwrap();
        text
    }

    /// Taking the values out of a row that is read is not what the read is for: a session in a
    /// database that cannot be written still loads.
    #[test]
    fn an_old_row_loads_from_a_database_that_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        row_with_values(&SessionStore::open(&path).unwrap(), "old");
        let conn =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let store = SessionStore::init(conn, Some(path.clone())).unwrap();
        let state = store.load_state("old").unwrap().unwrap();
        assert_eq!(state.mcp_servers[0].headers[0].name, "Authorization");
    }

    /// The values are taken out of the row that was read, not out of a newer one: a state that
    /// was saved in the meantime (by another process) is not replaced by the older one.
    #[test]
    fn taking_values_out_of_a_row_does_not_replace_a_state_saved_meanwhile() {
        let store = SessionStore::open_in_memory().unwrap();
        let read = row_with_values(&store, "old");
        let state = store.load_state("old").unwrap().unwrap();
        let newer = SessionState {
            title: Some("saved meanwhile".into()),
            ..Default::default()
        };
        store.claim("old", &owner(), |_| false).unwrap();
        store.save_state("old", &newer, &owner().host).unwrap();
        let state = serde_json::to_value(&state).unwrap();
        SessionStore::rewrite_row(&store.conn.lock(), "old", &read, &state);
        assert_eq!(
            store.load_state("old").unwrap().unwrap().title.as_deref(),
            Some("saved meanwhile")
        );
    }

    /// Taking the values out of a row changes nothing else in it, members that this build does
    /// not know included.
    #[test]
    fn taking_values_out_of_a_row_keeps_the_members_it_does_not_know() {
        let store = SessionStore::open_in_memory().unwrap();
        let read = row_with_values(&store, "old");
        let mut row: Value = serde_json::from_str(&read).unwrap();
        row["owner"] = json!("someone");
        store
            .conn
            .lock()
            .execute("UPDATE ui_sessions SET state_json=?1", [row.to_string()])
            .unwrap();
        store.load_state("old").unwrap().unwrap();
        let saved: String = store
            .conn
            .lock()
            .query_row("SELECT state_json FROM ui_sessions", [], |r| r.get(0))
            .unwrap();
        assert!(!saved.contains("old-token"), "{saved}");
        assert!(saved.contains("\"owner\":\"someone\""), "{saved}");
    }

    /// Erasing old values is not what the open is for: another process that is writing at that
    /// moment delays it to a later open, with a warning, and the store opens.
    #[test]
    fn a_database_another_process_is_writing_opens_and_is_erased_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        row_with_values(&SessionStore::open(&path).unwrap(), "old");
        let other = Connection::open(&path).unwrap();
        other
            .execute_batch("DELETE FROM ui_store_marks; BEGIN IMMEDIATE")
            .unwrap();

        let store = SessionStore::open(&path).unwrap();
        assert!(
            store
                .warnings()
                .iter()
                .any(|w| w.message.contains("may still be")),
            "{:?}",
            store.warnings()
        );
        drop(store);
        other.execute_batch("COMMIT").unwrap();

        let store = SessionStore::open(&path).unwrap();
        assert!(store.warnings().is_empty());
        let saved: String = other
            .query_row("SELECT state_json FROM ui_sessions", [], |r| r.get(0))
            .unwrap();
        assert!(!saved.contains("old-token"), "{saved}");
    }

    /// A 0.2.0 database that cannot be written still opens for reading: nothing the erase of
    /// old values needs is part of what opening requires.
    #[test]
    fn a_database_of_an_earlier_release_that_cannot_be_written_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        row_with_values(&SessionStore::open(&path).unwrap(), "old");
        Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE ui_store_marks")
            .unwrap();
        let conn =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let store = SessionStore::init(conn, Some(path.clone())).unwrap();
        assert!(!store.warnings().is_empty());
        assert!(store.load_state("old").unwrap().is_some());
    }

    #[test]
    fn a_fork_copies_a_log_longer_than_its_page() {
        let store = SessionStore::open_in_memory().unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        let count = FORK_PAGE as u64 * 2 + 7;
        for sequence in 1..=count {
            store.append(&event("s1", sequence, "a")).unwrap();
        }
        assert_eq!(
            store.fork("s1", "s2", ForkPoint::Whole).unwrap(),
            Copied::Made
        );
        let mut copy = store.all_events("s2").unwrap();
        assert_eq!(copy.pop().unwrap().kind, "session_forked");
        let sequences: Vec<u64> = copy.iter().map(|e| e.sequence).collect();
        assert_eq!(sequences, (1..=count).collect::<Vec<_>>());
        assert!(copy
            .iter()
            .all(|e| e.event_id == CoreEvent::event_id_for("s2", e.sequence)
                && e.payload == json!({"n": e.sequence})));
        assert_eq!(copy[1].child_sequence, Some(7));
    }

    #[test]
    fn a_session_has_one_owner_until_it_is_released_or_its_owner_no_longer_runs() {
        let store = SessionStore::open_in_memory().unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        let owner = |host: &str, pid: i64| SessionOwner {
            host: host.into(),
            pid,
            start_token: Some("t".into()),
        };
        let (first, second) = (owner("a", 1), owner("b", 2));
        let runs = |_: &SessionOwner| true;
        assert_eq!(store.claim("s1", &first, runs).unwrap(), None);
        // its own again
        assert_eq!(store.claim("s1", &first, runs).unwrap(), None);
        assert_eq!(
            store.claim("s1", &second, runs).unwrap(),
            Some(first.clone())
        );
        // another owner's release changes nothing
        store.release("s1", &second).unwrap();
        assert_eq!(
            store.claim("s1", &second, runs).unwrap(),
            Some(first.clone())
        );
        store.release("s1", &first).unwrap();
        assert_eq!(store.claim("s1", &second, runs).unwrap(), None);
        // an owner that no longer runs is replaced
        assert_eq!(store.claim("s1", &first, |_| false).unwrap(), None);
        assert_eq!(store.claim("s1", &second, runs).unwrap(), Some(first));
        // a deleted session has no owner left
        assert!(store.delete("s1", "b").is_err());
        store.delete("s1", "a").unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        assert_eq!(store.claim("s1", &second, runs).unwrap(), None);
    }

    #[test]
    fn a_delete_that_fails_half_way_removes_nothing() {
        let store = SessionStore::open_in_memory().unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        store.append(&event("s1", 1, "a")).unwrap();
        // the log goes first, the session last: the session's delete fails
        store.execute_batch(
            "CREATE TRIGGER keep BEFORE DELETE ON ui_sessions \
             BEGIN SELECT RAISE(ABORT, 'kept'); END;",
        );
        assert!(store.delete("s1", "test").is_err());
        assert_eq!(store.all_events("s1").unwrap().len(), 1);
        assert!(store.exists("s1").unwrap());
        assert!(store.delete_record("s1", "test").is_err());
        store.execute_batch("DROP TRIGGER keep;");
        // the record alone: the log stays for its readers until it is removed
        store.delete_record("s1", "test").unwrap();
        assert!(!store.exists("s1").unwrap());
        assert_eq!(store.all_events("s1").unwrap().len(), 1);
        store.delete_events("s1").unwrap();
        assert!(store.all_events("s1").unwrap().is_empty());
    }

    /// Several processes open a store of an earlier build at one moment: one raises its version,
    /// the others find it raised, and each can use it.
    #[test]
    fn a_store_whose_version_another_raises_meanwhile_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        SessionStore::open(&path)
            .unwrap()
            .create_session("old", &SessionState::default())
            .unwrap();
        let first = Connection::open(&path).unwrap();
        // as before: neither the version nor a table of it
        first
            .execute_batch("DROP TABLE ui_history; PRAGMA user_version=0; BEGIN IMMEDIATE")
            .unwrap();
        let (about, opening) = std::sync::mpsc::channel();
        let others: Vec<_> = (0..4)
            .map(|_| {
                let (path, about) = (path.clone(), about.clone());
                std::thread::spawn(move || {
                    about.send(()).unwrap();
                    let store = SessionStore::open(&path).unwrap();
                    store.load_state("old").unwrap().is_some()
                })
            })
            .collect();
        for _ in 0..4 {
            opening.recv().unwrap();
        }
        first.execute_batch(SCHEMA).unwrap();
        first
            .execute_batch("PRAGMA user_version=1; COMMIT")
            .unwrap();
        for other in others {
            assert!(other.join().unwrap());
        }
        let version: i64 = first
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, VERSION);
    }

    #[test]
    fn a_store_of_this_version_without_one_of_its_tables_says_so_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        drop(SessionStore::open(&path).unwrap());
        let other = Connection::open(&path).unwrap();
        other.execute_batch("DROP TABLE ui_archives").unwrap();
        let error = SessionStore::open(&path)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("lacks tables of it (ui_archives)"),
            "{error}"
        );
        assert_eq!(
            schema_tables().count(),
            SCHEMA.matches("CREATE TABLE").count()
        );
    }

    /// An `after` beyond SQLite's integers is past every event, not before the first one.
    #[test]
    fn events_after_a_sequence_beyond_the_stores_integers_are_none() {
        let store = SessionStore::open_in_memory().unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        store.append(&event("s1", 1, "a")).unwrap();
        for after in [u64::MAX, i64::MAX as u64 + 1, i64::MAX as u64] {
            assert!(store.events_after("s1", after, 10).unwrap().is_empty());
        }
        assert_eq!(store.events_after("s1", 0, usize::MAX).unwrap().len(), 1);
    }

    fn event(session: &str, sequence: u64, kind: &str) -> CoreEvent {
        CoreEvent {
            event_id: CoreEvent::event_id_for(session, sequence),
            session_id: session.into(),
            sequence,
            kind: kind.into(),
            payload: json!({"n": sequence}),
            time_ms: 5,
            parent_tool_call_id: (sequence == 2).then(|| "p".to_string()),
            child_sequence: (sequence == 2).then_some(7),
        }
    }

    #[cfg(unix)]
    mod privacy {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Mutex as StdMutex;

        static UMASK: StdMutex<()> = StdMutex::new(());

        fn mode(path: &std::path::Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        /// Umask 022 (what most users have) while alive; restored on drop, also when the test panics.
        /// The umask is process-wide, so the tests that set it run one at a time.
        struct Umask022 {
            old: libc::mode_t,
            _lock: std::sync::MutexGuard<'static, ()>,
        }

        impl Umask022 {
            fn set() -> Self {
                let lock = UMASK.lock().unwrap_or_else(|e| e.into_inner());
                let old = unsafe { libc::umask(0o022) };
                Self { old, _lock: lock }
            }
        }

        impl Drop for Umask022 {
            fn drop(&mut self) {
                unsafe { libc::umask(self.old) };
            }
        }

        fn under_umask_022(body: impl FnOnce()) {
            let _umask = Umask022::set();
            body();
        }

        fn write_some(store: &SessionStore) {
            store
                .create_session("s1", &SessionState::default())
                .unwrap();
            store.append(&event("s1", 1, "token")).unwrap();
        }

        #[test]
        fn new_store_is_owner_only_including_wal_and_shm() {
            under_umask_022(|| {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("data").join("ish").join("sessions.db");
                let store = SessionStore::open(&path).unwrap();
                write_some(&store);
                // Checked while the connection is open, when -wal and -shm exist.
                assert_eq!(mode(&path), 0o600);
                assert_eq!(mode(&root.path().join("data/ish/sessions.db-wal")), 0o600);
                assert_eq!(mode(&root.path().join("data/ish/sessions.db-shm")), 0o600);
                assert_eq!(mode(path.parent().unwrap()), 0o700);
            });
        }

        #[test]
        fn existing_database_is_tightened_and_existing_folder_is_left_alone() {
            under_umask_022(|| {
                let root = tempfile::tempdir().unwrap();
                // A user's project folder: ish must not change it.
                let folder = root.path().join("project");
                std::fs::create_dir(&folder).unwrap();
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
                let path = folder.join("sessions.db");
                // A database from an earlier version, still open elsewhere (so its -wal and -shm exist):
                // world-readable.
                let earlier = SessionStore::open(&path).unwrap();
                write_some(&earlier);
                for suffix in ["", "-wal", "-shm"] {
                    let file = folder.join(format!("sessions.db{suffix}"));
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                }
                let _store = SessionStore::open(&path).unwrap();
                for suffix in ["", "-wal", "-shm"] {
                    let file = folder.join(format!("sessions.db{suffix}"));
                    assert_eq!(mode(&file), 0o600, "sessions.db{suffix}");
                }
                assert_eq!(mode(&folder), 0o755, "an existing folder keeps its mode");
            });
        }
    }

    #[test]
    fn events_state_and_list_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("sessions.db");
        let store = SessionStore::open(&path).unwrap();
        let mut state = SessionState::default();
        state.folders.push("/extra".into());
        store.create_session("s1", &state).unwrap();
        for n in 1..=3 {
            store.append(&event("s1", n, "token")).unwrap();
        }
        drop(store);
        let store = SessionStore::open(&path).unwrap();
        assert_eq!(store.load_state("s1").unwrap().unwrap(), state);
        assert_eq!(store.last_sequence("s1").unwrap(), 3);
        let tail = store.events_after("s1", 1, 10).unwrap();
        assert_eq!(
            tail.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(tail[0].parent_tool_call_id.as_deref(), Some("p"));
        assert_eq!(tail[0].child_sequence, Some(7));
        assert_eq!(store.list().unwrap()[0].last_sequence, 3);
        assert_eq!(
            store.fork("s1", "s2", ForkPoint::Whole).unwrap(),
            Copied::Made
        );
        assert_eq!(store.events_after("s2", 0, 100).unwrap().len(), 4);
        assert_eq!(
            store.events_after("s2", 0, 100).unwrap()[0].event_id,
            CoreEvent::event_id_for("s2", 1)
        );
        store.delete("s1", "test").unwrap();
        assert!(!store.exists("s1").unwrap());
        assert!(store.events_after("s1", 0, 100).unwrap().is_empty());
        assert!(store.exists("s2").unwrap());
    }

    /// A writer that changes the state and the log together in one transaction: every fork must
    /// see a state that matches its log.
    #[test]
    fn fork_copies_a_consistent_state_and_log() {
        let store = Arc::new(SessionStore::open_in_memory().unwrap());
        let state = SessionState {
            title: Some("0".into()),
            ..SessionState::default()
        };
        store.create_session("s1", &state).unwrap();
        let writer = {
            let store = store.clone();
            std::thread::spawn(move || {
                for n in 1..=400u64 {
                    let conn = store.conn.lock();
                    let tx = conn.unchecked_transaction().unwrap();
                    let next = SessionState {
                        title: Some(n.to_string()),
                        ..SessionState::default()
                    };
                    tx.execute(
                        "UPDATE ui_sessions SET title=?2, state_json=?3 WHERE id=?1",
                        params!["s1", next.title, serde_json::to_string(&next).unwrap()],
                    )
                    .unwrap();
                    tx.execute(
                        "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence) VALUES ('s1',?1,?2,'token','{}',5,NULL,NULL)",
                        params![n as i64, CoreEvent::event_id_for("s1", n)],
                    )
                    .unwrap();
                    tx.commit().unwrap();
                    drop(conn);
                    std::thread::yield_now();
                }
            })
        };
        let mut forks = 0;
        while !writer.is_finished() || forks < 50 {
            let new_id = format!("copy-{forks}");
            assert_eq!(
                store.fork("s1", &new_id, ForkPoint::Whole).unwrap(),
                Copied::Made
            );
            let copy = store.load_state(&new_id).unwrap().unwrap();
            let last = store.last_sequence(&new_id).unwrap();
            // after what was copied, that it is a copy
            let title = format!("{} (fork)", last - 1);
            assert_eq!(copy.title, Some(title));
            forks += 1;
        }
        writer.join().unwrap();
    }

    use std::sync::mpsc;
    use std::time::Duration;

    /// Another connection holds the write lock and commits while the fork waits: the fork waits for the
    /// lock instead of failing with "database is locked", and copies what was committed.
    #[test]
    fn fork_waits_for_the_write_lock_of_another_connection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.db");
        let store = Arc::new(SessionStore::open(&path).unwrap());
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        store.append(&event("s1", 1, "token")).unwrap();
        let (done, started) = mpsc::channel::<String>();
        let waiting = done.clone();
        *store.on_busy.lock() = Some(Box::new(move || waiting.send("waiting".into()).unwrap()));

        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let changed = SessionState {
            title: Some("changed".into()),
            ..SessionState::default()
        };
        other
            .execute(
                "UPDATE ui_sessions SET title=?2, state_json=?3 WHERE id=?1",
                params![
                    "s1",
                    changed.title,
                    serde_json::to_string(&changed).unwrap()
                ],
            )
            .unwrap();
        // The fork thread reports its result on the channel the store reports waiting on: whichever
        // comes first says whether the fork waited for the lock or failed at once.
        let fork = {
            let store = store.clone();
            std::thread::spawn(move || {
                let result = store
                    .fork("s1", "s2", ForkPoint::Whole)
                    .map_err(|error| error.to_string());
                let _ = done.send(format!("done: {result:?}"));
                result
            })
        };
        let first = started.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(first, "waiting", "the fork waits for the lock");
        other.execute_batch("COMMIT").unwrap();
        assert_eq!(fork.join().unwrap(), Ok(Copied::Made));
        let copy = store.load_state("s2").unwrap().unwrap();
        assert_eq!(copy.title.as_deref(), Some("changed (fork)"));
        assert_eq!(store.all_events("s2").unwrap().len(), 2);
    }

    /// When removing the state fails, the log is kept too.
    #[test]
    fn delete_removes_state_and_log_together_or_neither() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.db");
        let store = SessionStore::open(&path).unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        store.append(&event("s1", 1, "token")).unwrap();
        store
            .conn
            .lock()
            .execute_batch(
                "CREATE TRIGGER refuse_delete BEFORE DELETE ON ui_sessions BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        assert!(store.delete("s1", "test").is_err());
        assert!(store.exists("s1").unwrap());
        assert_eq!(store.all_events("s1").unwrap().len(), 1, "the log is kept");
    }

    /// A `file:` URI opens the file it names; its folders are created and no `file:` folder appears.
    #[test]
    fn open_with_a_file_uri_uses_the_file_it_names() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("nested").join("sessions.db");
        let text = file.to_string_lossy().replace('\\', "/");
        let uri = if text.starts_with('/') {
            format!("file:{text}?mode=rwc")
        } else {
            format!("file:///{text}?mode=rwc")
        };
        let store = SessionStore::open(Path::new(&uri)).unwrap();
        store
            .create_session("s1", &SessionState::default())
            .unwrap();
        drop(store);
        assert!(file.is_file());
        assert!(
            !Path::new("file:").exists(),
            "no folder named after the URI"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "owner-only, got {mode:o}");
        }
    }
}

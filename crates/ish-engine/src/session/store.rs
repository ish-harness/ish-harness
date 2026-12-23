//! The durable session store: every core event of a session in an append-only log plus the
//! session's state (mode, config options, "always" permission decisions, MCP server definitions,
//! history and background jobs), in one SQLite database.
//!
//! Location: the agent's `persistence` path when set, else `<platform data dir>/ish/sessions.db`;
//! `ish code` passes its config folder.

use ish_data_plane::events::{CoreEvent, McpServerSpec};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
}

/// The state saved with a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    pub mode: String,
    #[serde(default)]
    pub config: BTreeMap<String, Value>,
    /// Tool name → `allow` | `reject` (the "always" decisions).
    #[serde(default)]
    pub always: BTreeMap<String, String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerSpec>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// The agent members of `SessionOptions.agent` (ish-server sessions).
    #[serde(default)]
    pub agent: Option<Value>,
    /// Conversation history (`ChatMessage` JSON) after the last finished turn.
    #[serde(default)]
    pub history: Vec<Value>,
    #[serde(default)]
    pub jobs: Vec<JobRecord>,
    #[serde(default)]
    pub title: Option<String>,
    /// Set when the session was closed (`closed` or `deleted`).
    #[serde(default)]
    pub closed_reason: Option<String>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            config: BTreeMap::new(),
            always: BTreeMap::new(),
            mcp_servers: Vec::new(),
            cwd: None,
            agent: None,
            history: Vec::new(),
            jobs: Vec::new(),
            title: None,
            closed_reason: None,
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
}

pub struct SessionStore {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    warnings: Vec<String>,
}

/// `<platform data dir>/ish/sessions.db`.
pub fn default_store_path() -> PathBuf {
    platform_data_dir().join("ish").join("sessions.db")
}

fn platform_data_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        return home
            .unwrap_or_default()
            .join("Library")
            .join("Application Support");
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata);
        }
        return std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("AppData")
            .join("Roaming");
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg);
    }
    home.unwrap_or_default().join(".local").join("share")
}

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
";

impl SessionStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ish_storage::private_fs::create_private_dir_all(parent)?;
        }
        // An existing database whose mode cannot be tightened (FAT, read-only or network filesystem, another
        // owner) still opens; what could not be done is kept in `warnings()`.
        let warning = ish_storage::private_fs::prepare_private_database(path)?;
        let conn = Connection::open(path)?;
        let mut store = Self::init(conn, Some(path.to_path_buf()))?;
        store.warnings.extend(warning);
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(conn: Connection, path: Option<PathBuf>) -> Result<Self, StoreError> {
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path,
            warnings: Vec::new(),
        })
    }

    /// Things that could not be done when the store was opened, e.g. restricting an existing database file
    /// to its owner. Empty when all went well. No caller surfaces them yet (opening has no warning channel).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    pub fn create_session(&self, id: &str, state: &SessionState) -> Result<(), StoreError> {
        let now = Self::now_ms();
        self.conn.lock().execute(
            "INSERT INTO ui_sessions(id, created_ms, updated_ms, title, closed_reason, state_json) VALUES (?1,?2,?2,?3,?4,?5)",
            params![id, now, state.title, state.closed_reason, serde_json::to_string(state)?],
        )?;
        Ok(())
    }

    pub fn save_state(&self, id: &str, state: &SessionState) -> Result<(), StoreError> {
        self.conn.lock().execute(
            "UPDATE ui_sessions SET updated_ms=?2, title=?3, closed_reason=?4, state_json=?5 WHERE id=?1",
            params![
                id,
                Self::now_ms(),
                state.title,
                state.closed_reason,
                serde_json::to_string(state)?
            ],
        )?;
        Ok(())
    }

    pub fn load_state(&self, id: &str) -> Result<Option<SessionState>, StoreError> {
        Self::load_state_on(&self.conn.lock(), id)
    }

    fn load_state_on(conn: &Connection, id: &str) -> Result<Option<SessionState>, StoreError> {
        let text: Option<String> = conn
            .query_row(
                "SELECT state_json FROM ui_sessions WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match text {
            Some(text) => Some(serde_json::from_str(&text)?),
            None => None,
        })
    }

    pub fn exists(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT 1 FROM ui_sessions WHERE id=?1", [id], |_| Ok(()))
            .optional()?
            .is_some())
    }

    pub fn append_event(&self, event: &CoreEvent) -> Result<(), StoreError> {
        self.conn.lock().execute(
            "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                event.session_id,
                event.sequence as i64,
                event.event_id,
                event.kind,
                serde_json::to_string(&event.payload)?,
                event.time_ms,
                event.parent_tool_call_id,
                event.child_sequence.map(|c| c as i64),
            ],
        )?;
        Ok(())
    }

    /// Events with `sequence > after`, in order (at most `limit`).
    pub fn events_after(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<CoreEvent>, StoreError> {
        Self::events_after_on(&self.conn.lock(), id, after, limit)
    }

    fn events_after_on(
        conn: &Connection,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<CoreEvent>, StoreError> {
        let mut statement = conn.prepare_cached(
            "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3",
        )?;
        let rows = statement.query_map(params![id, after as i64, limit as i64], |r| {
            let payload: String = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                payload,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (sequence, event_id, kind, payload, time_ms, parent, child) = row?;
            out.push(CoreEvent {
                event_id,
                session_id: id.to_string(),
                sequence: sequence as u64,
                kind,
                payload: serde_json::from_str(&payload)?,
                time_ms,
                parent_tool_call_id: parent,
                child_sequence: child.map(|c| c as u64),
            });
        }
        Ok(out)
    }

    pub fn all_events(&self, id: &str) -> Result<Vec<CoreEvent>, StoreError> {
        self.events_after(id, 0, i64::MAX as usize)
    }

    pub fn last_sequence(&self, id: &str) -> Result<u64, StoreError> {
        let value: Option<i64> = self
            .conn
            .lock()
            .query_row(
                "SELECT MAX(sequence) FROM ui_events WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(value.unwrap_or(0) as u64)
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let conn = self.conn.lock();
        let mut statement = conn.prepare(
            "SELECT s.id, s.created_ms, s.updated_ms, s.title, s.closed_reason, COALESCE((SELECT MAX(sequence) FROM ui_events e WHERE e.session_id = s.id), 0) FROM ui_sessions s ORDER BY s.updated_ms DESC, s.id",
        )?;
        let rows = statement.query_map([], |r| {
            Ok(SessionSummary {
                session_id: r.get(0)?,
                created_ms: r.get(1)?,
                updated_ms: r.get(2)?,
                title: r.get(3)?,
                closed_reason: r.get(4)?,
                last_sequence: r.get::<_, i64>(5)? as u64,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn summary(&self, id: &str) -> Result<Option<SessionSummary>, StoreError> {
        Ok(self.list()?.into_iter().find(|s| s.session_id == id))
    }

    /// Copy a session (state and log) under a new id.
    pub fn fork(&self, id: &str, new_id: &str) -> Result<bool, StoreError> {
        let now = Self::now_ms();
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction()?;
        // state and log are read in the transaction that writes the copy
        let Some(mut state) = Self::load_state_on(&tx, id)? else {
            return Ok(false);
        };
        state.closed_reason = None;
        state.jobs.clear();
        let events = Self::events_after_on(&tx, id, 0, i64::MAX as usize)?;
        let state_json = serde_json::to_string(&state)?;
        tx.execute(
            "INSERT INTO ui_sessions(id, created_ms, updated_ms, title, closed_reason, state_json) VALUES (?1,?2,?2,?3,?4,?5)",
            params![new_id, now, state.title, state.closed_reason, state_json],
        )?;
        for event in events {
            let new_event_id = CoreEvent::event_id_for(new_id, event.sequence);
            tx.execute(
                "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    new_id,
                    event.sequence as i64,
                    new_event_id,
                    event.kind,
                    serde_json::to_string(&event.payload)?,
                    event.time_ms,
                    event.parent_tool_call_id,
                    event.child_sequence.map(|c| c as i64),
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn delete(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM ui_events WHERE session_id=?1", [id])?;
        conn.execute("DELETE FROM ui_sessions WHERE id=?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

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
            store.append_event(&event("s1", 1, "token")).unwrap();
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
        state.always.insert("bash".into(), "allow".into());
        store.create_session("s1", &state).unwrap();
        for n in 1..=3 {
            store.append_event(&event("s1", n, "token")).unwrap();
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
        assert!(store.fork("s1", "s2").unwrap());
        assert_eq!(store.all_events("s2").unwrap().len(), 3);
        assert_eq!(
            store.all_events("s2").unwrap()[0].event_id,
            CoreEvent::event_id_for("s2", 1)
        );
        store.delete("s1").unwrap();
        assert!(!store.exists("s1").unwrap());
        assert!(store.all_events("s1").unwrap().is_empty());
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
            assert!(store.fork("s1", &new_id).unwrap());
            let copy = store.load_state(&new_id).unwrap().unwrap();
            let last = store.last_sequence(&new_id).unwrap();
            assert_eq!(copy.title.as_deref(), Some(last.to_string().as_str()));
            forks += 1;
        }
        writer.join().unwrap();
    }
}

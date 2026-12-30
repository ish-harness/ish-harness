//! The marks that say a session is open in some process.
//!
//! A store file is shared: several processes keep sessions in it (one `serve-acp` per editor
//! window, programs that use the SDKs). A session open in a process holds the exclusive lock of
//! its mark file, `<store file>.open/<session id>`, until it closes (a delete: until the session's
//! rows are gone); the operating system drops the lock when the process ends, however it ends.
//! A session is loaded, and so deleted, only by the process that gets that lock: one that is open
//! elsewhere is neither, and one left by a process that was killed is both.
//!
//! A mark file is there while its session is open: the process that has the lock removes it as it gives the
//! lock back, and what a killed process left is removed when the store is opened ([`remove_left`]). So that
//! nobody locks a file that is just removed, who takes a mark has the gate of the folder shared, and who
//! removes one has it alone. The gate is held for a moment only, and never waited for long: a mark that is not
//! removed stays until the store is opened again.

use super::store::SessionStore;
use ish_caps::mcp::McpOutputStore;
use ish_caps::session_outputs::{plain, SessionOutputs};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The file in the folder of the marks whose lock is the gate. No session has this name:
/// [`plain`] ids have no dot.
const GATE: &str = ".gate";

/// How long a session that is opened waits for the gate, and how long one that is closed does.
const OPEN_WAIT: Duration = Duration::from_secs(2);
const CLOSE_WAIT: Duration = Duration::from_millis(50);

/// The folder of the mark files of `store`; `None` for a store in memory, which no other process
/// can open.
fn marks_dir(store: &SessionStore) -> Option<PathBuf> {
    beside(store, ".open")
}

/// `<store file><ending>`; `None` for a store in memory.
fn beside(store: &SessionStore, ending: &str) -> Option<PathBuf> {
    let mut path = store.path()?.as_os_str().to_owned();
    path.push(ending);
    Some(PathBuf::from(path))
}

/// The folders beside `store` in which each session has one, for the outputs of its commands and tools and
/// for its cut MCP results; `None` for a store in memory.
pub(crate) fn output_roots(store: &SessionStore) -> [Option<PathBuf>; 2] {
    [".outputs", ".mcp"].map(|ending| beside(store, ending))
}

/// Where session `id` keeps the full outputs of its commands and tools: `<store file>.outputs/<session id>`.
pub(crate) fn outputs(store: &SessionStore, id: &str) -> SessionOutputs {
    let [root, _] = output_roots(store);
    SessionOutputs::new(root, id)
}

/// Where session `id` keeps its cut MCP results: `<store file>.mcp/<session id>`.
pub(crate) fn mcp_outputs(store: &SessionStore, id: &str) -> McpOutputStore {
    let [_, root] = output_roots(store);
    McpOutputStore::for_session(root, id)
}

fn lock_file(path: &Path) -> Option<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()
}

/// The gate of a folder of marks, given back by unlocking: a forked child may share the open file.
struct Gate(File);

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Gate {
    /// The gate of `folder`, locked with `lock`; `Ok(None)` where there is no gate to lock, `Err` when another
    /// holds it for all of `wait`.
    fn take(
        folder: &Path,
        lock: fn(&File) -> Result<(), TryLockError>,
        wait: Duration,
    ) -> Result<Option<Self>, ()> {
        let Some(gate) = lock_file(&folder.join(GATE)) else {
            return Ok(None);
        };
        let end = Instant::now() + wait;
        loop {
            match lock(&gate) {
                Ok(()) => return Ok(Some(Self(gate))),
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => return Err(()),
                Err(TryLockError::Error(_)) => return Ok(None),
            }
        }
    }
}

/// A session's mark file, locked exclusively for as long as this value lives.
///
/// The lock belongs to the open file, which a forked child shares until it runs another program,
/// so it is given back by unlocking, not by closing the file, and only by the process that took
/// it: a child that drops its copy of a host leaves the parent's sessions marked. The child of a
/// process that crashed still holds the marks until it ends or runs another program.
pub(crate) struct OpenMark {
    file: File,
    path: PathBuf,
    pid: u32,
}

impl Drop for OpenMark {
    fn drop(&mut self) {
        if self.pid == std::process::id() {
            let gate = self.path.parent().and_then(|folder| {
                Gate::take(folder, File::try_lock, CLOSE_WAIT)
                    .ok()
                    .flatten()
            });
            if gate.is_some() {
                let _ = std::fs::remove_file(&self.path);
            }
            // closing the file releases it too, once no other process shares it
            let _ = self.file.unlock();
        }
    }
}

impl OpenMark {
    /// Mark session `id` open in this process. `Ok(None)` when there is nothing to mark (a store
    /// in memory) or the mark cannot be made (the session works the same); `Err` when another
    /// holds the mark.
    pub(crate) fn take(store: &SessionStore, id: &str) -> Result<Option<Self>, ()> {
        let Some(folder) = marks_dir(store).filter(|_| plain(id)) else {
            return Ok(None);
        };
        if ish_storage::private_fs::create_private_dir_all(&folder).is_err() {
            return Ok(None);
        }
        let path = folder.join(id);
        // While another holds the gate exclusively the file may be removed right after it was locked, so
        // the session is not taken then. The wait is for another process: the runtime's workers go on.
        let _gate =
            super::off_the_worker(|| Gate::take(&folder, File::try_lock_shared, OPEN_WAIT))?;
        let Some(file) = lock_file(&path) else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                file,
                path,
                pid: std::process::id(),
            })),
            Err(TryLockError::WouldBlock) => Err(()),
            Err(TryLockError::Error(_)) => Ok(None),
        }
    }
}

/// Remove the mark files that no process holds: of processes that were killed, and of builds that kept them.
/// The sessions are not touched.
pub(super) fn remove_left(store: &SessionStore) {
    let Some(folder) = marks_dir(store).filter(|folder| folder.is_dir()) else {
        return;
    };
    let Ok(Some(_gate)) = Gate::take(&folder, File::try_lock, Duration::ZERO) else {
        return;
    };
    for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if !entry.file_name().to_str().is_some_and(plain) {
            continue;
        }
        let Ok(file) = OpenOptions::new().write(true).open(&path) else {
            continue;
        };
        if file.try_lock().is_ok() {
            let _ = std::fs::remove_file(&path);
            let _ = file.unlock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        ClientOrigin, NoJobs, SessionFactory, SessionHost, SessionHostConfig, SessionState,
        TurnAgent, TurnBuild,
    };
    use super::*;
    use ish_data_plane::events::{kind, HistoryRequest, SessionOptions, UiError, UiErrorCode};
    use parking_lot::Mutex;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    /// An agent with a name, which records the sessions it was told were deleted.
    struct Named {
        name: &'static str,
        deleted: Mutex<Vec<String>>,
    }

    impl SessionFactory for Named {
        fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            Err(UiError::invalid_request("no turn runs in these tests"))
        }
        fn agent_info(&self) -> (String, String) {
            (self.name.to_string(), "0".to_string())
        }
        fn session_deleted(&self, id: &str) {
            self.deleted.lock().push(id.to_string());
        }
    }

    /// A host of agent `name` over the store file `db`, as a process of its own would open it.
    fn host(db: Option<&Path>, name: &'static str) -> (SessionHost, Arc<Named>) {
        let factory = Arc::new(Named {
            name,
            deleted: Mutex::new(Vec::new()),
        });
        let store = match db {
            Some(db) => SessionStore::open(db).unwrap(),
            None => SessionStore::open_in_memory().unwrap(),
        };
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(store),
            factory: factory.clone(),
            jobs: Arc::new(NoJobs),
        });
        (host, factory)
    }

    /// What a restore hid is not in the history, whether the session is open or only stored.
    #[tokio::test]
    async fn the_history_leaves_out_what_a_restore_hides() {
        let (one, _) = host(None, "one");
        let session = one.start_session(Default::default()).await.unwrap();
        for mode in ["ask", "plan", "auto"] {
            session.set_mode(mode).unwrap();
        }
        let modes = || {
            let history = one.stored_history(session.id()).unwrap();
            let changes = history.iter().filter(|e| e.kind == kind::MODE_CHANGED);
            let modes = changes.filter_map(|e| e.payload_str("mode"));
            modes.map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(modes(), ["ask", "plan", "auto"]);
        let events = one.stored_events(session.id(), 0).unwrap();
        let plan = events
            .iter()
            .find(|e| e.payload_str("mode") == Some("plan"));
        let hidden = plan.unwrap().sequence;
        session.state.lock().undone = vec![(hidden, hidden)];
        assert_eq!(modes(), ["ask", "auto"]);
        // nor in its pages, nor in a copy, whose log has it at the same place
        let paged = |id: &str| {
            let (mut pages, mut before) = (Vec::new(), None);
            loop {
                let limit = Some(1);
                let page = one.history(id, HistoryRequest { before, limit }).unwrap();
                before = page.first_sequence;
                let changes = page.events.iter().filter(|e| e.kind == kind::MODE_CHANGED);
                let modes = changes.filter_map(|e| e.payload_str("mode"));
                pages.extend(modes.map(str::to_string));
                if !page.has_more {
                    return pages;
                }
            }
        };
        assert_eq!(paged(session.id()), ["auto", "ask"]);
        session.save_state();
        session.close().await;
        assert_eq!(modes(), ["ask", "auto"]);
        assert_eq!(paged(session.id()), ["auto", "ask"]);
        let copy = one.fork(session.id(), None).await.unwrap().session_id;
        assert_eq!(paged(&copy), ["auto", "ask"]);
    }

    /// A restore that ended before it said the sandbox again: the loaded session says it, so a replayed history ends
    /// with what holds.
    #[tokio::test]
    async fn a_loaded_session_says_the_sandbox_a_restore_left_unsaid() {
        let dir = tempfile::tempdir().unwrap();
        let (one, _) = host(Some(&dir.path().join("sessions.db")), "one");
        let session = one.start_session(Default::default()).await.unwrap();
        // a change every system says, also one that confines nothing (where an added folder changes nothing)
        session.state.lock().sandbox = Some(ish_data_plane::events::SandboxMode::WorkspaceNetwork);
        session.sandbox_changed();
        let id = session.id().to_string();
        let said = || {
            let history = one.stored_history(&id).unwrap();
            let states = history.iter().filter(|e| e.kind == kind::SANDBOX_STATE);
            states.map(|e| e.payload.clone()).collect::<Vec<_>>()
        };
        let holds = said();
        assert_eq!(holds.len(), 2, "{holds:?}");
        let events = one.stored_events(&id, 0).unwrap();
        let last = events.iter().rfind(|e| e.kind == kind::SANDBOX_STATE);
        let hidden = last.unwrap().sequence;
        session.state.lock().undone = vec![(hidden, hidden)];
        session.save_state();
        session.close().await;
        one.load_session(&id, None).await.unwrap();
        assert_eq!(said().last(), holds.last());
    }

    /// Two agents over one store: neither can use the other's sessions by their ids. One that a
    /// version stored which did not write down the agent is anyone's.
    #[tokio::test]
    async fn an_id_of_another_agents_session_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (one, _) = host(Some(&db), "one");
        let (two, _) = host(Some(&db), "two");
        let session = one.start_session(Default::default()).await.unwrap();
        let id = session.id().to_string();
        session.close().await;
        let unknown = |answer: Result<(), UiError>| {
            assert_eq!(answer.unwrap_err().code, UiErrorCode::SessionNotFound);
        };
        unknown(two.info(&id).map(drop));
        unknown(two.stored_events(&id, 0).map(drop));
        unknown(two.stored_history(&id).map(drop));
        unknown(two.fork(&id, None).await.map(drop));
        unknown(two.set_title(&id, "mine").await.map(drop));
        unknown(two.history(&id, Default::default()).map(drop));
        unknown(two.delete_session(&id).await.map(drop));
        unknown(two.load_session(&id, None).await.map(drop));
        one.info(&id).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        let unnamed = "UPDATE ui_sessions SET state_json = json_remove(state_json, '$.agent_name')";
        assert_eq!(conn.execute(unnamed, []).unwrap(), 1);
        two.info(&id).unwrap();
        one.info(&id).unwrap();
    }

    async fn started(host: &SessionHost) -> String {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.id().to_string()
    }

    async fn closed(host: &SessionHost) -> String {
        let id = started(host).await;
        host.close_session(&id).await.unwrap();
        id
    }

    /// The ids in the store, once the sessions in `deleted` have left it.
    async fn remaining(host: &SessionHost, deleted: &[String]) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ids: Vec<String> = host
                .store()
                .list()
                .unwrap()
                .into_iter()
                .map(|summary| summary.session_id)
                .collect();
            if deleted.iter().all(|id| !ids.contains(id)) {
                return ids;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "deleted sessions are still stored: {ids:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn sorted(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    /// A delete removes the one session, whatever agent made the others in the store.
    #[tokio::test]
    async fn a_delete_removes_that_session_and_leaves_every_other() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (ours, factory) = host(Some(&db), "agent-a");
        let (theirs, their_factory) = host(Some(&db), "agent-b");
        let gone = closed(&ours).await;
        let kept = closed(&ours).await;
        let open = started(&ours).await;
        let other = closed(&theirs).await;
        ours.delete_session(&gone).await.unwrap();
        assert_eq!(*factory.deleted.lock(), std::slice::from_ref(&gone));
        assert!(their_factory.deleted.lock().is_empty());
        let left = remaining(&ours, std::slice::from_ref(&gone)).await;
        assert_eq!(sorted(left), sorted(vec![kept, open, other]));
        assert!(
            ours.stored_events(&gone, 0).is_err(),
            "the log of {gone} is kept"
        );
        assert!(!mark_path(&db, &gone).exists());
        assert!(ours.delete_session(&gone).await.is_err());
    }

    #[tokio::test]
    async fn a_session_open_in_another_process_is_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (here, _) = host(Some(&db), "agent-a");
        // the same agent in another process: its own connection and its own file handles
        let (there, _) = host(Some(&db), "agent-a");
        let open = started(&there).await;
        let error = here.delete_session(&open).await.expect_err("refused");
        assert_eq!(error.code, UiErrorCode::Conflict);
        assert!(error.message.contains("is open in"), "{}", error.message);
        assert!(!there.session(&open).unwrap().is_closed());
        assert!(mark_path(&db, &open).exists());
        // once it is closed there, it can go
        there.close_session(&open).await.unwrap();
        here.delete_session(&open).await.unwrap();
        // left by a process that was killed: stored as never closed, open nowhere
        let state = SessionState {
            agent_name: Some("agent-a".into()),
            ..SessionState::default()
        };
        SessionStore::open(&db)
            .unwrap()
            .create_session("orphan", &state)
            .unwrap();
        here.delete_session("orphan").await.unwrap();
        let deleted = [open, "orphan".to_string()];
        assert!(remaining(&here, &deleted).await.is_empty());
    }

    /// Closed is closed: a caller that still holds the session object does not keep it from
    /// being deleted.
    #[tokio::test]
    async fn a_closed_session_still_held_by_a_caller_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (here, _) = host(Some(&db), "agent-a");
        let (there, _) = host(Some(&db), "agent-a");
        let id = started(&here).await;
        let held = here.session(&id).unwrap();
        held.close().await;
        there.delete_session(&id).await.unwrap();
        assert!(remaining(&here, &[id]).await.is_empty());
        drop(held);
    }

    /// The idle limit closes a session, it does not delete it.
    #[tokio::test]
    async fn a_session_closed_for_being_idle_loads_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, factory) = host(Some(&db), "agent-a");
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let said = Arc::new(serde_json::json!({"role": "user", "content": "kept"}));
        session.state.lock().history.push(said.clone());
        let id = session.id().to_string();
        drop(session);
        let session = host.session(&id).unwrap();
        assert!(session.close_if_idle(Duration::ZERO).await);
        drop(session);
        let closed = host.summary(&id).unwrap().closed_reason;
        assert_eq!(closed.as_deref(), Some("idle"));
        let loaded = host.load_session(&id, None).await.unwrap();
        assert_eq!(loaded.session.state.lock().history, [said]);
        assert!(factory.deleted.lock().is_empty());
    }

    /// The owner a store records may be a process this one cannot see (another pid namespace
    /// sharing the file): the lock on the session's mark still refuses a second open.
    #[tokio::test]
    async fn a_session_open_elsewhere_is_not_loaded_when_its_owner_cannot_be_seen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (there, _) = host(Some(&db), "agent-a");
        let (here, _) = host(Some(&db), "agent-a");
        let id = started(&there).await;
        SessionStore::open(&db).unwrap().execute_batch(
            "UPDATE ui_session_owners SET pid = 999999999, start_token = '0', host = 'gone'",
        );
        let error = here.load_session(&id, None).await.err().expect("refused");
        assert_eq!(error.code, UiErrorCode::Conflict);
        assert!(error.message.contains("is open in"), "{}", error.message);
        // closed there, it loads here
        there.close_session(&id).await.unwrap();
        here.load_session(&id, None).await.unwrap();
    }

    fn owner_rows(db: &Path, id: &str) -> i64 {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM ui_session_owners WHERE session_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn mark_path(db: &Path, id: &str) -> std::path::PathBuf {
        let mut folder = db.as_os_str().to_owned();
        folder.push(".open");
        Path::new(&folder).join(id)
    }

    /// An origin whose admission is `admit`.
    fn origin<F>(admit: F) -> ClientOrigin
    where
        F: Fn(SessionState) -> futures::future::BoxFuture<'static, Result<(), UiError>>
            + Send
            + Sync
            + 'static,
    {
        ClientOrigin {
            admit: Arc::new(admit),
            mcp_guard: None,
            keep: None,
            stop: Default::default(),
            allow_unconfined: true,
            allow_trust: true,
        }
    }

    /// A forked child that drops its copy of a host does not unmark the parent's sessions.
    #[cfg(unix)]
    #[test]
    fn a_mark_taken_by_another_process_is_not_unlocked_by_its_drop() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(&dir.path().join("sessions.db")).unwrap();
        let mut mark = OpenMark::take(&store, "s1").unwrap().unwrap();
        let _shared = mark.file.try_clone().unwrap();
        mark.pid = mark.pid.wrapping_add(1);
        drop(mark);
        assert!(OpenMark::take(&store, "s1").is_err());
    }

    /// A close frees the mark although something else still holds its descriptor, as a forked
    /// child does until it runs another program.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_frees_the_mark_while_a_copy_of_its_descriptor_lives() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, _) = host(Some(&db), "agent-a");
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let copy = session.open_mark.lock().as_ref().unwrap().file.try_clone();
        let id = session.id().to_string();
        session.close().await;
        host.load_session(&id, None).await.expect("closed, so free");
        drop(copy);
    }

    #[tokio::test]
    async fn a_session_open_elsewhere_is_refused_before_its_load_is_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (there, _) = host(Some(&db), "agent-a");
        let (here, _) = host(Some(&db), "agent-a");
        let id = started(&there).await;
        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let admitted = asked.clone();
        let error = here
            .load_session_for_client(
                &id,
                None,
                origin(move |_| {
                    admitted.store(true, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async { Ok(()) })
                }),
            )
            .await
            .err()
            .expect("refused");
        assert!(error.message.contains("is open in"), "{}", error.message);
        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The state a load writes back is the one it read as the session's owner: while it waits to
    /// be admitted nobody else can change the session.
    #[tokio::test]
    async fn a_load_waiting_to_be_admitted_holds_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (there, _) = host(Some(&db), "agent-a");
        let (here, _) = host(Some(&db), "agent-a");
        let session = there
            .start_session(SessionOptions::default())
            .await
            .unwrap();
        let said = Arc::new(serde_json::json!({"role": "user", "content": "kept"}));
        session.state.lock().history.push(said.clone());
        session.save_state();
        let id = session.id().to_string();
        session.close().await;
        let (waiting, is_waiting) = tokio::sync::oneshot::channel::<()>();
        let (admit, admitted) = tokio::sync::oneshot::channel::<()>();
        let gate = Arc::new(Mutex::new(Some((waiting, admitted))));
        let origin = origin(move |_| {
            let gate = gate.lock().take();
            Box::pin(async move {
                if let Some((waiting, admitted)) = gate {
                    let _ = waiting.send(());
                    let _ = admitted.await;
                }
                Ok(())
            })
        });
        let loading = tokio::spawn({
            let (here, id) = (here.clone(), id.clone());
            async move { here.load_session_for_client(&id, None, origin).await }
        });
        is_waiting.await.unwrap();
        let other = there.load_session(&id, None).await;
        let error = other.err().expect("refused while the other load waits");
        assert!(error.message.contains("is open in"), "{}", error.message);
        admit.send(()).unwrap();
        let loaded = loading.await.unwrap().unwrap();
        let stored = SessionStore::open(&db).unwrap().load_state(&id).unwrap();
        assert_eq!(
            loaded.session.state.lock().history,
            std::slice::from_ref(&said)
        );
        assert_eq!(stored.unwrap().history, [said]);
    }

    #[tokio::test]
    async fn a_load_that_is_not_admitted_gives_the_session_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (there, _) = host(Some(&db), "agent-a");
        let (here, _) = host(Some(&db), "agent-a");
        let id = closed(&there).await;
        let refusing =
            origin(|_| Box::pin(async { Err(UiError::invalid_request("not for this client")) }));
        let error = here
            .load_session_for_client(&id, None, refusing)
            .await
            .err()
            .expect("refused");
        assert_eq!(error.message, "not for this client");
        assert_eq!(owner_rows(&db, &id), 0);
        there.load_session(&id, None).await.expect("free again");
    }

    #[tokio::test]
    async fn an_unknown_id_leaves_neither_an_owner_row_nor_a_mark() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, _) = host(Some(&db), "agent-a");
        let error = host.load_session("no-such", None).await.err().unwrap();
        assert_eq!(
            error.code,
            ish_data_plane::events::UiErrorCode::SessionNotFound
        );
        assert_eq!(owner_rows(&db, "no-such"), 0);
        assert!(!mark_path(&db, "no-such").exists());
    }

    /// A delete keeps the mark until the session's rows are gone.
    #[tokio::test]
    async fn a_delete_holds_the_mark_while_it_removes_the_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, _) = host(Some(&db), "agent-a");
        let live = started(&host).await;
        let stored = closed(&host).await;
        for id in [live, stored] {
            let held = Arc::new(Mutex::new(Vec::new()));
            let (seen, other, of) = (held.clone(), SessionStore::open(&db).unwrap(), id.clone());
            *host.store().on_delete.lock() = Some(Box::new(move || {
                seen.lock().push(OpenMark::take(&other, &of).is_err());
            }));
            host.delete_session(&id).await.unwrap();
            assert_eq!(*held.lock(), [true], "{id}");
        }
    }

    #[tokio::test]
    async fn a_session_deleted_as_its_load_claims_it_is_not_found_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, _) = host(Some(&db), "agent-a");
        let id = closed(&host).await;
        host.store().execute_batch(
            "CREATE TRIGGER gone AFTER INSERT ON ui_session_owners \
             BEGIN DELETE FROM ui_sessions WHERE id=NEW.session_id; END;",
        );
        let error = host.load_session(&id, None).await.err().unwrap();
        assert_eq!(
            error.code,
            ish_data_plane::events::UiErrorCode::SessionNotFound
        );
        assert_eq!(owner_rows(&db, &id), 0);
        assert!(!mark_path(&db, &id).exists());
    }

    /// The names in the folder of the marks, without the gate.
    fn marks(db: &Path) -> Vec<String> {
        let folder = mark_path(db, "");
        let names = std::fs::read_dir(folder).unwrap();
        let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        sorted(names.filter(|name| name != super::GATE).collect())
    }

    #[tokio::test]
    async fn a_session_has_a_mark_file_while_it_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, _) = host(Some(&db), "agent-a");
        let (deleted, other) = (started(&host).await, started(&host).await);
        assert_eq!(marks(&db), sorted(vec![deleted.clone(), other.clone()]));
        host.delete_session(&deleted).await.unwrap();
        assert_eq!(marks(&db), [other.as_str()]);
        host.close_session(&other).await.unwrap();
        assert!(marks(&db).is_empty());
        // and again, for as long as a load has it open
        host.load_session(&other, None).await.unwrap();
        assert_eq!(marks(&db), [other.as_str()]);
        host.close_session(&other).await.unwrap();
        host.delete_session(&other).await.unwrap();
        assert!(marks(&db).is_empty());
    }

    /// The marks of killed processes go when the store is opened; the sessions, and what is open, stay.
    #[tokio::test]
    async fn an_open_of_the_store_removes_the_marks_no_process_holds() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (one, _) = host(Some(&db), "agent-a");
        let (left, open) = (closed(&one).await, started(&one).await);
        for id in [left.as_str(), "of-no-session"] {
            std::fs::write(mark_path(&db, id), "").unwrap();
        }
        let (other, _) = host(Some(&db), "agent-a");
        assert_eq!(marks(&db), [open.as_str()]);
        assert!(other.load_session(&open, None).await.is_err());
        other.load_session(&left, None).await.unwrap();
        assert_eq!(
            sorted(remaining(&other, &[]).await),
            sorted(vec![left, open])
        );
    }

    /// Files come and go while others take the same mark: never do two have it.
    #[test]
    fn a_mark_that_is_removed_and_made_again_has_one_holder() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(&dir.path().join("sessions.db")).unwrap();
        let (holders, taken) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..300 {
                        let Ok(mark) = super::OpenMark::take(&store, "one") else {
                            continue;
                        };
                        assert_eq!(holders.fetch_add(1, Ordering::SeqCst), 0);
                        taken.fetch_add(1, Ordering::SeqCst);
                        std::thread::yield_now();
                        holders.fetch_sub(1, Ordering::SeqCst);
                        drop(mark);
                        super::remove_left(&store);
                    }
                });
            }
        });
        assert!(taken.load(Ordering::SeqCst) > 0);
    }

    /// Without the gate its file could be removed under the lock: the session is refused, and the wait
    /// holds no worker of the runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_mark_is_not_taken_while_another_holds_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(&dir.path().join("sessions.db")).unwrap();
        drop(super::OpenMark::take(&store, "one").unwrap().unwrap());
        let folder = super::marks_dir(&store).unwrap();
        let gate = super::Gate::take(&folder, std::fs::File::try_lock, Duration::ZERO)
            .unwrap()
            .unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let taking = tokio::spawn({
            let ran = ran.clone();
            async move {
                let other = tokio::spawn({
                    let ran = ran.clone();
                    async move { ran.store(true, std::sync::atomic::Ordering::SeqCst) }
                });
                let refused = super::OpenMark::take(&store, "one").is_err();
                // read before this task yields: the other one ran while the mark waited
                let went_on = ran.load(std::sync::atomic::Ordering::SeqCst);
                other.await.unwrap();
                (refused, went_on)
            }
        });
        assert_eq!(taking.await.unwrap(), (true, true));
        drop(gate);
    }

    /// A session's cut MCP results are beside the store file, and go with the session only.
    #[tokio::test]
    async fn the_mcp_results_of_a_session_are_beside_its_store_until_it_is_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let db = folder.path().join("sessions.db");
        let (host, _) = host(Some(&db), "a");
        let (one, other) = (closed(&host).await, closed(&host).await);
        let result = |id: &str| {
            let folder = folder.path().join("sessions.db.mcp").join(id);
            std::fs::create_dir_all(&folder).unwrap();
            let file = folder.join("mcp-tool-1.out");
            std::fs::write(&file, "whole").unwrap();
            file
        };
        let (first, second) = (result(&one), result(&other));
        host.load_session(&one, None).await.unwrap();
        host.close_session(&one).await.unwrap();
        assert!(first.exists());
        host.delete_session(&one).await.unwrap();
        assert!(!first.parent().unwrap().exists());
        assert!(second.exists());
    }
}

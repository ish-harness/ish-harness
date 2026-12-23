//! Pruning of a host's stored sessions, and the marks that say a session is open in some process.
//!
//! A store file is shared: several processes keep sessions in it (one `serve-acp` per editor
//! window, programs that use the SDKs). A session open in a process holds the exclusive lock of
//! its mark file, `<store file>.open/<session id>`, until it closes (a delete: until the session's
//! rows are gone); the operating system drops the lock when the process ends, however it ends.
//! Pruning deletes a session only when that lock is free, so a session open anywhere is never
//! deleted, and a session left by a process that was killed can be.

use super::store::SessionStore;
use super::{ui_store_error, SessionHost};
use ish_data_plane::events::UiError;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::time::Duration;

/// What [`SessionHost::prune_sessions`] keeps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrunePolicy {
    /// A session last used longer ago than this is deleted.
    pub max_age: Duration,
    /// Of the agent's sessions, this many most recently used ones are kept.
    pub keep: usize,
}

/// The folder of the mark files of `store`; `None` for a store in memory, which no other process
/// can open.
fn marks_dir(store: &SessionStore) -> Option<PathBuf> {
    let mut folder = store.path()?.as_os_str().to_owned();
    folder.push(".open");
    Some(PathBuf::from(folder))
}

/// A session id that can be a file name as it is (the ids the host makes are).
fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn mark_file(store: &SessionStore, id: &str) -> Option<File> {
    let folder = marks_dir(store).filter(|_| plain(id))?;
    ish_storage::private_fs::create_private_dir_all(&folder).ok()?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join(id))
        .ok()
}

/// A session's mark file, locked exclusively for as long as this value lives.
///
/// The lock belongs to the open file, which a forked child shares until it runs another program,
/// so it is given back by unlocking, not by closing the file, and only by the process that took
/// it: a child that drops its copy of a host leaves the parent's sessions marked. The child of a
/// process that crashed still holds the marks until it ends or runs another program.
pub(crate) struct OpenMark {
    file: File,
    pid: u32,
}

impl Drop for OpenMark {
    fn drop(&mut self) {
        if self.pid == std::process::id() {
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
        let Some(file) = mark_file(store, id) else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                file,
                pid: std::process::id(),
            })),
            Err(TryLockError::WouldBlock) => Err(()),
            Err(TryLockError::Error(_)) => Ok(None),
        }
    }
}

/// Whether no process has session `id` open. A session that cannot be marked is not known to be
/// closed everywhere: it counts as open.
fn closed_everywhere(store: &SessionStore, id: &str) -> bool {
    marks_dir(store).is_none()
        || mark_file(store, id).is_some_and(|file| {
            let free = file.try_lock().is_ok();
            if free {
                // not left to the close of the file (see [`OpenMark`])
                let _ = file.unlock();
            }
            free
        })
}

/// Remove the mark file of a session that is not in the store: ids are not used again.
pub(crate) fn remove_mark(store: &SessionStore, id: &str) {
    if let Some(folder) = marks_dir(store).filter(|_| plain(id)) {
        let _ = std::fs::remove_file(folder.join(id));
    }
}

impl SessionHost {
    /// Delete the stored sessions this host's agent made that no process has open and that were
    /// last used more than `policy.max_age` ago or are not among the agent's `policy.keep` most
    /// recently used sessions. A deleted session goes as with [`SessionHost::delete_session`]: its
    /// recorded background jobs end, its log and state are removed and the factory removes what it
    /// kept for it. Sessions of other agents in the same store are left alone, and so is every
    /// session open in this process or in another one (it still counts as one of the kept).
    /// Returns the ids of the deleted sessions.
    pub async fn prune_sessions(&self, policy: PrunePolicy) -> Result<Vec<String>, UiError> {
        let store = &self.inner.store;
        let owner = self.inner.factory.agent_info().0;
        let owned = store.owned_by(&owner).map_err(ui_store_error)?;
        let age = i64::try_from(policy.max_age.as_millis()).unwrap_or(i64::MAX);
        let oldest = SessionStore::now_ms().saturating_sub(age);
        let mut deleted = Vec::new();
        for (rank, (id, updated_ms)) in owned.into_iter().enumerate() {
            if rank < policy.keep && updated_ms >= oldest {
                continue;
            }
            // no load of this id starts while it is being decided and deleted
            let _load_guard = self.inner.lock_session(&id).await;
            if self.inner.live.lock().contains_key(&id) {
                continue;
            }
            if !closed_everywhere(store, &id) {
                continue;
            }
            // the delete loads the session, which takes the mark: one opened elsewhere since
            // refuses that
            if self.delete_session_locked(&id).await.is_ok() {
                deleted.push(id.clone());
            }
        }
        self.sweep_marks();
        Ok(deleted)
    }

    /// Remove the mark files of sessions that are no longer in the store (deleted some other way).
    fn sweep_marks(&self) {
        let store = &self.inner.store;
        let Some(folder) = marks_dir(store) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|id| plain(id)) else {
                continue;
            };
            if !matches!(store.exists(id), Ok(false)) {
                continue;
            }
            if closed_everywhere(store, id) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        ClientOrigin, NoJobs, SessionFactory, SessionHostConfig, SessionState, TurnAgent, TurnBuild,
    };
    use super::*;
    use ish_data_plane::events::SessionOptions;
    use parking_lot::Mutex;
    use std::path::Path;
    use std::sync::Arc;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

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

    async fn started(host: &SessionHost) -> String {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.id().to_string()
    }

    async fn closed(host: &SessionHost) -> String {
        let id = started(host).await;
        host.close_session(&id).await.unwrap();
        id
    }

    /// Set when session `id` was last used.
    fn last_used(db: &Path, id: &str, ago: Duration) {
        let at = SessionStore::now_ms() - ago.as_millis() as i64;
        let changed = rusqlite::Connection::open(db)
            .unwrap()
            .execute(
                "UPDATE ui_sessions SET updated_ms=?2 WHERE id=?1",
                rusqlite::params![id, at],
            )
            .unwrap();
        assert_eq!(changed, 1, "{id}");
    }

    /// The ids in the store, once the sessions in `deleted` have left it.
    async fn remaining(host: &SessionHost, deleted: &[String]) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ids: Vec<String> = host
                .list_sessions()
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

    #[tokio::test]
    async fn sessions_are_pruned_by_age_and_by_count_and_only_the_agents_own() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (ours, factory) = host(Some(&db), "agent-a");
        let (theirs, their_factory) = host(Some(&db), "agent-b");
        let mut aged = Vec::new();
        for days in [1, 2, 3, 40] {
            let id = closed(&ours).await;
            last_used(&db, &id, DAY * days);
            aged.push(id);
        }
        // as old as the oldest: another agent's session, and one no agent is named for
        let other = closed(&theirs).await;
        last_used(&db, &other, DAY * 40);
        SessionStore::open(&db)
            .unwrap()
            .create_session("unnamed", &SessionState::default())
            .unwrap();
        last_used(&db, "unnamed", DAY * 40);

        let policy = PrunePolicy {
            max_age: DAY * 30,
            keep: 2,
        };
        let deleted = ours.prune_sessions(policy).await.unwrap();
        // the one past the age, and the third most recent one
        assert_eq!(sorted(deleted.clone()), sorted(aged[2..].to_vec()));
        assert_eq!(
            sorted(factory.deleted.lock().clone()),
            sorted(deleted.clone())
        );
        assert!(their_factory.deleted.lock().is_empty());
        let kept = remaining(&ours, &deleted).await;
        assert_eq!(
            sorted(kept),
            sorted(vec![
                aged[0].clone(),
                aged[1].clone(),
                other,
                "unnamed".to_string()
            ])
        );
        for id in &deleted {
            assert!(
                ours.stored_events(id, 0).is_err(),
                "the log of {id} is kept"
            );
            assert!(!dir.path().join("sessions.db.open").join(id).exists());
        }
        // nothing more to prune
        assert!(ours.prune_sessions(policy).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_session_open_here_or_in_another_process_is_never_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (here, _) = host(Some(&db), "agent-a");
        // the same agent in another process: its own connection and its own file handles
        let (there, _) = host(Some(&db), "agent-a");
        let open_here = started(&here).await;
        let open_there = started(&there).await;
        let closed_here = closed(&here).await;
        // left by a process that was killed: stored as never closed, open nowhere
        let state = SessionState {
            agent_name: Some("agent-a".into()),
            ..SessionState::default()
        };
        SessionStore::open(&db)
            .unwrap()
            .create_session("orphan", &state)
            .unwrap();
        for id in [&open_here, &open_there, &closed_here, &"orphan".to_string()] {
            last_used(&db, id, DAY * 400);
        }
        let none = PrunePolicy {
            max_age: DAY,
            keep: 0,
        };
        let deleted = here.prune_sessions(none).await.unwrap();
        assert_eq!(
            sorted(deleted.clone()),
            sorted(vec![closed_here, "orphan".to_string()])
        );
        let kept = remaining(&here, &deleted).await;
        assert_eq!(
            sorted(kept),
            sorted(vec![open_here.clone(), open_there.clone()])
        );
        assert!(!here.session(&open_here).unwrap().is_closed());
        assert!(!there.session(&open_there).unwrap().is_closed());
        // the other process sees it the same way
        assert!(there.prune_sessions(none).await.unwrap().is_empty());
        // once it is closed there, it can go
        there.close_session(&open_there).await.unwrap();
        let deleted = here.prune_sessions(none).await.unwrap();
        assert_eq!(deleted, [open_there]);
        assert_eq!(
            remaining(&here, &deleted).await,
            std::slice::from_ref(&open_here)
        );
        let marks: Vec<String> = std::fs::read_dir(dir.path().join("sessions.db.open"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(marks, [open_here]);
    }

    /// Closed is closed: a caller that still holds the session object does not keep it from
    /// being pruned.
    #[tokio::test]
    async fn a_closed_session_still_held_by_a_caller_is_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (here, _) = host(Some(&db), "agent-a");
        let id = started(&here).await;
        let held = here.session(&id).unwrap();
        held.close().await;
        let deleted = here
            .prune_sessions(PrunePolicy {
                max_age: DAY,
                keep: 0,
            })
            .await
            .unwrap();
        assert_eq!(deleted, [id]);
        drop(held);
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
        assert!(error.message.contains("is open in"), "{}", error.message);
        // closed there, it loads here
        there.close_session(&id).await.unwrap();
        here.load_session(&id, None).await.unwrap();
    }

    #[tokio::test]
    async fn in_a_store_in_memory_an_open_session_is_kept() {
        let (host, _) = host(None, "agent-a");
        let open = started(&host).await;
        let shut = closed(&host).await;
        let deleted = host
            .prune_sessions(PrunePolicy {
                max_age: DAY,
                keep: 0,
            })
            .await
            .unwrap();
        assert_eq!(deleted, [shut]);
        assert_eq!(remaining(&host, &deleted).await, [open]);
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
        let said = serde_json::json!({"role": "user", "content": "kept"});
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

    #[tokio::test]
    async fn a_deleted_session_leaves_no_mark_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let (host, _) = host(Some(&db), "agent-a");
        let live = started(&host).await;
        let stored = closed(&host).await;
        for id in [live, stored] {
            assert!(mark_path(&db, &id).exists());
            host.delete_session(&id).await.unwrap();
            assert!(!mark_path(&db, &id).exists(), "{id}");
        }
    }
}

//! A wait for the session store leaves the async worker to the other tasks.

use super::fork::{Copied, ForkPoint};
use super::integrity_tests::host_on;
use super::lifecycle_tests::quiet_factory;
use super::search::SearchQuery;
use super::store::{SessionOwner, SessionState, SessionStore, StoreError};
use super::*;
use std::sync::mpsc;

/// How long the store stays taken when no task gets the worker to give it back.
const HELD: Duration = Duration::from_secs(3);

/// What keeps the store from the one that waits.
#[derive(Clone, Copy, Debug)]
enum Taken {
    /// Another connection, as of another process, has the write lock.
    Written,
    /// Another connection reads, so that the write-ahead log cannot be cut.
    Read,
    /// Another thread uses this store's own connection.
    InUse,
}

fn owner() -> SessionOwner {
    SessionOwner {
        host: "h1".into(),
        pid: 1,
        start_token: None,
    }
}

fn event(sequence: u64) -> CoreEvent {
    CoreEvent {
        event_id: CoreEvent::event_id_for("s1", sequence),
        session_id: "s1".into(),
        sequence,
        kind: kind::WARNING.into(),
        payload: json!({"message": "x"}),
        time_ms: 5,
        parent_tool_call_id: None,
        child_sequence: None,
    }
}

/// Run `work` on the only worker of a runtime while the store is taken. Only another task of that
/// runtime gives the store back: it gets the worker, or the store stays taken for [`HELD`].
fn leaves_the_worker(taken: Taken, work: impl FnOnce(&SessionStore) + Send + 'static) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let state = SessionState::default();
    store.create_session_owned("s1", &state, &owner()).unwrap();
    store.append_event(&event(1), "h1").unwrap();
    taken_while(
        &store,
        &path,
        taken,
        move |store| async move { work(&store) },
    );
}

fn taken_while<F>(
    store: &Arc<SessionStore>,
    path: &std::path::Path,
    taken: Taken,
    work: impl FnOnce(Arc<SessionStore>) -> F + Send + 'static,
) where
    F: std::future::Future<Output = ()> + Send,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (ready, is_ready) = mpsc::channel();
    let (give_back, given_back) = mpsc::channel::<()>();
    let (held, path) = (store.clone(), path.to_path_buf());
    let holder = std::thread::spawn(move || {
        let hold = || {
            ready.send(()).unwrap();
            given_back.recv_timeout(HELD).is_ok()
        };
        match taken {
            Taken::Written | Taken::Read => {
                let other = rusqlite::Connection::open(path).unwrap();
                other
                    .execute_batch(match taken {
                        Taken::Read => "BEGIN; SELECT COUNT(*) FROM ui_sessions",
                        _ => "BEGIN IMMEDIATE",
                    })
                    .unwrap();
                let by_a_task = hold();
                other.execute_batch("COMMIT").unwrap();
                by_a_task
            }
            Taken::InUse => {
                let mut by_a_task = false;
                held.with_connection_busy(|| by_a_task = hold());
                by_a_task
            }
        }
    });
    is_ready.recv_timeout(Duration::from_secs(20)).unwrap();
    let store = store.clone();
    runtime.block_on(async {
        let waits = tokio::spawn(async move {
            tokio::spawn(async move { give_back.send(()) });
            work(store).await;
        });
        waits.await.unwrap();
    });
    assert!(
        holder.join().unwrap(),
        "{taken:?}: the wait held the worker"
    );
}

#[test]
fn an_event_that_waits_leaves_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        leaves_the_worker(taken, |store| {
            store.append_event(&event(2), "h1").unwrap();
            assert_eq!(store.last_sequence("s1").unwrap(), 2);
        });
    }
}

#[test]
fn a_state_that_waits_leaves_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        leaves_the_worker(taken, |store| {
            let state = SessionState {
                title: Some("new".into()),
                ..Default::default()
            };
            store.save_state("s1", &state, "h1").unwrap();
            let saved = store.load_state("s1").unwrap().unwrap();
            assert_eq!(saved.title.as_deref(), Some("new"));
        });
    }
}

#[test]
fn a_fork_that_waits_leaves_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        leaves_the_worker(taken, |store| {
            let copied = store.fork("s1", "s2", ForkPoint::Whole);
            assert_eq!(copied.unwrap(), Copied::Made);
            assert_eq!(store.events_after("s2", 0, 1).unwrap()[0].sequence, 1);
        });
    }
}

#[test]
fn a_claim_and_its_release_that_wait_leave_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        leaves_the_worker(taken, |store| {
            let holder = store.claim("s1", &owner(), |_| true).unwrap();
            assert_eq!(holder, None);
        });
        leaves_the_worker(taken, |store| {
            store.release("s1", &owner()).unwrap();
            assert_eq!(store.holder("s1").unwrap(), None);
        });
    }
}

#[test]
fn a_new_session_that_waits_leaves_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        leaves_the_worker(taken, |store| {
            store
                .create_session("s2", &SessionState::default())
                .unwrap();
            assert!(store.exists("s2").unwrap());
        });
        leaves_the_worker(taken, |store| {
            let state = SessionState::default();
            store.create_session_owned("s2", &state, &owner()).unwrap();
            assert_eq!(store.holder("s2").unwrap(), Some(owner()));
        });
    }
}

#[test]
fn a_delete_that_waits_leaves_the_worker() {
    let gone = |store: &SessionStore| assert!(!store.exists("s1").unwrap());
    for taken in [Taken::Written, Taken::InUse] {
        leaves_the_worker(taken, move |store| {
            store.delete("s1", "h1").unwrap();
            gone(store);
        });
        leaves_the_worker(taken, move |store| {
            store.delete_record("s1", "h1").unwrap();
            gone(store);
        });
        leaves_the_worker(taken, |store| {
            store.delete_events("s1").unwrap();
            // the session was not deleted, so its log stays
            assert_eq!(store.last_sequence("s1").unwrap(), 1);
        });
    }
}

/// A read waits for the connection only: another connection's write lock does not hold it up.
#[test]
fn a_read_that_waits_leaves_the_worker() {
    type Read = fn(&SessionStore) -> Result<bool, StoreError>;
    let reads: [Read; 14] = [
        |store| Ok(store.events_after("s1", 0, 10)?.len() == 1),
        |store| Ok(store.load_state("s1")?.is_some()),
        |store| Ok(store.events_before("s1", None, 10, &[])?.events.len() == 1),
        |store| Ok(store.last_sequence("s1")? == 1),
        |store| Ok(store.last_sequence_of("s1", kind::WARNING)? == Some(1)),
        |store| store.exists("s1"),
        |store| store.deletable_for("s1", "agent"),
        |store| Ok(store.load_deleted("s1")?.is_some()),
        |store| Ok(store.project_rules("project")?.is_empty()),
        |store| Ok(store.trust_decision("project", "content")?.is_none()),
        |store| Ok(store.list()?.len() == 1),
        |store| Ok(store.holder("s1")? == Some(owner())),
        |store| Ok(store.unfinished_deletes()?.is_empty()),
        |store| Ok(store.read(|conn| conn.query_row("SELECT 1", [], |row| row.get(0)))?),
    ];
    for read in reads {
        leaves_the_worker(Taken::InUse, move |store| assert!(read(store).unwrap()));
    }
}

/// A search first takes in what is not in the index yet.
#[test]
fn a_write_of_the_index_that_waits_leaves_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(SessionStore::open(&path).unwrap());
        let state = SessionState {
            agent_name: Some("agent".into()),
            title: Some("needle".into()),
            ..Default::default()
        };
        store.create_session("s1", &state).unwrap();
        store.execute_batch("DELETE FROM ui_search_sessions");
        taken_while(&store, &path, taken, |store| async move {
            let query = SearchQuery {
                text: "needle".into(),
                ..Default::default()
            };
            let page = store.search("agent", &query, &str::to_string);
            let page = page.unwrap().unwrap();
            assert_eq!((page.hits.len(), page.truncated), (1, false));
        });
        let indexed = "SELECT COUNT(*) FROM ui_search_sessions";
        let count = store.read(|conn| conn.query_row(indexed, [], |row| row.get::<_, i64>(0)));
        assert_eq!(count.unwrap(), 1);
    }
}

/// The same through a session: the event is written and told to the readers in its turn.
#[test]
fn a_session_whose_event_waits_leaves_the_worker() {
    for taken in [Taken::Written, Taken::InUse] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(SessionStore::open(&path).unwrap());
        let setup = tokio::runtime::Runtime::new().unwrap();
        let host = host_on(&store, quiet_factory());
        let session = setup.block_on(host.start_session(SessionOptions::default()));
        let session = Arc::new(session.unwrap());
        let (changed, last) = (session.clone(), session.last_sequence());
        taken_while(&store, &path, taken, move |_| async move {
            let mut log = changed.events(Some(last));
            changed.set_mode("readonly").unwrap();
            assert_eq!(log.next().await.unwrap().kind, "mode_changed");
        });
        assert!(!session.is_closed());
        let saved = store.load_state(session.id()).unwrap().unwrap();
        assert_eq!(
            (saved.mode.as_str(), session.last_sequence()),
            ("readonly", last + 1)
        );
        setup.block_on(session.close());
    }
}

/// Open a store that was made ready with `before`: what the open finds taken is done once it is
/// free.
fn opens(taken: Taken, before: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    store
        .create_session("s1", &SessionState::default())
        .unwrap();
    store.execute_batch(before);
    let of = path.clone();
    taken_while(&store, &path, taken, move |_| async move {
        let opened = SessionStore::open(&of).unwrap();
        assert!(opened.warnings().is_empty(), "{:?}", opened.warnings());
        assert!(opened.exists("s1").unwrap());
    });
}

#[test]
fn an_open_that_waits_to_bring_the_tables_up_to_date_leaves_the_worker() {
    opens(Taken::Written, "PRAGMA user_version=0");
}

#[test]
fn an_open_that_waits_to_erase_old_values_leaves_the_worker() {
    opens(Taken::Written, "DELETE FROM ui_store_marks");
}

#[test]
fn an_open_that_waits_to_cut_the_log_leaves_the_worker() {
    opens(Taken::Read, "DELETE FROM ui_store_marks");
}

/// On a runtime with one thread there is no other worker to hand over to: the write waits there,
/// and is written.
#[tokio::test]
async fn on_a_runtime_of_one_thread_a_write_waits_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    store
        .create_session_owned("s1", &SessionState::default(), &owner())
        .unwrap();
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        other.execute_batch("COMMIT").unwrap();
    });
    store.append_event(&event(1), "h1").unwrap();
    let copied = store.fork("s1", "s2", ForkPoint::Whole);
    assert_eq!(copied.unwrap(), Copied::Made);
    holder.join().unwrap();
}

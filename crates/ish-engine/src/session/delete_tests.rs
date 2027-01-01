//! What a delete removes, in which order, and how one that was cut short is finished.

use super::tests::{host_with, ScriptModel, TestFactory};
use super::*;
use ish_caps::mcp::McpOutputStore;
use ish_caps::LocalSandbox;
use ish_data_plane::events::{SessionOptions, UiErrorCode};
use std::path::PathBuf;
use tokio::sync::broadcast;

/// The test agent in an isolated sandbox: its jobs outlive a close.
struct Isolated(Arc<TestFactory>);

impl SessionFactory for Isolated {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn end_jobs_on_close(&self) -> bool {
        false
    }
}

/// No system gives out an id this high; a low one can be a running process.
const NO_SUCH_PROCESS: u32 = 2_000_000_000;

/// Jobs whose end leaves one process running.
#[derive(Default)]
struct Stubborn {
    calls: Mutex<Vec<&'static str>>,
}

impl JobHost for Stubborn {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        broadcast::channel(1).1
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        Vec::new()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        Err(jobs::job_not_found(job_id))
    }
    fn end_all(&self, _session_id: &str, _within: Duration) -> JobsEnded {
        self.calls.lock().push("end");
        JobsEnded {
            ended: Vec::new(),
            left: vec![NO_SUCH_PROCESS],
            ..Default::default()
        }
    }
    fn cancel_calls(&self, _session_id: &str) {
        self.calls.lock().push("cancel");
    }
    fn adopt(&self, _session_id: &str, recorded: &[store::JobRecord]) -> Vec<store::JobRecord> {
        recorded.to_vec()
    }
}

fn agent() -> Arc<TestFactory> {
    TestFactory::new(ScriptModel::new(vec![]), vec![])
}

fn host_at(db: &std::path::Path) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(db).unwrap()),
        factory: agent(),
        jobs: Arc::new(NoJobs),
    })
}

/// The folder in which the full tool outputs of session `id` are, with one in it.
fn stored_output(id: &str) -> PathBuf {
    let folder = LocalSandbox::new(".")
        .with_session_output_dir(id)
        .output_dir;
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("grep-1.out"), "found").unwrap();
    folder
}

/// [`stored_output`] of a session in the store at `db`.
fn stored_beside(db: &std::path::Path, id: &str) -> PathBuf {
    let folder = db.with_file_name("sessions.db.outputs").join(id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("grep-1.out"), "found").unwrap();
    folder
}

/// Wait until `done`.
pub(super) async fn settle(mut done: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it never came");
}

fn row(log: &std::path::Path) -> store::JobRecord {
    serde_json::from_value(json!({
        "job_id": "j1", "pid": 1, "command": "serve", "started_at": 1, "state": "exited", "log_path": log
    }))
    .unwrap()
}

/// A close leaves the jobs of an isolated session running; its delete ends them and tells which
/// processes are left.
/// Look at what a delete left, as a host does that deletes another session.
fn finish(host: &SessionHost, id: &str) {
    let mark = host.inner.claim_open(id).unwrap();
    let factory = host.factory();
    host.inner.finish_delete(id, factory.as_ref()).unwrap();
    drop(mark);
    host.store().release(id, &host.inner.owner).unwrap();
}

#[tokio::test]
async fn deleting_an_isolated_session_ends_its_jobs_and_names_what_is_left() {
    let jobs = Arc::new(Stubborn::default());
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(Isolated(agent())),
        jobs: jobs.clone(),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    assert_eq!(*jobs.calls.lock(), ["cancel"]);
    let folder = stored_output(&id);
    // of an earlier process, whose job ish could not take over
    let mut state = host.store().load_state(&id).unwrap().unwrap();
    let pid = std::process::id();
    let start = ish_caps::jobs::procid::start_time(pid).unwrap();
    state.jobs = vec![store::JobRecord {
        state: "orphaned".into(),
        pid: i64::from(pid),
        procs: vec![(pid, start)],
        ..row(&folder.join("none.log"))
    }];
    host.store().execute_batch(&format!(
        "UPDATE ui_sessions SET state_json='{}'",
        serde_json::to_string(&state).unwrap()
    ));
    let left = host.delete_session(&id).await.unwrap();
    let pids: Vec<i64> = left.jobs_not_ended.iter().map(|job| job.pid).collect();
    assert_eq!(pids, [i64::from(pid)]);
    assert_eq!(
        left.warnings,
        ["processes could not be ended: [2000000000]"]
    );
    assert_eq!(*jobs.calls.lock(), ["cancel", "end"]);
    assert!(!folder.exists());
    // that process may go on writing: it is remembered, without anything else
    assert_eq!(
        stub(host.store(), &id),
        json!({"jobs": [{"job_id": "j1", "pid": pid, "command": "", "started_at": 0,
            "start_token": null, "state": "orphaned", "exit_code": null, "tracking": null,
            "procs": [[pid, start]], "log_path": folder.join("none.log")}]})
    );
}

/// The state in the row of a session that is neither found nor listed.
fn stub(store: &SessionStore, id: &str) -> serde_json::Value {
    assert!(!store.exists(id).unwrap());
    assert!(store.load_state(id).unwrap().is_none());
    assert!(store.list().unwrap().iter().all(|one| one.session_id != id));
    assert!(store.all_events(id).unwrap().is_empty());
    assert!(store.holder(id).unwrap().is_none());
    let row = "SELECT state_json FROM ui_sessions WHERE title IS NULL AND closed_reason='deleted' AND id=?1";
    let state: String = (store.conn.lock().query_row(row, [id], |r| r.get(0))).unwrap();
    serde_json::from_str(&state).unwrap()
}

/// A file that cannot be removed is remembered, and removed when a store is opened after that.
#[tokio::test]
async fn a_file_a_delete_could_not_remove_is_removed_later() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    // a folder in its place cannot be removed as a file
    let log = dir.path().join("job.log");
    std::fs::create_dir(&log).unwrap();
    let host = host_at(&db);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    host.set_title(&id, "a name").await.unwrap();
    session.state.lock().jobs = vec![row(&log)];
    let deleted = host.delete_session(&id).await.unwrap();
    assert_eq!(deleted.warnings.len(), 1, "{:?}", deleted.warnings);
    assert!(deleted.warnings[0].contains("could not be removed"));
    let kept = stub(host.store(), &id);
    assert_eq!(kept["jobs"][0]["log_path"], json!(log));
    assert!(!kept.to_string().contains("serve"), "{kept}");
    let error = host.load_session(&id, None).await.err().unwrap();
    assert_eq!(error.code, UiErrorCode::SessionNotFound);
    let error = host.delete_session(&id).await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::SessionNotFound);

    // it still cannot be
    finish(&host, &id);
    assert_eq!(stub(host.store(), &id), kept);
    std::fs::remove_dir(&log).unwrap();
    std::fs::write(&log, "written since").unwrap();
    let _other = host_at(&db);
    settle(|| host.store().unfinished_deletes().unwrap().is_empty()).await;
    assert!(!log.exists());
}

/// A process that ends with the test, also when that fails.
#[cfg(unix)]
struct Child(std::process::Child);

#[cfg(unix)]
impl Child {
    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
impl Drop for Child {
    fn drop(&mut self) {
        self.end();
    }
}

/// The log of a process that outlives the delete is removed for good once the process is gone.
#[cfg(unix)]
#[tokio::test]
async fn the_log_of_a_process_that_was_left_is_removed_once_it_ended() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let sleep = std::process::Command::new("sleep").arg("600").spawn();
    let mut child = Child(sleep.unwrap());
    let pid = child.0.id();
    let start = ish_caps::jobs::procid::start_time(pid).unwrap();
    let host = host_at(&dir.path().join("sessions.db"));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.state.lock().jobs = vec![store::JobRecord {
        state: "orphaned".into(),
        pid: i64::from(pid),
        procs: vec![(pid, start)],
        ..row(&log)
    }];
    let left = host.delete_session(&id).await.unwrap().jobs_not_ended;
    assert_eq!(left.len(), 1);
    assert_eq!(
        (left[0].pid, left[0].job_id.as_str()),
        (i64::from(pid), "j1")
    );
    let kept = stub(host.store(), &id);
    std::fs::write(&log, "written since").unwrap();
    finish(&host, &id);
    assert_eq!(stub(host.store(), &id), kept);
    child.end();
    std::fs::write(&log, "written since").unwrap();
    finish(&host, &id);
    assert!(!log.exists());
    assert!(host.store().unfinished_deletes().unwrap().is_empty());
}

/// A client that closes a session cannot make it look like one to delete.
#[tokio::test]
async fn a_close_cannot_say_that_the_session_is_deleted() {
    let (host, _) = host_with(agent());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let error = (host.close_session_with(session.id(), "deleted").await).unwrap_err();
    assert_eq!(error.code, UiErrorCode::InvalidRequest);
    assert!(host.session(session.id()).is_ok(), "it stays open");
}

/// The logs of all sessions are found although the state of one cannot be read.
#[tokio::test]
async fn the_logs_of_every_session_are_found() {
    let dir = tempfile::tempdir().unwrap();
    let (host, _) = host_with(agent());
    let mut logs = Vec::new();
    for n in 0..3 {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        logs.push(dir.path().join(format!("{n}.log")));
        session.state.lock().jobs = vec![row(&logs[n]), row(&logs[n])];
        session.close().await;
        if n == 1 {
            host.store().execute_batch(&format!(
                "UPDATE ui_sessions SET state_json='{{\"log_path\"' WHERE id='{}'",
                session.id()
            ));
        }
    }
    logs.remove(1);
    // a page at a time, however many sessions a page holds
    let mut found = Vec::new();
    let mut after = Some(String::new());
    let mut pages = 0;
    while let Some(from) = after {
        let (page, next) = host.store().job_logs(&from, 1).unwrap();
        found.extend(page);
        after = next;
        pages += 1;
    }
    assert!(pages >= 3, "{pages}");
    found.sort();
    assert_eq!(found, logs);
}

/// The files go while the rows still tell of them.
#[tokio::test]
async fn a_delete_removes_the_files_before_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    std::fs::write(&log, "out").unwrap();
    let (host, _) = host_with(agent());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.state.lock().jobs = vec![row(&log)];
    let folder = stored_output(&id);
    let results = stored_output(&format!("mcp/{id}"));
    assert!(McpOutputStore::for_session(None, &id).remove().unwrap() && !results.exists());
    let results = stored_output(&format!("mcp/{id}"));
    let files = [folder, results, log];
    let there = Arc::new(Mutex::new(None));
    *host.store().on_delete.lock() = Some(Box::new({
        let (there, files) = (there.clone(), files.clone());
        move || *there.lock() = Some(files.iter().filter(|file| file.exists()).count())
    }));
    host.delete_session(&id).await.unwrap();
    assert_eq!(*there.lock(), Some(0));
}

/// A host whose session was taken over removes nothing of it.
#[tokio::test]
async fn a_session_of_another_owner_keeps_its_files() {
    let (host, _) = host_with(agent());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let folder = stored_output(&id);
    host.store()
        .execute_batch("UPDATE ui_session_owners SET host='the new owner'");
    let error = host.delete_session(&id).await.unwrap_err();
    assert!(
        error.message.contains("taken this session over"),
        "{error:?}"
    );
    assert!(folder.exists());
    let rows: i64 = (host.store().conn.lock())
        .query_row("SELECT COUNT(*) FROM ui_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    assert!(LocalSandbox::remove_session_output_dir(&id).unwrap());
}

/// A process that dies in a delete leaves the session closed as deleted, or its log without the
/// session. The next host that opens the store removes both, and nothing else.
#[tokio::test]
async fn a_delete_cut_short_is_finished_when_the_store_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let log = dir.path().join("job.log");
    std::fs::write(&log, "out").unwrap();
    let mut ids = Vec::new();
    {
        let host = host_at(&db);
        for _ in 0..3 {
            let session = host.start_session(SessionOptions::default()).await.unwrap();
            session.set_mode("ask").unwrap();
            session.state.lock().jobs = vec![row(&log)];
            session.close().await;
            ids.push(session.id().to_string());
        }
    }
    let [cut, logged, kept] = &ids[..] else {
        unreachable!()
    };
    let folders = [cut, kept].map(|id| stored_beside(&db, id));
    let store = SessionStore::open(&db).unwrap();
    store.execute_batch(&format!(
        "UPDATE ui_sessions SET closed_reason='deleted', \
         state_json=json_set(state_json, '$.closed_reason', 'deleted') WHERE id='{cut}'; \
         DELETE FROM ui_sessions WHERE id='{logged}'; \
         INSERT INTO ui_session_owners VALUES ('{logged}', 'gone', {}, 'long ago', 1);",
        std::process::id()
    ));
    let host = host_at(&db);
    settle(|| store.unfinished_deletes().unwrap().is_empty()).await;
    assert!(!store.exists(cut).unwrap());
    for id in [cut, logged] {
        assert!(store.all_events(id).unwrap().is_empty());
        assert!(store.holder(id).unwrap().is_none());
    }
    assert!(!folders[0].exists() && !log.exists());
    // the closed one is as it was: its sandbox, its mode and its close
    assert!(folders[1].exists());
    assert_eq!(store.all_events(kept).unwrap().len(), 3);
    host.load_session(kept, None).await.unwrap();
    host.delete_session(kept).await.unwrap();
}

/// A delete that still runs, in whichever process, is left to it.
#[tokio::test]
async fn a_delete_that_still_runs_is_not_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let host = host_at(&db);
    let mut ids = Vec::new();
    for _ in 0..2 {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.set_mode("ask").unwrap();
        ids.push(session.id().to_string());
    }
    // one still has its rows, of the other only the log is left, for a reader
    host.store().execute_batch(&format!(
        "UPDATE ui_sessions SET closed_reason='deleted', \
         state_json=json_set(state_json, '$.closed_reason', 'deleted') WHERE id='{}'",
        ids[0]
    ));
    let owner = &host.inner.owner.host;
    host.store().delete_record(&ids[1], owner).unwrap();
    let other = host_at(&db);
    let mut found = other.store().unfinished_deletes().unwrap();
    found.sort();
    ids.sort();
    assert_eq!(found, ids);
    assert!(other.inner.unfinished(None).unwrap().is_empty());
    // nor by the host itself, when it deletes another session
    assert!(host.inner.unfinished(None).unwrap().is_empty());
    for id in &ids {
        assert_eq!(host.store().all_events(id).unwrap().len(), 2);
        assert_eq!(host.store().holder(id).unwrap().unwrap().host, *owner);
    }
}

/// A session closed as deleted, which a crash left, is found by no one: only its delete opens it.
#[tokio::test]
async fn a_session_whose_delete_was_cut_short_is_not_loaded_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let host = host_at(&db);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    drop(session);
    host.store().execute_batch(&format!(
        "UPDATE ui_sessions SET closed_reason='deleted', \
         state_json=json_set(state_json, '$.closed_reason', 'deleted') WHERE id='{id}'"
    ));
    let error = host.load_session(&id, None).await.err().unwrap();
    assert_eq!(error.code, UiErrorCode::SessionNotFound);
    assert!(!host.store().exists(&id).unwrap());
    assert!(host.list(&Default::default()).unwrap().sessions.is_empty());
    let errors = [
        host.summary(&id).err(),
        host.info(&id).err(),
        host.history(&id, Default::default()).err(),
        host.fork(&id, None).await.err(),
        host.set_title(&id, "x").await.err(),
    ];
    for error in errors {
        assert_eq!(error.unwrap().code, UiErrorCode::SessionNotFound);
    }
    // the delete itself opens it, and ends it
    host.delete_session(&id).await.unwrap();
    assert!(host.store().unfinished_deletes().unwrap().is_empty());
}

/// What one delete could not remove is looked at again when the host deletes another session.
#[tokio::test]
async fn a_delete_looks_again_at_what_another_left() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    std::fs::create_dir(&log).unwrap();
    let host = host_at(&dir.path().join("sessions.db"));
    let mut ids = Vec::new();
    for _ in 0..2 {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        ids.push(session.id().to_string());
        if ids.len() == 1 {
            session.state.lock().jobs = vec![row(&log)];
        }
    }
    host.delete_session(&ids[0]).await.unwrap();
    assert_eq!(host.store().unfinished_deletes().unwrap(), ids[..1]);
    std::fs::remove_dir(&log).unwrap();
    std::fs::write(&log, "written since").unwrap();
    host.delete_session(&ids[1]).await.unwrap();
    settle(|| host.store().unfinished_deletes().unwrap().is_empty()).await;
    assert!(!log.exists());
}

/// After a delete that names nothing, nothing of the session is there and nothing comes back: not when
/// something writes in its folders at that moment (as a masking its marks), not when its output is read,
/// not when a call that was given up stores its result afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_delete_nothing_is_left_and_nothing_comes_back() {
    for closed_before in [false, true] {
        let (host, _) = host_with(agent());
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let id = session.id().to_string();
        let folders = [stored_output(&id), stored_output(&format!("mcp/{id}"))];
        let log = folders[0].join("jobs/bash-1.log");
        std::fs::create_dir(folders[0].join("jobs")).unwrap();
        std::fs::write(&log, "out\n".repeat(10_000)).unwrap();
        session.state.lock().jobs = vec![row(&log)];
        session.save_state();
        // each makes files in its folder for as long as the folder is there
        let writers = folders.clone().map(|folder| {
            std::thread::spawn(move || {
                let mut made = 0_u32;
                while std::fs::write(folder.join(format!("made-{}", made % 50)), "text").is_ok() {
                    made += 1;
                    std::thread::sleep(Duration::from_micros(50));
                }
                made
            })
        });
        let (first_read, read_once) = tokio::sync::oneshot::channel::<()>();
        let reader = (!closed_before).then(|| {
            let session = session.clone();
            let mut first_read = Some(first_read);
            tokio::spawn(async move {
                let mut read = 0;
                while let Ok(part) = session.job_output("j1", Default::default()).await {
                    if part.next_position == 0 {
                        break;
                    }
                    read += 1;
                    if let Some(first) = first_read.take() {
                        let _ = first.send(());
                    }
                }
                read
            })
        });
        settle(|| folders.iter().all(|folder| folder.join("made-9").exists())).await;
        if closed_before {
            session.close().await;
        }
        // the delete comes while the output is being read, not before the first of it
        if reader.is_some() {
            read_once.await.unwrap();
        }
        let deleted = host.delete_session(&id).await.unwrap();
        assert_eq!(
            deleted,
            Default::default(),
            "closed before: {closed_before}"
        );
        for writer in writers {
            assert!(writer.join().unwrap() > 9);
        }
        if let Some(reader) = reader {
            assert!(reader.await.unwrap() > 0);
        }
        for name in [id.clone(), format!("mcp/{id}")] {
            let late = LocalSandbox::new(".").with_session_output_dir(&name);
            assert!(late.output_folder().is_err());
        }
        assert!(!folders.iter().any(|folder| folder.exists()));
    }
}

/// The store at `db` with short waits, whose lock another process holds from when the delete of a session
/// comes to its rows; the answer gives it up.
fn locked_rows(
    host: &SessionHost,
    db: &std::path::Path,
) -> Arc<Mutex<Option<rusqlite::Connection>>> {
    host.store().set_busy_step(Duration::from_millis(5));
    host.store().set_busy_limit(Duration::from_millis(40));
    let lock = Arc::new(Mutex::new(None));
    *host.store().on_delete.lock() = Some(Box::new({
        let (lock, db) = (lock.clone(), db.to_path_buf());
        move || {
            let mut lock = lock.lock();
            if lock.is_none() {
                let other = rusqlite::Connection::open(&db).unwrap();
                other.execute_batch("BEGIN IMMEDIATE").unwrap();
                *lock = Some(other);
            }
        }
    }));
    lock
}

/// The rows of a session whose files are gone cannot be removed: it is deleted all the same, and its rows
/// go when a host looks for deletes to finish.
#[tokio::test]
async fn rows_a_delete_could_not_remove_are_removed_later() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let host = host_at(&db);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.emit_made_up("plan", json!({"entries": []}));
    let id = session.id().to_string();
    let folder = stored_beside(&db, &id);
    let lock = locked_rows(&host, &db);
    let deleted = host.delete_session(&id).await.unwrap();
    assert_eq!(deleted.warnings.len(), 1, "{:?}", deleted.warnings);
    assert!(deleted.warnings[0].contains("removed later"));
    assert!(!folder.exists());
    let gone = || {
        assert!(host.list(&Default::default()).unwrap().sessions.is_empty());
        host.info(&id).unwrap_err().code
    };
    assert_eq!(gone(), UiErrorCode::SessionNotFound);
    let left = host.store().unfinished_deletes().unwrap();
    assert_eq!(left, std::slice::from_ref(&id));
    // the other process has let go
    let _ = lock.lock().as_ref().unwrap().execute_batch("ROLLBACK");
    let error = host.load_session(&id, None).await.err().unwrap();
    assert_eq!(error.code, UiErrorCode::SessionNotFound);
    settle(|| host.store().holder(&id).unwrap().is_none()).await;
    host.inner.finish_deletes(&host.factory, None);
    settle(|| host.store().unfinished_deletes().unwrap().is_empty()).await;
    assert!(host.store().all_events(&id).unwrap().is_empty());
}

/// The deletes a host was told of.
#[derive(Default)]
struct Told(parking_lot::Mutex<Vec<String>>);

impl SessionFactory for Told {
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        Err(UiError::invalid_request("no turn runs in these tests"))
    }
    fn session_deleted(&self, id: &str) {
        self.0.lock().push(id.to_string());
    }
}

/// The host is told of a delete once, when the rows are gone, also where that is only later.
#[tokio::test]
async fn a_delete_that_is_finished_later_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let told = Arc::new(Told::default());
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&db).unwrap()),
        factory: told.clone(),
        jobs: Arc::new(crate::session::NoJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let lock = locked_rows(&host, &db);
    host.delete_session(&id).await.unwrap();
    let _ = lock.lock().as_ref().unwrap().execute_batch("ROLLBACK");
    settle(|| host.store().holder(&id).unwrap().is_none()).await;
    host.inner.finish_deletes(&host.factory, None);
    settle(|| host.store().unfinished_deletes().unwrap().is_empty()).await;
    settle(|| !told.0.lock().is_empty()).await;
    assert_eq!(*told.0.lock(), [id]);
}

/// Nothing goes while the row cannot say that a delete was begun: the session stays, closed.
#[tokio::test]
async fn a_delete_the_store_refuses_from_the_start_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let host = host_at(&db);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let folder = stored_beside(&db, &id);
    host.store().execute_batch(
        "CREATE TRIGGER refuse BEFORE UPDATE ON ui_sessions WHEN NEW.closed_reason='deleted' \
         BEGIN SELECT RAISE(ABORT, 'no'); END",
    );
    host.delete_session(&id).await.unwrap_err();
    assert!(folder.join("grep-1.out").exists());
    assert_eq!(host.list(&Default::default()).unwrap().sessions.len(), 1);
    let loaded = host.load_session(&id, None).await.unwrap().session;
    host.store().execute_batch("DROP TRIGGER refuse");
    drop(loaded);
    host.delete_session(&id).await.unwrap();
    assert!(!folder.exists());
}

/// A row that is not JSON takes no other session out of the list, and can be deleted, also when its
/// delete was begun before.
#[tokio::test]
async fn a_row_that_is_not_json_leaves_the_list_whole_and_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let mut ids = Vec::new();
    {
        let host = host_at(&db);
        for _ in 0..3 {
            let session = host.start_session(SessionOptions::default()).await.unwrap();
            session.close().await;
            ids.push(session.id().to_string());
        }
    }
    let host = host_at(&db);
    // (with this host open already: a host that opens the store finishes such a delete itself)
    host.store().execute_batch(&format!(
        "UPDATE ui_sessions SET state_json='{{\"mode\": \"asi' WHERE id IN ('{}', '{}');
         UPDATE ui_sessions SET closed_reason='deleted' WHERE id='{}';",
        ids[0], ids[1], ids[1],
    ));
    let listed = || -> Vec<String> {
        let sessions = host.list_sessions().unwrap();
        sessions.into_iter().map(|s| s.session_id).collect()
    };
    assert_eq!(listed(), [ids[2].clone()]);
    // the one whose delete was begun first: the other delete would finish it
    for id in ids[..2].iter().rev() {
        host.delete_session(id).await.unwrap();
        let gone = host.delete_session(id).await.unwrap_err();
        assert_eq!(gone.code, UiErrorCode::SessionNotFound);
    }
    assert_eq!(listed(), [ids[2].clone()]);
}

/// A delete of a session whose begun delete this host is finishing waits for that, and finds it gone.
#[tokio::test]
async fn a_delete_waits_while_the_host_finishes_the_same_delete() {
    let dir = tempfile::tempdir().unwrap();
    let host = host_at(&dir.path().join("sessions.db"));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    drop(session);
    let store = host.store();
    store.execute_batch("UPDATE ui_sessions SET closed_reason='deleted'");
    let (entered, finishing) = std::sync::mpsc::channel();
    let (go_on, release) = std::sync::mpsc::channel::<()>();
    *store.on_remove_files.lock() = Some(Box::new(move || {
        let _ = entered.send(());
        let _ = release.recv();
    }));
    host.inner.finish_deletes(&host.factory, None);
    finishing.recv().unwrap();
    let deleting = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.delete_session(&id).await }
    });
    let users = || {
        host.inner
            .load_locks
            .lock()
            .get(&id)
            .map_or(0, |lock| lock.users)
    };
    while !deleting.is_finished() && users() < 2 {
        tokio::task::yield_now().await;
    }
    go_on.send(()).unwrap();
    let gone = deleting.await.unwrap().unwrap_err();
    assert_eq!(gone.code, UiErrorCode::SessionNotFound, "{gone:?}");
    assert!(store.unfinished_deletes().unwrap().is_empty());
    // the thread that finished lets go of the lock before it gives back its count
    for _ in 0..1_000 {
        if users() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(users(), 0);
}

/// A claim for an unfinished delete is given back also when the finishing never runs (its thread
/// cannot be spawned), and when looking at the others fails after it was made.
#[tokio::test]
async fn a_claim_for_an_unfinished_delete_is_given_back_on_every_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let host = host_at(&db);
    let store = host.store();
    store.create_session("a", &Default::default()).unwrap();
    store.execute_batch("UPDATE ui_sessions SET closed_reason='deleted' WHERE id='a'");
    let claimed = host.inner.unfinished(None).unwrap();
    assert!(store.holder("a").unwrap().is_some());
    drop(claimed);
    assert_eq!(store.holder("a").unwrap(), None);
    // the holder of the next one cannot be read
    store.execute_batch(
        "INSERT INTO ui_session_owners(session_id, host, pid, start_token, claimed_ms) \
         VALUES ('b', 'h', 'no number', NULL, 0)",
    );
    assert!(host.inner.unfinished(None).is_err());
    assert_eq!(store.holder("a").unwrap(), None);
}

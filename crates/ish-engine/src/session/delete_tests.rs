//! What a delete removes, in which order, and how one that was cut short is finished.

use super::tests::{host_with, ScriptModel, TestFactory};
use super::*;
use ish_caps::mcp::McpOutputStore;
use ish_caps::LocalSandbox;
use ish_data_plane::events::SessionOptions;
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
    fn end_all(&self, _session_id: &str) -> JobsEnded {
        self.calls.lock().push("end");
        JobsEnded {
            ended: Vec::new(),
            left: vec![4_242],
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

async fn settle(mut done: impl FnMut() -> bool) {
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
        procs: vec![(pid, start)],
        ..row(&folder.join("none.log"))
    }];
    host.store().execute_batch(&format!(
        "UPDATE ui_sessions SET state_json='{}'",
        serde_json::to_string(&state).unwrap()
    ));
    let mut left = host.delete_session(&id).await.unwrap();
    left.sort_unstable();
    let mut expected = vec![4_242, pid];
    expected.sort_unstable();
    assert_eq!(left, expected);
    assert_eq!(*jobs.calls.lock(), ["cancel", "end"]);
    assert!(!folder.exists());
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
    assert!(McpOutputStore::for_session(&id).remove().unwrap() && !results.exists());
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
    assert!(host.delete_session(&id).await.is_err());
    assert!(folder.exists());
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
    let folders = [cut, kept].map(|id| stored_output(id));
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
    // the closed one is as it was
    assert!(folders[1].exists());
    assert_eq!(store.all_events(kept).unwrap().len(), 2);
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
    for id in &ids {
        other.inner.finish_delete(id).unwrap();
        assert_eq!(host.store().all_events(id).unwrap().len(), 1);
        assert_eq!(host.store().holder(id).unwrap().unwrap().host, *owner);
    }
}

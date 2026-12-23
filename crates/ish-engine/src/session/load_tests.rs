//! What a session that is being loaded, and one that is closing, makes of its turns and jobs.

use super::lifecycle_tests::quiet_factory;
use super::tests::{response, text, ScriptModel, TestFactory};
use super::*;
use tokio::sync::broadcast;

type Adopt = dyn Fn(&broadcast::Sender<JobNotice>, &[JobRecord]) -> Vec<JobRecord> + Send + Sync;

/// A job host whose notices the test sends, and whose check of recorded jobs is the test's.
struct ToldJobs {
    tx: broadcast::Sender<JobNotice>,
    adopt: Box<Adopt>,
}

impl ToldJobs {
    fn new(
        adopt: impl Fn(&broadcast::Sender<JobNotice>, &[JobRecord]) -> Vec<JobRecord>
            + Send
            + Sync
            + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            tx: broadcast::channel(2).0,
            adopt: Box::new(adopt),
        })
    }
}

impl JobHost for ToldJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.tx.subscribe()
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        Vec::new()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        Err(jobs::job_not_found(job_id))
    }
    fn end_all(&self, _session_id: &str) -> JobsEnded {
        JobsEnded::default()
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        (self.adopt)(&self.tx, recorded)
    }
}

fn record(job_id: &str) -> JobRecord {
    let job = json!({"job_id": job_id, "pid": 1, "command": "serve", "started_at": 1,
        "state": "running"});
    serde_json::from_value(job).unwrap()
}

fn host_of(
    store: &Arc<SessionStore>,
    factory: Arc<dyn SessionFactory>,
    jobs: Arc<dyn JobHost>,
) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory,
        jobs,
    })
}

/// A stored session whose process recorded job `job_id` and ended without closing it.
async fn left_with(store: &Arc<SessionStore>, job_id: &str) -> String {
    let host = host_of(store, quiet_factory(), Arc::new(NoJobs));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.state.lock().jobs.push(record(job_id));
    session.save_state();
    session.id().to_string()
}

/// The next event of `kind` in `cursor`.
async fn next_of(cursor: &mut EventCursor, kind: &str) -> CoreEvent {
    let found = async {
        loop {
            let event = cursor.next().await.expect("the session is open");
            if event.kind == kind {
                return event;
            }
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(30), found).await;
    found.unwrap_or_else(|_| panic!("no {kind}"))
}

/// Whoever finds a session while it is loaded starts no turn in it: its last turn may still get its
/// end, and its jobs are not taken over yet.
#[tokio::test]
async fn no_turn_starts_in_a_session_that_is_being_loaded() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let id = left_with(&store, "j1").await;
    let (entered, checked) = std::sync::mpsc::channel();
    let (go_on, waits) = std::sync::mpsc::channel::<()>();
    let (entered, waits) = (Mutex::new(entered), Mutex::new(waits));
    let jobs = ToldJobs::new(move |_, recorded| {
        entered.lock().send(()).unwrap();
        let _ = waits.lock().recv_timeout(Duration::from_secs(60));
        recorded.to_vec()
    });
    let model = ScriptModel::new(vec![response(Some("done"), vec![])]);
    let host = host_of(&store, TestFactory::new(model, vec![]), jobs);
    let loading = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.load_session(&id, None).await.map(drop) }
    });
    let checked = tokio::task::spawn_blocking(move || {
        checked.recv_timeout(Duration::from_secs(60)).unwrap();
    });
    checked.await.unwrap();
    let session = host.session(&id).unwrap();
    let refused = session.prompt(text("go")).await.err().unwrap();
    assert_eq!(refused.code, UiErrorCode::TurnRunning);
    go_on.send(()).unwrap();
    loading.await.unwrap().unwrap();
    let end = session.prompt(text("go")).await.unwrap().finish().await;
    assert_eq!(end.unwrap().payload["stop_reason"], "end_turn");
}

//! What a session that is being loaded, and one that is closing, makes of its turns and jobs.

use super::lifecycle_tests::quiet_factory;
use super::tests::{response, text, ScriptModel, TestFactory};
use super::*;

type Adopt = dyn Fn(&broadcast::Sender<JobNotice>, &[JobRecord]) -> Vec<JobRecord> + Send + Sync;

/// A job host whose notices the test sends, on a channel of two, and whose check of recorded jobs is
/// the test's.
struct ToldJobs {
    tx: broadcast::Sender<JobNotice>,
    /// What it knows of its jobs.
    known: Mutex<Vec<JobNotice>>,
    /// The threads that asked for a list.
    listed_on: Mutex<Vec<std::thread::ThreadId>>,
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
            known: Mutex::default(),
            listed_on: Mutex::default(),
            adopt: Box::new(adopt),
        })
    }
}

impl JobHost for ToldJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.tx.subscribe()
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        self.listed_on.lock().push(std::thread::current().id());
        Vec::new()
    }
    fn now(&self, _session_id: &str) -> Vec<JobNotice> {
        self.known.lock().clone()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        Ok(JobEnd {
            job_id: job_id.into(),
            exit_code: Some(143),
            signal: Some("SIGTERM".into()),
        })
    }
    fn end_all(&self, _session_id: &str, _within: Duration) -> JobsEnded {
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

/// A stored session whose process recorded these jobs and ended without closing it.
async fn left_with(store: &Arc<SessionStore>, job_ids: &[&str]) -> String {
    let host = host_of(store, quiet_factory(), Arc::new(NoJobs));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.state.lock().jobs = job_ids.iter().map(|id| record(id)).collect();
    session.save_state();
    session.id().to_string()
}

fn started(session: &Session, job_id: &str) -> JobNotice {
    JobNotice::Started {
        session_id: session.id().into(),
        job: record(job_id).info(),
        start_token: None,
        control: None,
        procs: Vec::new(),
    }
}

fn ended(session_id: &str, job_id: &str, exit_code: i64) -> JobNotice {
    JobNotice::Ended {
        session_id: session_id.into(),
        job_id: job_id.into(),
        exit_code: Some(exit_code),
        signal: None,
    }
}

fn warning(session: &Session, code: &str) -> JobNotice {
    JobNotice::Warning {
        session_id: session.id().into(),
        code: code.into(),
        message: String::new(),
        pids: Vec::new(),
    }
}

/// The starts and ends of jobs in the log up to the first event `last` accepts: job, `start` or its
/// exit code.
async fn told(session: &Arc<Session>, last: impl Fn(&CoreEvent) -> bool) -> Vec<(String, Value)> {
    let mut cursor = session.events(None);
    let mut told = Vec::new();
    let reading = async {
        loop {
            let event = cursor.next().await.expect("the session is open");
            let job = event.payload["job_id"].as_str().unwrap_or_default();
            match event.kind.as_str() {
                kind::BACKGROUND_JOB_STARTED => told.push((job.to_string(), json!("start"))),
                kind::BACKGROUND_JOB_ENDED => {
                    told.push((job.to_string(), event.payload["exit_code"].clone()));
                }
                _ => {}
            }
            if last(&event) {
                return;
            }
        }
    };
    let read = tokio::time::timeout(Duration::from_secs(30), reading).await;
    assert!(read.is_ok(), "the log ends with {told:?}");
    told
}

fn job(id: &str, what: Value) -> (String, Value) {
    (id.into(), what)
}

/// Whoever finds a session while it is loaded starts no turn in it: its last turn may still get its
/// end, and its jobs are not taken over yet.
#[tokio::test]
async fn no_turn_starts_in_a_session_that_is_being_loaded() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let id = left_with(&store, &["j1"]).await;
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

/// A job that ended while ish was away is announced with the code its supervisor gave, and one that
/// ends right after its check is not missed.
#[tokio::test]
async fn the_end_of_a_recorded_job_is_told_with_its_code() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let id = left_with(&store, &["away", "late"]).await;
    let jobs = ToldJobs::new({
        let id = id.clone();
        move |tx, recorded| {
            let mut checked = recorded.to_vec();
            checked[0].state = "exited".into();
            checked[0].exit_code = Some(137);
            checked[0].signal = Some("SIGKILL".into());
            let _ = tx.send(ended(&id, "late", 5));
            checked
        }
    });
    let host = host_of(&store, quiet_factory(), jobs);
    let session = host.load_session(&id, None).await.unwrap().session;
    let late = |event: &CoreEvent| event.payload["job_id"] == "late";
    let told = told(&session, late).await;
    assert_eq!(told, [job("away", json!(137)), job("late", json!(5))]);
    let events = host.stored_events(&id, 0).unwrap();
    let away = events
        .iter()
        .find(|event| event.payload["job_id"] == "away");
    assert_eq!(away.unwrap().payload["signal"], "SIGKILL");
}

/// `end_job` that is faster than the notices of the job: its start is in the log before its end, and
/// each once.
#[tokio::test]
async fn a_job_ended_before_its_notices_came_is_told_once_and_in_order() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let jobs = ToldJobs::new(|_, recorded| recorded.to_vec());
    let host = host_of(&store, quiet_factory(), jobs.clone());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    *jobs.known.lock() = vec![started(&session, "j1")];
    session.end_job("j1").await.unwrap();
    for notice in [started(&session, "j1"), ended(session.id(), "j1", 143)] {
        jobs.tx.send(notice).unwrap();
    }
    tokio::task::yield_now().await;
    jobs.tx.send(warning(&session, "last")).unwrap();
    let told = told(&session, |event| event.payload["code"] == "last").await;
    assert_eq!(told, [job("j1", json!("start")), job("j1", json!(143))]);
}

/// Notices that were lost, since the listener was too slow, are made up for by what the host knows.
#[tokio::test]
async fn lost_notices_of_jobs_are_made_up_for() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let jobs = ToldJobs::new(|_, recorded| recorded.to_vec());
    let host = host_of(&store, quiet_factory(), jobs.clone());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    jobs.tx.send(started(&session, "forgotten")).unwrap();
    let first = |event: &CoreEvent| event.kind == kind::BACKGROUND_JOB_STARTED;
    told(&session, first).await;
    let known = vec![
        started(&session, "quick"),
        ended(session.id(), "quick", 3),
        started(&session, "runs"),
    ];
    // on this one thread the listener reads nothing before all are sent
    for notice in known.iter().cloned() {
        jobs.tx.send(notice).unwrap();
    }
    for code in ["one", "two"] {
        jobs.tx.send(warning(&session, code)).unwrap();
    }
    *jobs.known.lock() = known;
    let over = |event: &CoreEvent| {
        event.kind == kind::BACKGROUND_JOB_ENDED && event.payload["job_id"] == "forgotten"
    };
    let told = told(&session, over).await;
    assert_eq!(
        told,
        [
            job("forgotten", json!("start")),
            job("quick", json!("start")),
            job("quick", json!(3)),
            job("runs", json!("start")),
            job("forgotten", Value::Null),
        ]
    );
    let state = store.load_state(session.id()).unwrap().unwrap();
    let states: Vec<_> = state.jobs.iter().map(|job| job.state.as_str()).collect();
    assert_eq!(states, ["exited", "exited", "running"]);
}

/// A list of jobs can wait for a call that was cancelled: neither the end of a turn nor a read of a
/// job's output waits for it on the runtime's thread.
#[tokio::test]
async fn jobs_are_not_listed_on_the_thread_of_the_runtime() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let jobs = ToldJobs::new(|_, recorded| recorded.to_vec());
    let model = ScriptModel::new(vec![response(Some("done"), vec![])]);
    let host = host_of(&store, TestFactory::new(model, vec![]), jobs.clone());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.prompt(text("go")).await.unwrap().finish().await;
    let ended_on = std::mem::take(&mut *jobs.listed_on.lock());
    assert!(!ended_on.is_empty());
    let unknown = session.job_output("j1", Default::default()).await;
    assert_eq!(unknown.unwrap_err().code, UiErrorCode::JobNotFound);
    let read_on = std::mem::take(&mut *jobs.listed_on.lock());
    assert!(!read_on.is_empty());
    let here = std::thread::current().id();
    assert!(!ended_on.contains(&here) && !read_on.contains(&here));
}

/// A change of the state alone that the store refuses is answered with what the store says: the
/// session is not closed.
#[tokio::test]
async fn a_state_the_store_refuses_is_answered_with_the_stores_error() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_of(&store, quiet_factory(), Arc::new(NoJobs));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    store.execute_batch(
        "CREATE TRIGGER refuse BEFORE UPDATE ON ui_sessions
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    let change = |state: &mut SessionState, _: &mut Vec<(String, Value)>| {
        state.title = Some("new".into());
        Ok::<_, UiError>(())
    };
    let refused = session.commit(change).unwrap_err();
    assert!(refused.message.contains("disk full"), "{}", refused.message);
    store.execute_batch("DROP TRIGGER refuse");
    assert_eq!(session.state.lock().title, None);
    session.commit(change).unwrap();
}

/// An agent called `name`.
struct Named(&'static str, Arc<TestFactory>);

impl SessionFactory for Named {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.1.build_turn(build)
    }
    fn agent_info(&self) -> (String, String) {
        (self.0.into(), String::new())
    }
}

/// A delete by another agent that waited for a load of the session finds that it is not its own.
#[tokio::test]
async fn a_delete_does_not_take_another_agents_session_that_became_live() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let named = |name| Arc::new(Named(name, quiet_factory()));
    let host = host_of(&store, named("one"), Arc::new(NoJobs));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    drop(session);
    let loading = host.inner.lock_session(&id).await;
    let deleting = tokio::spawn({
        let (other, id) = (host.with_factory(named("two")), id.clone());
        async move { other.delete_session(&id).await }
    });
    // until the delete waits for the lock too
    while host.inner.load_locks.lock()[&id].users < 2 {
        tokio::task::yield_now().await;
    }
    let loaded = host
        .load_session_locked(&id, LoadOptions::default(), None, false, false)
        .await
        .unwrap();
    drop(loading);
    let refused = deleting.await.unwrap().unwrap_err();
    assert_eq!(refused.code, UiErrorCode::SessionNotFound);
    assert!(!loaded.session.is_closed());
}

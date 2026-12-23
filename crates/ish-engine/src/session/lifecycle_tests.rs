//! Session lifecycle races: a reader live during a close, a load during a close, a close or create
//! whose caller stops waiting half way, and a log read after the session was loaded again.
//!
//! The close is paused at a known point by a job host whose `end_all` waits for the test, so each
//! race is taken in one fixed order.

use super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::*;
use futures::FutureExt;
use ish_data_plane::events::{JobInfo, UiErrorCode};
use tokio::sync::broadcast;

/// A job host whose `end_all` (the session close's job step) tells the test it was reached, then
/// waits until the test releases it, and reports one ended job.
struct GateJobs {
    notices: broadcast::Sender<JobNotice>,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

pub(crate) struct Gate {
    pub entered: oneshot::Receiver<()>,
    pub release: std::sync::mpsc::Sender<()>,
}

fn gate_jobs() -> (Arc<GateJobs>, Gate) {
    let (entered_tx, entered) = oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let jobs = Arc::new(GateJobs {
        notices: broadcast::channel(16).0,
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    (jobs, Gate { entered, release })
}

impl JobHost for GateJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.notices.subscribe()
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        Vec::new()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        Err(jobs::job_not_found(job_id))
    }
    fn end_all(&self, _session_id: &str) -> JobsEnded {
        let entered = self.entered.lock().take();
        let release = self.release.lock().take();
        let (Some(entered), Some(release)) = (entered, release) else {
            return JobsEnded::default();
        };
        let _ = entered.send(());
        let _ = release.recv();
        JobsEnded {
            ended: vec![JobEnd {
                job_id: "j1".into(),
                exit_code: Some(0),
                signal: None,
            }],
            ..Default::default()
        }
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded.to_vec()
    }
}

pub(crate) fn gated_host(
    store: Arc<SessionStore>,
    factory: Arc<dyn SessionFactory>,
) -> (SessionHost, Gate) {
    let (jobs, gate) = gate_jobs();
    let host = SessionHost::new(SessionHostConfig {
        store,
        factory,
        jobs,
    });
    (host, gate)
}

/// Returns once a second user waits for the load lock of `id` behind the one that holds it (a
/// load behind a close), or `done()` says the waiting is over.
pub(crate) async fn load_waits_or(host: &SessionHost, id: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let waiting = host
            .inner
            .load_locks
            .lock()
            .get(id)
            .is_some_and(|lock| lock.users >= 2);
        if waiting || done() {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "the load never ran");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Take the load lock of `id` and keep it until the returned value is dropped.
pub(crate) async fn hold_load_lock(host: &SessionHost, id: &str) -> impl Drop + Send {
    host.inner.lock_session(id).await
}

pub(crate) fn quiet_factory() -> Arc<TestFactory> {
    TestFactory::new(ScriptModel::new(vec![]), vec![])
}

/// Everything the cursor has without waiting; panics when it ends instead of waiting.
fn take_ready(cursor: &mut EventCursor, seen: &mut Vec<CoreEvent>) {
    loop {
        match cursor.next().now_or_never() {
            Some(Some(event)) => seen.push(event),
            Some(None) => panic!(
                "the stream ended before session_closed, after {:?}",
                seen.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>()
            ),
            None => return,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_live_during_a_close_receives_every_event_of_the_close_then_ends() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (host, gate) = gated_host(store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.set_mode("ask").unwrap();
    let mut cursor = session.events(None);
    let mut seen = Vec::new();
    take_ready(&mut cursor, &mut seen);
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    // The close has begun and is ending the jobs: the reader is caught up and must wait.
    gate.entered.await.unwrap();
    assert!(session.is_closed());
    take_ready(&mut cursor, &mut seen);
    gate.release.send(()).unwrap();
    while let Some(event) = cursor.next().await {
        seen.push(event);
    }
    closing.await.unwrap();
    let kinds: Vec<&str> = seen.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds[kinds.len() - 2..],
        ["background_job_ended", "session_closed"],
        "{kinds:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_during_a_turn_waiting_on_a_permission_ends_the_turn_cancelled_before_session_closed(
) {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "x"}))]),
        response(Some("done"), vec![]),
    ]);
    let factory = TestFactory::new(model, vec![FixedTool::new("bash", false, "ran")]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (host, gate) = gated_host(store, factory);
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            ..SessionOptions::default()
        })
        .await
        .unwrap();
    let mut log = session.events(None);
    let mut turn = session.prompt(text("go")).await.unwrap();
    loop {
        let event = turn.next().await.expect("the turn asks first");
        if event.kind == kind::PERMISSION_REQUESTED {
            break;
        }
    }
    let mut seen = Vec::new();
    take_ready(&mut log, &mut seen);
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    gate.entered.await.unwrap();
    take_ready(&mut log, &mut seen);
    gate.release.send(()).unwrap();
    let mut turn_events = Vec::new();
    while let Some(event) = turn.next().await {
        turn_events.push(event);
    }
    let end = turn_events.last().expect("the turn's own end");
    assert_eq!(end.kind, kind::TURN_END, "{turn_events:?}");
    assert_eq!(end.payload["stop_reason"], "cancelled", "{end:?}");
    while let Some(event) = log.next().await {
        seen.push(event);
    }
    closing.await.unwrap();
    let kinds: Vec<&str> = seen.iter().map(|e| e.kind.as_str()).collect();
    let turn_end = kinds
        .iter()
        .position(|k| *k == "turn_end")
        .expect("turn_end");
    assert_eq!(kinds.last(), Some(&"session_closed"), "{kinds:?}");
    assert!(turn_end < kinds.len() - 1, "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_during_a_close_waits_for_it_and_the_close_never_removes_the_loaded_session() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (host, gate) = gated_host(store.clone(), quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let closing = tokio::spawn({
        let host = host.clone();
        let id = id.clone();
        async move { host.close_session(&id).await }
    });
    gate.entered.await.unwrap();
    let loading = tokio::spawn({
        let host = host.clone();
        let id = id.clone();
        async move { host.load_session(&id, None).await }
    });
    load_waits_or(&host, &id, || loading.is_finished()).await;
    gate.release.send(()).unwrap();
    closing.await.unwrap().unwrap();
    let loaded = loading.await.unwrap().unwrap();
    assert!(
        !loaded.session.is_closed(),
        "the load returned the closing session"
    );
    let live = host.session(&id).expect("the loaded session is live");
    assert!(Arc::ptr_eq(&live, &loaded.session));
    // its log continues after the old close, with no sequence taken twice
    loaded.session.set_mode("ask").unwrap();
    let events = store.all_events(&id).unwrap();
    let sequences: Vec<u64> = events.iter().map(|e| e.sequence).collect();
    assert_eq!(
        sequences,
        (1..=sequences.len() as u64).collect::<Vec<_>>(),
        "{events:?}"
    );
    assert_eq!(events.last().unwrap().kind, kind::MODE_CHANGED);
    assert!(events.iter().any(|e| e.kind == kind::SESSION_CLOSED));
    loaded.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_whose_caller_stops_waiting_still_finishes() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (host, gate) = gated_host(store.clone(), quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    {
        let close = host.close_session(&id);
        tokio::pin!(close);
        tokio::select! {
            _ = &mut close => panic!("the close ended before its job step"),
            entered = gate.entered => entered.unwrap(),
        }
        // the caller goes away here (a client that disconnected)
    }
    gate.release.send(()).unwrap();
    // a second close waits for the first, or finds the session gone
    let _ = host.close_session(&id).await;
    let events = store.all_events(&id).unwrap();
    assert_eq!(
        events.last().map(|e| e.kind.as_str()),
        Some(kind::SESSION_CLOSED),
        "{events:?}"
    );
    assert_eq!(
        store
            .load_state(&id)
            .unwrap()
            .unwrap()
            .closed_reason
            .as_deref(),
        Some("closed")
    );
    assert_eq!(
        host.session(&id).err().map(|e| e.code),
        Some(UiErrorCode::SessionNotFound)
    );
    assert!(session.shutdown.is_cancelled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_whose_caller_stops_waiting_closes_the_session_it_made() {
    // An HTTP MCP server that accepts and holds connections until the test lets them go.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, mut accepted) = tokio::sync::mpsc::unbounded_channel();
    let (hang_up, hang_up_rx) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (connection, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        let _ = hang_up_rx.recv();
        drop(connection);
        drop(listener);
    });
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory: quiet_factory(),
        jobs: Arc::new(NoJobs),
    });
    let options = SessionOptions {
        mcp_servers: vec![McpServerSpec {
            name: "held".into(),
            transport: "http".into(),
            command: None,
            args: vec![],
            env: vec![],
            url: Some(format!("http://127.0.0.1:{port}/mcp")),
            headers: vec![],
            timeout: None,
        }],
        ..SessionOptions::default()
    };
    {
        let start = host.start_session(options);
        tokio::pin!(start);
        tokio::select! {
            _ = &mut start => panic!("the create ended before its MCP server answered"),
            _ = accepted.recv() => {}
        }
        // the caller goes away while the session's MCP server starts
    }
    assert_eq!(host.inner.live.lock().len(), 1, "the session is being made");
    hang_up.send(()).unwrap();
    server.join().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !host.inner.live.lock().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the session nobody was given stayed live"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let sessions = store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    let id = &sessions[0].session_id;
    assert_eq!(
        store
            .load_state(id)
            .unwrap()
            .unwrap()
            .closed_reason
            .as_deref(),
        Some("closed")
    );
}

#[tokio::test]
async fn the_log_of_a_session_loaded_again_continues_past_the_earlier_close() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    let loaded = host.load_session(&id, None).await.unwrap();
    let mut cursor = loaded.session.events(None);
    loaded.session.set_mode("ask").unwrap();
    loaded.session.close().await;
    let mut kinds = Vec::new();
    while let Some(event) = cursor.next().await {
        kinds.push(event.kind);
    }
    assert_eq!(
        kinds,
        ["session_closed", "mode_changed", "session_closed"],
        "{kinds:?}"
    );
    // a cursor of the earlier open ends with its own close
    let mut old = session.events(None);
    let mut old_kinds = Vec::new();
    while let Some(event) = old.next().await {
        old_kinds.push(event.kind);
    }
    assert_eq!(old_kinds, ["session_closed"]);
}

/// A waiter on a session's turns is told when one is over, and by then no turn is running.
#[tokio::test]
async fn the_end_of_a_turn_is_told_once_no_turn_is_running() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let over = session.turn_over().notified();
    tokio::pin!(over);
    over.as_mut().enable();
    let mut turn = session.prompt(text("go")).await.unwrap().into_cursor();
    assert!(session.turn_running());
    while turn.next().await.is_some() {}
    tokio::time::timeout(Duration::from_secs(10), over)
        .await
        .expect("the end of the turn was not told");
    assert!(!session.turn_running());
    session.close().await;
}

#[tokio::test]
async fn a_closed_session_refuses_changes_and_writes_nothing_into_the_log_of_its_next_open() {
    let (host, _jobs) = host_with(quiet_factory());
    let store = host.store().clone();
    let old = host.start_session(SessionOptions::default()).await.unwrap();
    let id = old.id().to_string();
    old.close().await;
    for refused in [
        old.set_mode("ask").err(),
        old.set_config("effort", json!("low")).err(),
        old.end_job("j1").await.err(),
        old.prompt(text("go")).await.err(),
    ] {
        let refused = refused.expect("a closed session takes no change");
        assert_eq!(refused.code, UiErrorCode::InvalidRequest, "{refused:?}");
        assert_eq!(refused.message, format!("session '{id}' is closed"));
    }
    let loaded = host.load_session(&id, None).await.unwrap();
    assert!(!Arc::ptr_eq(&loaded.session, &old));
    // What still runs for the earlier open (a turn that outlived the close's wait) reaches neither
    // the log nor the stored state: both are the new open's.
    let late = old.emit(kind::WARNING, json!({"message": "late"}));
    assert_eq!(late.event_id, "", "{late:?}");
    loaded.session.set_mode("ask").unwrap();
    old.state.lock().mode = "readonly".into();
    old.save_state();
    let events = store.all_events(&id).unwrap();
    let sequences: Vec<u64> = events.iter().map(|e| e.sequence).collect();
    assert_eq!(
        sequences,
        (1..=sequences.len() as u64).collect::<Vec<_>>(),
        "{events:?}"
    );
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["session_closed", "mode_changed"]);
    assert_eq!(store.load_state(&id).unwrap().unwrap().mode, "ask");
    loaded.session.close().await;
}

/// A tool whose call does not stop when its run is cancelled, and never returns.
struct StuckTool {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ToolBackend for StuckTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "never returns"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.started.notify_one();
        std::future::pending().await
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        false
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// A factory whose sessions keep their jobs when they close (an isolated sandbox): the close has
/// no job step between its wait for the turn and `session_closed`.
struct KeepJobs(Arc<TestFactory>);

impl SessionFactory for KeepJobs {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn end_jobs_on_close(&self) -> bool {
        false
    }
}

/// The close waits longer for its turn than the turn waits for a cancelled call, so the turn's
/// own end is in the log before `session_closed` (time is paused: the waits take none).
#[tokio::test(start_paused = true)]
async fn a_turn_stuck_in_a_call_that_does_not_stop_ends_in_the_log_before_session_closed() {
    assert!(CLOSE_TURN_WAIT > crate::batch::CANCELLED_CALL_GRACE);
    let started = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "bash", json!({}))])]);
    let tool = Arc::new(StuckTool {
        started: started.clone(),
    });
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory: Arc::new(KeepJobs(TestFactory::new(model, vec![tool]))),
        jobs: Arc::new(NoJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let _turn = session.prompt(text("go")).await.unwrap();
    started.notified().await;
    session.close().await;
    let events = store.all_events(&id).unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    let turn_end = kinds
        .iter()
        .position(|k| *k == "turn_end")
        .unwrap_or_else(|| panic!("no turn_end: {kinds:?}"));
    assert_eq!(events[turn_end].payload["stop_reason"], "cancelled");
    assert_eq!(kinds.last(), Some(&"session_closed"), "{kinds:?}");
    assert_eq!(turn_end, kinds.len() - 2, "{kinds:?}");
}

#[tokio::test]
async fn the_history_of_a_stored_session_is_the_same_read_a_page_at_a_time() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    // chunks of a first attempt end right at a page of the store; their retry starts the next
    let before = STORED_PAGE - 3;
    for n in 0..before {
        session.emit(kind::WARNING, json!({"message": n}));
    }
    for _ in 0..3 {
        session.emit(kind::TOKEN, json!({"text": "a", "attempt": 0}));
    }
    assert_eq!(session.last_sequence() as usize, STORED_PAGE);
    session.emit(kind::STREAM_RETRY, json!({"attempt": 1}));
    session.emit(kind::TOKEN, json!({"text": "b", "attempt": 1}));
    session.close().await;
    let raw = host.stored_events(&id, 0).unwrap();
    assert_eq!(raw.len(), STORED_PAGE + 3);
    // the view: the log without the three chunks the retry replaced (the last three events of
    // the store's first page), in order
    let history = host.stored_history(&id).unwrap();
    let first_page = STORED_PAGE as u64;
    let expected: Vec<u64> = (1..=first_page + 3)
        .filter(|sequence| !(first_page - 2..=first_page).contains(sequence))
        .collect();
    let viewed: Vec<u64> = history.iter().map(|event| event.sequence).collect();
    assert_eq!(viewed, expected);
    assert!(history
        .iter()
        .all(|event| event.kind != kind::TOKEN || event.payload["text"] == "b"));
    assert!(host
        .stored_events(&id, STORED_PAGE as u64 + 3)
        .unwrap()
        .is_empty());
}

/// An MCP server of a session is a program of this machine: it starts in the session's folder when the session works on
/// this machine, and never in a folder that only has the name of one inside the session's sandbox.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_server_starts_in_no_folder_named_like_one_of_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().canonicalize().unwrap();
    let (cwd, said) = (folder.to_string_lossy().into_owned(), folder.join("said"));
    for (files, inside) in [
        (SessionFiles::Machine, true),
        (SessionFiles::Several, false),
    ] {
        let factory = FnSessionFactory {
            files,
            ..FnSessionFactory::new(|_| Err(UiError::new(UiErrorCode::InvalidRequest, "no turn")))
        };
        let (host, _) = host_with(Arc::new(factory));
        let spec = McpServerSpec {
            name: "tells".into(),
            transport: "stdio".into(),
            command: Some("/bin/sh".into()),
            args: vec!["-c".into(), format!("pwd -P >'{}'", said.display())],
            env: vec![],
            url: None,
            headers: vec![],
            timeout: None,
        };
        let _ = host
            .start_session(SessionOptions {
                cwd: Some(cwd.clone()),
                mcp_servers: vec![spec],
                ..SessionOptions::default()
            })
            .await;
        let started_in = std::fs::read_to_string(&said).unwrap();
        assert_eq!(started_in.trim() == cwd, inside, "{started_in}");
        std::fs::remove_file(&said).unwrap();
    }
}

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
/// waits until the test releases it, and reports one ended job. A call that the close cancelled left it:
/// the session learns of its start from [`JobHost::now`].
struct GateJobs {
    notices: broadcast::Sender<JobNotice>,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    left_in: Mutex<Option<String>>,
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
        left_in: Mutex::default(),
    });
    (jobs, Gate { entered, release })
}

impl JobHost for GateJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.notices.subscribe()
    }
    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        let left = self.left_in.lock().as_deref() == Some(session_id);
        let job = json!({"job_id": "j1", "pid": 1, "command": "serve", "started_at": 1,
            "state": "running"});
        let job = left.then(|| serde_json::from_value(job).unwrap());
        job.into_iter().collect()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        Err(jobs::job_not_found(job_id))
    }
    fn end_all(&self, session_id: &str, _within: Duration) -> JobsEnded {
        let entered = self.entered.lock().take();
        let release = self.release.lock().take();
        let (Some(entered), Some(release)) = (entered, release) else {
            return JobsEnded::default();
        };
        let _ = entered.send(());
        let _ = release.recv();
        *self.left_in.lock() = Some(session_id.to_string());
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
        kinds[kinds.len() - 3..],
        [
            "background_job_started",
            "background_job_ended",
            "session_closed"
        ],
        "{kinds:?}"
    );
}

#[tokio::test]
async fn a_reader_waiting_when_the_last_host_is_dropped_ends_and_the_session_takes_no_change() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut cursor = session.events(None);
    let mut seen = Vec::new();
    take_ready(&mut cursor, &mut seen);
    let reader = tokio::spawn(async move { while cursor.next().await.is_some() {} });
    tokio::task::yield_now().await;
    drop(host);
    let ended = tokio::time::timeout(Duration::from_secs(20), reader).await;
    ended.expect("the reader still waits").unwrap();
    let refused = session.prompt(text("go")).await.err();
    let refused = refused.expect("a session without a host takes no prompt");
    assert_eq!(
        refused.message,
        format!("session '{}' is closed", session.id())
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
            settings: super::tests::asking(),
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
        [
            "sandbox_state",
            "session_closed",
            "mode_changed",
            "session_closed"
        ],
        "{kinds:?}"
    );
    // a cursor of the earlier open ends with its own close
    let mut old = session.events(None);
    let mut old_kinds = Vec::new();
    while let Some(event) = old.next().await {
        old_kinds.push(event.kind);
    }
    assert_eq!(old_kinds, ["sandbox_state", "session_closed"]);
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
    let late = old.emit_made_up(kind::WARNING, json!({"code": "test", "message": "late"}));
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
    assert_eq!(kinds, ["sandbox_state", "session_closed", "mode_changed"]);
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
    let before = STORED_PAGE - 4; // after `sandbox_state`
    for n in 0..before {
        session.emit_made_up(
            kind::WARNING,
            json!({"code": "test", "message": n.to_string()}),
        );
    }
    for _ in 0..3 {
        session.emit_made_up(kind::TOKEN, json!({"text": "a", "attempt": 0}));
    }
    assert_eq!(session.last_sequence() as usize, STORED_PAGE);
    session.emit_made_up(kind::STREAM_RETRY, json!({"attempt": 1}));
    session.emit_made_up(kind::TOKEN, json!({"text": "b", "attempt": 1}));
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
        (SessionFiles::Several(Vec::new()), false),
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

// ----- deletes -----

fn host_over(db: &std::path::Path) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(db).unwrap()),
        factory: quiet_factory(),
        jobs: Arc::new(NoJobs),
    })
}

/// A stored output of session `id` in the folder of the results of its store.
fn stored_result(db: &std::path::Path, id: &str) -> std::path::PathBuf {
    let mut folder = db.as_os_str().to_owned();
    folder.push(".mcp");
    let folder = std::path::Path::new(&folder).join(id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("tool-1.out"), "whole").unwrap();
    folder
}

/// The folder of the full tool outputs of session `id` of the store at `db`, with one in it.
fn stored_output(db: &std::path::Path, id: &str) -> std::path::PathBuf {
    let mut folder = db.as_os_str().to_owned();
    folder.push(".outputs");
    let folder = std::path::Path::new(&folder).join(id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("grep-1.out"), "found").unwrap();
    folder
}

/// Copy the store at `from` to `to`, its owners being of a process that is gone.
pub(crate) fn copy_as_crashed(from: &std::path::Path, to: &std::path::Path) {
    let open = |path| rusqlite::Connection::open(path).unwrap();
    open(from)
        .execute("VACUUM INTO ?1", [to.to_str().unwrap()])
        .unwrap();
    open(to)
        .execute(
            "UPDATE ui_session_owners SET host='gone', start_token='0'",
            [],
        )
        .unwrap();
}

/// The process ends at each step of a delete: before the rows go, before the files go, and while a
/// reader still has the log. The next host that opens the store removes the rest, and that alone.
#[tokio::test]
async fn a_delete_cut_short_is_finished_when_a_host_opens_the_store() {
    for step in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let (db, copy) = (dir.path().join("a.db"), dir.path().join("b.db"));
        let host = host_over(&db);
        let kept = host.start_session(SessionOptions::default()).await.unwrap();
        kept.set_mode("ask").unwrap();
        kept.close().await;
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.set_mode("ask").unwrap();
        let (kept, id) = (kept.id().to_string(), session.id().to_string());
        let reader = (step == 2).then(|| session.events(None));
        if step < 2 {
            *host.store().on_delete.lock() = Some(Box::new({
                let (db, copy) = (db.clone(), copy.clone());
                move || copy_as_crashed(&db, &copy)
            }));
        }
        host.delete_session(&id).await.unwrap();
        if step == 2 {
            copy_as_crashed(&db, &copy);
        }
        drop((reader, session, host));

        let store = SessionStore::open(&copy).unwrap();
        if step == 1 {
            store.delete_record(&id, "gone").unwrap();
        }
        // the files went first; the rows still tell of a delete to end, to nobody else
        assert!(!store.exists(&id).unwrap());
        assert_eq!(store.load_deleted(&id).unwrap().is_some(), step == 0);
        assert!(!store.all_events(&id).unwrap().is_empty());
        assert_eq!(
            store.unfinished_deletes().unwrap(),
            std::slice::from_ref(&id)
        );
        let gone = [stored_result(&copy, &id), stored_output(&copy, &id)];
        // a folder nobody asked to delete stays, also when this store has no such session
        let left = [
            stored_result(&copy, &kept),
            stored_output(&copy, &kept),
            stored_result(&copy, "of-another-store"),
        ];

        let host = host_over(&copy);
        let error = host.load_session(&id, None).await.err().unwrap();
        assert_eq!(error.code, UiErrorCode::SessionNotFound, "{step}");
        assert!(!store.exists(&id).unwrap());
        // removed in the background, from when the host is made
        super::delete_tests::settle(|| store.unfinished_deletes().unwrap().is_empty()).await;
        assert!(store.all_events(&id).unwrap().is_empty(), "{step}");
        super::delete_tests::settle(|| store.holder(&id).unwrap().is_none()).await;
        assert!(gone.iter().all(|folder| !folder.exists()), "{step}");
        assert!(left.iter().all(|folder| folder.exists()), "{step}");
        assert_eq!(store.all_events(&kept).unwrap().len(), 3);
        host.load_session(&kept, None).await.unwrap();
        host.delete_session(&kept).await.unwrap();
        assert!(!left[0].exists() && !left[1].exists() && left[2].exists());
    }
}

/// A delete that still runs in a living host is left to it.
#[tokio::test]
async fn a_delete_that_still_runs_is_not_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    let host = host_over(&db);
    let mut ids = Vec::new();
    for _ in 0..2 {
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.set_mode("ask").unwrap();
        ids.push(session.id().to_string());
    }
    // one still has its rows, of the other only the log is left, for a reader
    host.store().execute_batch(&format!(
        "UPDATE ui_sessions SET closed_reason='deleted' WHERE id='{}'",
        ids[0]
    ));
    let owner = &host.inner.owner.host;
    host.store().delete_record(&ids[1], owner).unwrap();
    let other = host_over(&db);
    assert_eq!(other.store().unfinished_deletes().unwrap().len(), 2);
    assert!(host.store().load_deleted(&ids[0]).unwrap().is_some());
    for id in &ids {
        assert_eq!(host.store().all_events(id).unwrap().len(), 2);
        assert_eq!(host.store().holder(id).unwrap().unwrap().host, *owner);
    }
}

/// A session whose delete another process did not end, while this host has the store open: it
/// cannot be loaded, and the delete can be asked for again.
#[tokio::test]
async fn a_session_marked_deleted_is_not_loaded_and_can_be_deleted() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    host.store().execute_batch(
        "UPDATE ui_sessions SET closed_reason='deleted', \
         state_json=json_set(state_json, '$.closed_reason', 'deleted')",
    );
    let error = host.load_session(&id, None).await.err().unwrap();
    assert_eq!(error.code, UiErrorCode::SessionNotFound);
    assert_eq!(host.store().holder(&id).unwrap(), None);
    host.delete_session(&id).await.unwrap();
    assert!(!host.store().exists(&id).unwrap());
    assert!(host.store().unfinished_deletes().unwrap().is_empty());
}

/// An agent whose policy has come to refuse every stored session, and whose jobs outlive a close.
struct Refusing(AtomicBool);

impl SessionFactory for Refusing {
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        Err(UiError::invalid_request("no turn runs in this test"))
    }
    fn admit(
        &self,
        _agent: Option<&Value>,
        cwd: Option<&str>,
        _servers: &[McpServerSpec],
    ) -> Result<Option<String>, UiError> {
        if self.0.load(Ordering::SeqCst) {
            return Err(UiError::invalid_request("not under this policy"));
        }
        Ok(cwd.map(str::to_string))
    }
    fn admit_folder(&self, path: &str) -> Result<(), UiError> {
        // a folder with `refused` in it is one the policy does not have
        match std::path::Path::new(path).join("refused").exists() {
            true => Err(UiError::invalid_argument(format!("'{path}' is refused"))),
            false => Ok(()),
        }
    }
    fn end_jobs_on_close(&self) -> bool {
        false
    }
}

/// A process that is left and of no job. No system gives out an id this high; a low one can be a running
/// process, and on Windows also under its neighbouring numbers.
const NO_JOBS_PROCESS: u32 = 2_000_000_000;

/// Jobs none of which can be ended.
struct Stubborn;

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
        JobsEnded {
            ended: Vec::new(),
            left: vec![std::process::id(), NO_JOBS_PROCESS],
            ..Default::default()
        }
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded.to_vec()
    }
}

/// The folders added to a session are checked at each load, as its working folder is, unless the load names others.
#[tokio::test]
async fn a_load_checks_the_stored_folders_again() {
    use ish_data_plane::paths::canonicalize;
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(Refusing(AtomicBool::new(false))),
        jobs: Arc::new(NoJobs),
    });
    let dir = tempfile::tempdir().unwrap();
    let there = canonicalize(dir.path()).unwrap();
    let there = there.to_str().unwrap().to_owned();
    let refused = tempfile::tempdir().unwrap();
    let refused = canonicalize(refused.path())
        .map(|path| (path, refused))
        .unwrap();
    let folders = |path: &str| SettingsChange {
        additional_folders: Some(vec![path.into()]),
        ..SettingsChange::default()
    };
    let options = SessionOptions {
        settings: folders(&there),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    host.load_session(&id, None).await.unwrap();
    let session = host.session(&id).unwrap();
    std::fs::write(refused.0.join("refused"), "").unwrap();
    let gone = refused.0.to_str().unwrap().to_owned();
    let missing = dir.path().join("missing").to_string_lossy().into_owned();
    session.state.lock().folders.push(missing);
    session.close().await;
    host.load_session(&id, None).await.unwrap();
    let session = host.session(&id).unwrap();
    session.state.lock().folders.push(gone.clone());
    session.close().await;
    let error = host.load_session(&id, None).await.err().unwrap();
    assert_eq!(error.code, UiErrorCode::InvalidArgument);
    assert!(error.message.contains(&gone) && error.message.contains("additional_folders"));
    assert_eq!(host.store().holder(&id).unwrap(), None);
    let options = LoadOptions {
        settings: folders(&there),
        ..LoadOptions::default()
    };
    host.load_session_with(&id, options).await.unwrap();
    host.session(&id).unwrap().close().await;
    host.load_session(&id, None).await.unwrap();
    host.delete_session(&id).await.unwrap();
}

#[tokio::test]
async fn a_delete_asks_no_policy_ends_every_job_and_names_those_left() {
    let factory = Arc::new(Refusing(AtomicBool::new(false)));
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: factory.clone(),
        jobs: Arc::new(Stubborn),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let pid = std::process::id();
    let start = ish_caps::jobs::procid::start_time(pid).unwrap();
    let job = |name: &str, start| JobRecord {
        job_id: name.into(),
        pid: i64::from(pid),
        command: "serve".into(),
        started_at: 1,
        start_token: None,
        state: "orphaned".into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: None,
        procs: vec![(pid, start)],
        log_path: None,
    };
    session.state.lock().jobs = vec![job("runs", start), job("gone", start + 1)];
    session.close().await;
    factory.0.store(true, Ordering::SeqCst);
    assert!(host.load_session(&id, None).await.is_err());
    let deleted = host.delete_session(&id).await.unwrap();
    let left: Vec<&str> = deleted
        .jobs_not_ended
        .iter()
        .map(|job| job.job_id.as_str())
        .collect();
    assert_eq!(left, ["runs"]);
    // the process of the job that runs is told with it, the other by a warning
    assert_eq!(
        deleted.warnings,
        [format!("processes could not be ended: [{NO_JOBS_PROCESS}]")]
    );
    assert!(!host.store().exists(&id).unwrap());
}

// ----- sessions of other builds -----

/// The tables as a build before `user_version` made them, with a session that had a turn.
fn store_of_an_earlier_build(db: &std::path::Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "CREATE TABLE ui_sessions(id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, \
           updated_ms INTEGER NOT NULL, title TEXT, closed_reason TEXT, state_json TEXT NOT NULL);
         CREATE TABLE ui_events(session_id TEXT NOT NULL, sequence INTEGER NOT NULL, \
           event_id TEXT NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL, \
           time_ms INTEGER NOT NULL, parent_tool_call_id TEXT, child_sequence INTEGER, \
           PRIMARY KEY(session_id, sequence)) WITHOUT ROWID;
         CREATE TABLE ui_session_owners(session_id TEXT PRIMARY KEY, host TEXT NOT NULL, \
           pid INTEGER NOT NULL, start_token TEXT, claimed_ms INTEGER NOT NULL) WITHOUT ROWID;
         INSERT INTO ui_events VALUES
           ('old', 1, 'old:1', 'turn_start', '{\"turn_id\":\"t1\",\"prompt\":[]}', 5, NULL, NULL),
           ('old', 2, 'old:2', 'turn_end',
            '{\"turn_id\":\"t1\",\"stop_reason\":\"end_turn\"}', 6, NULL, NULL);",
    )
    .unwrap();
    let state = json!({
        "mode": "ask", "config": {}, "always": {"bash": "allow"}, "mcp_servers": [],
        "history": [{"role": "user", "content": [{"type": "text", "text": "the word is swordfish"}]},
                    {"role": "assistant", "content": [{"type": "text", "text": "noted"}]}],
        "jobs": [], "title": "Old", "closed_reason": "closed",
    });
    conn.execute(
        "INSERT INTO ui_sessions VALUES ('old', 1, 2, 'Old', 'closed', ?1)",
        [state.to_string()],
    )
    .unwrap();
}

#[tokio::test]
async fn a_session_of_an_earlier_build_goes_on_and_its_cost_is_not_known() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    store_of_an_earlier_build(&db);
    let model = ScriptModel::new(vec![]);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&db).unwrap()),
        factory: TestFactory::new(model.clone(), vec![]),
        jobs: Arc::new(NoJobs),
    });
    let usage = host.info("old").unwrap().usage;
    assert_eq!(usage.session_cost_usd, None);
    assert_eq!((usage.input_tokens, usage.output_tokens), (None, None));
    let session = host.load_session("old", None).await.unwrap().session;
    let mut turn = session.prompt(text("which word?")).await.unwrap();
    while turn.next().await.is_some() {}
    assert!(model.seen.lock()[0].history.contains("swordfish"));
    session.close().await;
    // and that it is not known stays so
    let state = host.store().load_state("old").unwrap().unwrap();
    assert!(!state.cost.complete);
    assert_eq!(state.history_epoch, 1, "the system prompt came first");
    assert!(state.history.len() >= 4);
}

/// An older build that opens a store of this one begins without the conversation and saves what
/// it adds in the state: both parts are there afterwards.
#[tokio::test]
async fn turns_an_older_build_added_later_follow_the_stored_conversation() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let said =
        |role: &str, text: &str| json!({"role": role, "content": [{"type": "text", "text": text}]});
    session.state.lock().history = [said("system", "s"), said("user", "first")]
        .map(Arc::new)
        .to_vec();
    session.close().await;
    let texts = || -> Vec<String> {
        let history = host.store().load_state(&id).unwrap().unwrap().history;
        let text = |m: &Arc<Value>| m["content"][0]["text"].as_str().unwrap().to_string();
        history.iter().map(text).collect()
    };
    let older = |history: Value| {
        host.store().execute_batch(&format!(
            "UPDATE ui_sessions SET state_json=json_remove(json_set(state_json, '$.history', \
             json('{history}')), '$.history_epoch', '$.cost')"
        ));
    };
    // opened and closed there, without a turn
    older(json!([]));
    assert_eq!(texts(), ["s", "first"]);
    older(json!([said("system", "s"), said("user", "second")]));
    assert_eq!(texts(), ["s", "first", "second"]);
    assert_eq!(
        texts(),
        ["s", "first", "second"],
        "every read gives the same"
    );
    let loaded = host.load_session(&id, None).await.unwrap().session;
    loaded.close().await;
    assert_eq!(texts(), ["s", "first", "second"], "and it is added once");
}

/// Of three calls two had ended when the process did: the model reads their results.
#[tokio::test]
async fn calls_that_ended_before_a_crash_keep_their_results() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let over = |store: &Arc<SessionStore>| {
        SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: quiet_factory(),
            jobs: Arc::new(NoJobs),
        })
    };
    let first = over(&store);
    let session = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let id = session.id().to_string();
    let calls: Vec<Value> = ["c1", "c2", "c3"]
        .map(|id| json!({"id": id, "name": "write", "arguments": {}}))
        .to_vec();
    session.state.lock().history = [
        json!({"role": "user", "content": [{"type": "text", "text": "go"}]}),
        json!({"role": "assistant", "content": null, "tool_calls": calls}),
    ]
    .map(Arc::new)
    .to_vec();
    session.save_state();
    let ended = |id: &str, result: &str| {
        session.emit_made_up(
            kind::TOOL_END,
            json!({"id": id, "name": "write", "status": "completed", "result": result}),
        );
    };
    // an earlier turn's call had the same id
    ended("c3", "of another turn");
    session.emit_made_up(kind::TURN_START, json!({"turn_id": "t1", "prompt": []}));
    for id in ["c1", "c2", "c3"] {
        session.emit_made_up(
            kind::TOOL_START,
            json!({"id": id, "name": "write", "kind": "edit"}),
        );
    }
    ended("c1", "wrote a");
    ended("c2", "wrote b");
    drop((session, first));

    let loaded = over(&store).load_session(&id, None).await.unwrap().session;
    let results: Vec<(String, String)> = loaded.history()[2..]
        .iter()
        .map(|message| serde_json::from_value(message.clone()).unwrap())
        .map(|m: crate::types::ChatMessage| (m.tool_call_id.clone().unwrap(), m.text()))
        .collect();
    let pair = |id: &str, text: &str| (id.to_string(), text.to_string());
    let expected = [
        pair("c1", "wrote a"),
        pair("c2", "wrote b"),
        pair("c3", &interrupted_call()),
    ];
    assert_eq!(results, expected);
}

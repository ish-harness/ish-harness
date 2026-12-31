//! The log and the store under failure (a refused write, rows gone, a second owner, a turn that
//! panics), what a load takes from the definition it is loaded under, and the session's MCP servers:
//! where their connections go and how they stop.

use super::lifecycle_tests::quiet_factory;
use super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::*;
use ish_data_plane::events::{ConfigOption, JobInfo};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

pub(super) fn host_on(store: &Arc<SessionStore>, factory: Arc<dyn SessionFactory>) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory,
        jobs: Arc::new(NoJobs),
    })
}

/// Make every insert of an event of `kind` fail, as a full disk would.
fn refuse_events(store: &SessionStore, kind: &str) {
    store.execute_batch(&format!(
        "CREATE TRIGGER refuse_events BEFORE INSERT ON ui_events WHEN NEW.kind='{kind}' \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;"
    ));
}

fn accept_events(store: &SessionStore) {
    store.execute_batch("DROP TRIGGER refuse_events;");
}

/// Run `work` on a runtime and thread of its own and give its result, or fail after 20 s: a reader
/// that never yields would otherwise hang the test (and its runtime) for ever.
fn within_deadline<T: Send + 'static>(
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _ = done.send(runtime.block_on(work));
    });
    result
        .recv_timeout(Duration::from_secs(20))
        .expect("the work never finished")
}

#[test]
fn a_reader_of_a_closed_session_ends_when_the_store_holds_less_than_the_log_had() {
    let kinds = within_deadline(async {
        let (host, _jobs) = host_with(quiet_factory());
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.set_mode("ask").unwrap();
        let mut early = session.events(None);
        let mut late = session.events(Some(1));
        session.close().await;
        // the rows are gone after the close (a delete elsewhere): both readers are behind the
        // log's last sequence for good
        let elsewhere = super::store::SessionOwner {
            host: "elsewhere".into(),
            pid: 1,
            start_token: None,
        };
        let store = host.store();
        let held = store.claim(session.id(), &elsewhere, |_| false).unwrap();
        assert!(held.is_none());
        store.delete_record(session.id(), "elsewhere").unwrap();
        store.delete_events(session.id()).unwrap();
        let mut kinds = Vec::new();
        while let Some(event) = early.next().await {
            kinds.push(event.kind);
        }
        while let Some(event) = late.next().await {
            kinds.push(event.kind);
        }
        kinds
    });
    assert!(kinds.is_empty(), "{kinds:?}");
}

#[test]
fn a_reader_ends_with_the_reason_when_the_store_refused_the_close_event() {
    let (events, last, stored) = within_deadline(async {
        let (host, _jobs) = host_with(quiet_factory());
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        session.set_mode("ask").unwrap();
        let mut reader = session.events(None);
        refuse_events(host.store(), kind::SESSION_CLOSED);
        session.close().await;
        let mut events = Vec::new();
        while let Some(event) = reader.next().await {
            events.push(event);
        }
        let stored = host.store().last_sequence(session.id()).unwrap();
        (events, session.last_sequence(), stored)
    });
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["sandbox_state", "mode_changed", "error"]);
    let failure = events.last().unwrap();
    assert!(
        failure.event_id.is_empty(),
        "the failure is not a stored event"
    );
    let message = failure.payload["message"].as_str().unwrap();
    assert!(
        message.contains("session store") && message.contains("disk full"),
        "{message}"
    );
    // the event that was refused took no sequence
    assert_eq!((last, stored), (2, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_the_store_refuses_ends_the_turn_its_readers_and_the_session() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "x"}))]),
        response(Some("never said"), vec![]),
        response(Some("after the store came back"), vec![]),
    ]);
    let factory = TestFactory::new(model, vec![FixedTool::new("bash", true, "ran")]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let mut log = session.events(None);
    refuse_events(&store, kind::TOOL_START);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let ended = async {
        let mut events = Vec::new();
        while let Some(event) = turn.next().await {
            events.push(event);
        }
        events
    };
    let events = tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("the turn's stream ended");
    // the client of the turn sees the failure, as the last thing of its stream
    let last = events.last().unwrap();
    assert_eq!(last.kind, kind::ERROR, "{events:?}");
    let message = last.payload["message"].as_str().unwrap();
    assert!(message.contains("disk full"), "{message}");
    assert!(events.iter().all(|e| e.kind != kind::TURN_END));
    // every other reader ends too, with the same reason
    let mut log_events = Vec::new();
    let drained = async {
        while let Some(event) = log.next().await {
            log_events.push(event);
        }
    };
    tokio::time::timeout(Duration::from_secs(20), drained)
        .await
        .expect("the log reader ended");
    assert_eq!(log_events.last().unwrap().kind, kind::ERROR);
    // the session closed, and the log and the sequence agree: no hole, nothing after the failure
    tokio::time::timeout(Duration::from_secs(20), session.shutdown.cancelled())
        .await
        .expect("the session closed");
    assert!(!session.turn_running());
    let stored = store.all_events(&id).unwrap();
    let sequences: Vec<u64> = stored.iter().map(|e| e.sequence).collect();
    assert_eq!(sequences, (1..=stored.len() as u64).collect::<Vec<_>>());
    assert_eq!(session.last_sequence(), stored.len() as u64);
    assert!(stored.iter().all(|e| e.kind != kind::TOOL_START));
    assert_eq!(
        store
            .load_state(&id)
            .unwrap()
            .unwrap()
            .closed_reason
            .as_deref(),
        Some("store_failed")
    );
    // once the store takes writes again the session loads and runs
    accept_events(&store);
    let loaded = host.load_session(&id, None).await.unwrap();
    // the load ends the turn the failure cut short, right after the last stored event
    let ended: Vec<(u64, String)> = store
        .events_after(&id, stored.len() as u64, 10)
        .unwrap()
        .into_iter()
        .map(|e| (e.sequence, e.kind))
        .collect();
    assert_eq!(ended, [(stored.len() as u64 + 1, "turn_end".to_string())]);
    assert_eq!(loaded.last_sequence, stored.len() as u64 + 1);
    let mut turn = loaded.session.prompt(text("again")).await.unwrap();
    let mut last = None;
    while let Some(event) = turn.next().await {
        last = Some(event);
    }
    assert_eq!(last.unwrap().kind, kind::TURN_END);
    loaded.session.close().await;
}

/// Blocks until its standard input ends, when started as the child of the test below; a test
/// that passes at once otherwise.
#[test]
fn stays_until_its_input_ends() {
    if std::env::var_os("ISH_TEST_STAY_UNTIL_INPUT_ENDS").is_some() {
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_live_under_one_host_is_refused_to_another_until_it_closed_or_is_gone() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let first = host_on(&store, quiet_factory());
    let second = host_on(&store, quiet_factory());
    let session = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let id = session.id().to_string();
    let before = session.last_sequence();
    let refused = second.load_session(&id, None).await.err().expect("refused");
    assert_eq!(refused.code, UiErrorCode::Conflict);
    assert!(
        refused
            .message
            .contains("is open in another session host of this process"),
        "{}",
        refused.message
    );
    assert!(second.session(&id).is_err(), "nothing was made live");
    assert_eq!(
        session.last_sequence(),
        before,
        "the refused load wrote nothing"
    );
    // deleting it from the other host is refused the same way
    assert!(second.delete_session(&id).await.is_err());
    // released by its close
    session.close().await;
    let loaded = second.load_session(&id, None).await.unwrap();
    assert!(first.load_session(&id, None).await.is_err());
    // a host that is gone without closing (its process ended) no longer holds it
    drop((loaded, second));
    let third = host_on(&store, quiet_factory());
    third.load_session(&id, None).await.unwrap();

    // Another process: it holds the session while it runs, and no longer once it has ended.
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::integrity_tests::stays_until_its_input_ends",
        ])
        .env("ISH_TEST_STAY_UNTIL_INPUT_ENDS", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let other = SessionOwner {
        host: "a host of the other process".into(),
        pid: i64::from(child.id()),
        start_token: ish_caps::jobs::procid::start_time(child.id()).map(|t| t.to_string()),
    };
    assert!(
        other.start_token.is_some(),
        "a running process has a start time"
    );
    let fresh = third
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let fresh_id = fresh.id().to_string();
    fresh.close().await;
    assert_eq!(store.claim(&fresh_id, &other, owner_runs).unwrap(), None);
    let refused = third
        .load_session(&fresh_id, None)
        .await
        .err()
        .expect("refused");
    assert!(
        refused
            .message
            .contains(&format!("the process with pid {}", child.id())),
        "{}",
        refused.message
    );
    drop(child.stdin.take());
    child.wait().unwrap();
    third.load_session(&fresh_id, None).await.unwrap();
    // a pid that now names a process started at another time is not the owner either
    let (pid, _) = this_process();
    assert!(!owner_runs(&SessionOwner {
        host: "x".into(),
        pid,
        start_token: Some("0".into()),
    }));
}

/// A factory whose first turn panics while it is built.
struct PanicsOnce {
    inner: Arc<TestFactory>,
    panicked: AtomicBool,
}

impl SessionFactory for PanicsOnce {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        if !self.panicked.swap(true, Ordering::SeqCst) {
            panic!("a bug in the turn");
        }
        self.inner.build_turn(build)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_panics_ends_with_an_error_and_the_session_takes_the_next_prompt() {
    let model = ScriptModel::new(vec![response(Some("fine"), vec![])]);
    let (host, _jobs) = host_with(Arc::new(PanicsOnce {
        inner: TestFactory::new(model, vec![]),
        panicked: AtomicBool::new(false),
    }));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let ended = async {
        let mut last = None;
        while let Some(event) = turn.next().await {
            last = Some(event);
        }
        last
    };
    let end = tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("the turn ended")
        .unwrap();
    assert_eq!(end.kind, kind::TURN_END);
    assert_eq!(end.payload["stop_reason"], "error", "{end:?}");
    let message = end.payload["message"].as_str().unwrap();
    assert!(message.contains("a bug in the turn"), "{message}");
    // the turn slot is free again and the session works
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while session.turn_running() {
        assert!(
            std::time::Instant::now() < deadline,
            "the turn slot stayed taken"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!session.is_closed());
    let mut turn = session.prompt(text("again")).await.unwrap();
    let mut last = None;
    while let Some(event) = turn.next().await {
        last = Some(event);
    }
    assert_eq!(last.unwrap().payload["stop_reason"], "end_turn");
    session.close().await;
}

/// A definition with a `model` option of its own default and the shared `effort` option.
struct Defined {
    inner: Arc<TestFactory>,
    model: &'static str,
    models: &'static [&'static str],
}

impl SessionFactory for Defined {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        let mut options = self.inner.config_options(context);
        options.push(ConfigOption {
            key: "model".into(),
            name: "Model".into(),
            description: String::new(),
            value_type: "enum".into(),
            value: json!(self.model),
            allowed_values: self.models.iter().map(|m| json!(m)).collect(),
            category: None,
        });
        options
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.inner.build_turn(build)
    }
}

fn defined(model: &'static str, models: &'static [&'static str]) -> Arc<dyn SessionFactory> {
    Arc::new(Defined {
        inner: quiet_factory(),
        model,
        models,
    })
}

fn config_of(session: &Session) -> BTreeMap<String, Value> {
    session
        .config()
        .into_iter()
        .map(|option| (option.key, option.value))
        .collect()
}

/// The rule of a load: the definition it is loaded under gives every option its value, except the
/// options the client set at run time, which keep the client's value while the definition accepts it.
#[tokio::test]
async fn a_load_takes_the_definitions_values_except_what_the_client_set() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let first = host_on(&store, defined("a", &["a", "b", "c"]));
    let session = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let id = session.id().to_string();
    session.set_config("effort", json!("high")).unwrap();
    session.close().await;
    drop((session, first));

    // loaded under a definition with another model: the definition's model, the client's effort
    let second = host_on(&store, defined("b", &["a", "b", "c"]));
    let loaded = second.load_session(&id, None).await.unwrap();
    assert_eq!(
        config_of(&loaded.session),
        BTreeMap::from([
            ("effort".to_string(), json!("high")),
            ("model".to_string(), json!("b")),
        ])
    );
    // what a turn is built with is the same, and it is what the store holds
    let stored = store.load_state(&id).unwrap().unwrap();
    assert_eq!(stored.config["model"], "b");
    assert_eq!(stored.config["effort"], "high");
    // the client picks a model: that choice outlives the next definition
    loaded.session.set_config("model", json!("a")).unwrap();
    loaded.session.close().await;
    drop((loaded, second));
    let third = host_on(&store, defined("c", &["a", "c"]));
    let loaded = third.load_session(&id, None).await.unwrap();
    assert_eq!(config_of(&loaded.session)["model"], "a");
    loaded.session.close().await;
    drop((loaded, third));
    // unless the definition no longer accepts it: then the definition's value
    let fourth = host_on(&store, defined("c", &["c"]));
    let loaded = fourth.load_session(&id, None).await.unwrap();
    assert_eq!(config_of(&loaded.session)["model"], "c");
    assert_eq!(config_of(&loaded.session)["effort"], "high");
    loaded.session.close().await;
}

#[tokio::test]
async fn a_state_write_holds_the_log_so_the_close_cannot_end_between_its_check_and_its_write() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let log_held = Arc::new(Mutex::new(Vec::new()));
    *host.store().on_save_state.lock() = Some(Box::new({
        let (session, log_held) = (session.clone(), log_held.clone());
        move || log_held.lock().push(session.log.is_locked())
    }));
    session.save_state();
    *host.store().on_save_state.lock() = None;
    assert_eq!(*log_held.lock(), [true]);
    // and once the close has logged its end, that open writes no state
    session.close().await;
    let wrote = Arc::new(AtomicUsize::new(0));
    *host.store().on_save_state.lock() = Some(Box::new({
        let wrote = wrote.clone();
        move || {
            wrote.fetch_add(1, Ordering::SeqCst);
        }
    }));
    session.save_state();
    assert_eq!(wrote.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_delete_the_store_refuses_is_reported_and_leaves_the_session_whole() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.set_mode("ask").unwrap();
    host.store().execute_batch(
        "CREATE TRIGGER keep_sessions BEFORE UPDATE ON ui_sessions WHEN NEW.closed_reason='deleted' \
         BEGIN SELECT RAISE(ABORT, 'read-only'); END;",
    );
    let error = host.delete_session(&id).await.expect_err("reported");
    assert!(error.message.contains("read-only"), "{}", error.message);
    // nothing of it was removed: its log is there with its close, and it is still listed
    let kinds: Vec<String> = host
        .stored_events(&id, 0)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["sandbox_state", "mode_changed", "session_closed"]);
    assert_eq!(
        host.summary(&id).unwrap().closed_reason.as_deref(),
        Some("closed")
    );
    // no host finishes a delete that was said to have failed: the session opens again
    host.store().execute_batch("DROP TRIGGER keep_sessions;");
    let other = host_on(host.store(), quiet_factory());
    let loaded = other.load_session(&id, None).await.unwrap();
    loaded.session.close().await;
    // the delete can be asked again
    host.delete_session(&id).await.unwrap();
    assert!(!host.store().exists(&id).unwrap());
    assert_eq!(host.store().last_sequence(&id).unwrap(), 0);
}

#[tokio::test]
async fn a_loaded_session_is_stored_as_open() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    assert_eq!(
        host.summary(&id).unwrap().closed_reason.as_deref(),
        Some("closed")
    );
    let loaded = host.load_session(&id, None).await.unwrap();
    assert_eq!(host.summary(&id).unwrap().closed_reason, None);
    assert_eq!(
        host.store().load_state(&id).unwrap().unwrap().closed_reason,
        None
    );
    loaded.session.close().await;
}

/// A job host that records the thread each of its blocking calls ran on.
#[derive(Default)]
struct ThreadJobs {
    threads: Mutex<Vec<std::thread::ThreadId>>,
}

impl JobHost for ThreadJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        broadcast::channel(1).1
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        Vec::new()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        self.threads.lock().push(std::thread::current().id());
        Ok(JobEnd {
            job_id: job_id.to_string(),
            exit_code: Some(0),
            signal: None,
        })
    }
    fn end_all(&self, _session_id: &str, _within: Duration) -> JobsEnded {
        JobsEnded::default()
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        self.threads.lock().push(std::thread::current().id());
        recorded.to_vec()
    }
}

/// On a runtime of one thread, the thread of the test: ending a job and checking the recorded
/// jobs of a load wait for processes, so neither runs there.
#[tokio::test]
async fn ending_a_job_and_checking_recorded_jobs_run_off_the_runtime_threads() {
    let jobs = Arc::new(ThreadJobs::default());
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: quiet_factory(),
        jobs: jobs.clone(),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.state.lock().jobs.push(JobRecord {
        job_id: "j1".into(),
        pid: 1,
        command: "sleep".into(),
        started_at: 0,
        start_token: None,
        state: "running".into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: None,
        procs: Vec::new(),
        log_path: None,
    });
    session.end_job("j1").await.unwrap();
    session.state.lock().jobs[0].state = "running".into();
    session.save_state();
    session.close().await;
    host.load_session(&id, None).await.unwrap();
    let here = std::thread::current().id();
    let threads = jobs.threads.lock().clone();
    assert_eq!(threads.len(), 2, "one end, one adopt");
    assert!(threads.iter().all(|thread| *thread != here));
}

#[tokio::test]
async fn a_load_for_an_outside_owner_holds_the_session_against_a_close_that_spares_held_ones() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    // the first owner (the handle that started it) is closing while a second one loads
    let loaded = host.load_session_held(&id, None).await.unwrap();
    assert!(!loaded.newly_live);
    assert!(!session.close_unless_held().await);
    assert!(!loaded.session.is_closed(), "the second owner's session");
    // the last owner gives its hold up: now it closes
    drop(loaded.hold);
    assert!(session.close_unless_held().await);
    assert!(session.is_closed());
    // a stored session loaded for an owner is held the same way
    let loaded = host.load_session_held(&id, None).await.unwrap();
    assert!(loaded.newly_live && loaded.hold.is_some());
    assert!(!loaded.session.close_unless_held().await);
    // and a load for nobody holds nothing
    assert!(host.load_session(&id, None).await.unwrap().hold.is_none());
    drop(loaded.hold);
    assert!(loaded.session.close_unless_held().await);
}

/// A factory that wraps another and only passes the turn on, as a host's own factory may.
struct Wrapping(Arc<dyn SessionFactory>);

impl SessionFactory for Wrapping {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_closing_token_reaches_a_wrapped_factory_with_the_turn() {
    let seen = Arc::new(Mutex::new(None));
    let inner = quiet_factory();
    let factory = FnSessionFactory::new({
        let seen = seen.clone();
        move |build: &TurnBuild<'_>| {
            *seen.lock() = Some(build.closing.clone());
            inner.build_turn(build)
        }
    });
    let (host, _jobs) = host_with(Arc::new(Wrapping(Arc::new(factory))));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while turn.next().await.is_some() {}
    let closing = seen.lock().clone().expect("the turn was built");
    assert!(!closing.is_cancelled());
    session.close().await;
    assert!(closing.is_cancelled(), "the session's own closing token");
}

// ----- the session's MCP servers -----

/// What a stub server does with the DELETE that ends its MCP session.
#[derive(Clone)]
pub(crate) enum OnDelete {
    Answer,
    /// Answer once this many DELETEs have arrived at the stubs that share the counter.
    Together(Arc<AtomicUsize>, usize),
    Never,
}

/// A Streamable HTTP MCP server with one tool (`echo`), on a loopback port.
pub(crate) struct McpStub {
    pub address: SocketAddr,
    /// `METHOD rpc-method` of every request received, in order.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// Let a held `initialize` go.
    pub release: Arc<tokio::sync::Notify>,
    stop: CancellationToken,
}

impl Drop for McpStub {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl McpStub {
    pub(crate) async fn start(on_delete: OnDelete) -> Self {
        Self::start_with(on_delete, false, false).await
    }

    /// `hold_initialize`: `initialize` is answered only after `release` is notified.
    /// `one_request_per_connection`: every answer closes its connection.
    pub(crate) async fn start_with(
        on_delete: OnDelete,
        hold_initialize: bool,
        one_request_per_connection: bool,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let stub = Self {
            address: listener.local_addr().unwrap(),
            requests: Arc::default(),
            release: Arc::default(),
            stop: CancellationToken::new(),
        };
        let (requests, release, stop) = (
            stub.requests.clone(),
            stub.release.clone(),
            stub.stop.clone(),
        );
        tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    () = stop.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => stream,
                        Err(_) => return,
                    },
                };
                let connection = serve_stub(
                    stream,
                    requests.clone(),
                    release.clone(),
                    on_delete.clone(),
                    hold_initialize,
                    one_request_per_connection,
                );
                let stop = stop.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = stop.cancelled() => {}
                        () = connection => {}
                    }
                });
            }
        });
        stub
    }

    pub(crate) fn spec(&self, name: &str, host: &str) -> McpServerSpec {
        McpServerSpec {
            name: name.into(),
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some(format!("http://{host}:{}/mcp", self.address.port())),
            headers: Vec::new(),
            timeout: None,
        }
    }

    pub(crate) fn seen(&self, request: &str) -> usize {
        self.requests
            .lock()
            .iter()
            .filter(|r| *r == request)
            .count()
    }
}

async fn serve_stub(
    mut stream: tokio::net::TcpStream,
    requests: Arc<Mutex<Vec<String>>>,
    release: Arc<tokio::sync::Notify>,
    on_delete: OnDelete,
    hold_initialize: bool,
    one_request_per_connection: bool,
) {
    let mut buffer = Vec::new();
    loop {
        // one request: its head, then the body its Content-Length gives
        let head_end = loop {
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        while buffer.len() < head_end + length {
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            }
        }
        let body: Value =
            serde_json::from_slice(&buffer[head_end..head_end + length]).unwrap_or(Value::Null);
        buffer.drain(..head_end + length);
        let http_method = head.split(' ').next().unwrap_or("").to_string();
        let rpc_method = body["method"].as_str().unwrap_or("").to_string();
        requests
            .lock()
            .push(format!("{http_method} {rpc_method}").trim().to_string());
        let (status, reply) = if http_method == "DELETE" {
            match &on_delete {
                OnDelete::Answer => {}
                OnDelete::Never => std::future::pending().await,
                OnDelete::Together(arrived, needed) => {
                    arrived.fetch_add(1, Ordering::SeqCst);
                    while arrived.load(Ordering::SeqCst) < *needed {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
            ("200 OK", None)
        } else if body.get("id").is_none() {
            ("202 Accepted", None)
        } else {
            let result = match rpc_method.as_str() {
                "initialize" => {
                    if hold_initialize {
                        release.notified().await;
                    }
                    Ok(json!({"protocolVersion": body["params"]["protocolVersion"],
                              "capabilities": {"tools": {}},
                              "serverInfo": {"name": "stub", "version": "1"}}))
                }
                "tools/list" => Ok(json!({"tools": [
                    {"name": "echo", "inputSchema": {"type": "object"}}]})),
                "tools/call" => Ok(json!({"content": [{"type": "text", "text": "echoed"}]})),
                _ => Err(json!({"code": -32601, "message": "method not found"})),
            };
            let mut reply = json!({"jsonrpc": "2.0", "id": body["id"]});
            match result {
                Ok(result) => reply["result"] = result,
                Err(error) => reply["error"] = error,
            }
            ("200 OK", Some(reply.to_string()))
        };
        let text = reply.unwrap_or_default();
        let mut response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", text.len());
        if !text.is_empty() {
            response.push_str("Content-Type: application/json\r\n");
        }
        if rpc_method == "initialize" {
            response.push_str("Mcp-Session-Id: stub-session\r\n");
        }
        if one_request_per_connection {
            response.push_str("Connection: close\r\n");
        }
        response.push_str("\r\n");
        response.push_str(&text);
        if stream.write_all(response.as_bytes()).await.is_err() || one_request_per_connection {
            let _ = stream.shutdown().await;
            return;
        }
    }
}

/// A guard that answers from a table the test can change: a name to the stub's address, or a
/// refusal. It counts how often it was asked.
pub(crate) struct TableGuard {
    pub answers: Mutex<HashMap<String, Result<Vec<IpAddr>, String>>>,
    pub asked: AtomicUsize,
}

impl TableGuard {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(HashMap::new()),
            asked: AtomicUsize::new(0),
        })
    }

    pub(crate) fn set(&self, host: &str, answer: Result<Vec<IpAddr>, &str>) {
        self.answers
            .lock()
            .insert(host.to_string(), answer.map_err(str::to_string));
    }

    pub(crate) fn guard(self: &Arc<Self>) -> AddressGuard {
        let table = self.clone();
        Arc::new(move |host: &str| {
            table.asked.fetch_add(1, Ordering::SeqCst);
            table
                .answers
                .lock()
                .get(host)
                .cloned()
                .unwrap_or_else(|| Err(format!("'{host}' is not in the table")))
        })
    }
}

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// The address a connection goes to is the one the guard gave, for every connection: a name that
/// the guard answers differently later (DNS rebinding) is not connected to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guarded_mcp_server_is_connected_to_only_where_the_guard_says_each_time() {
    let stub = McpStub::start_with(OnDelete::Answer, false, true).await;
    let table = TableGuard::new();
    let guard = table.guard();
    // a name only the guard knows: the connection uses the guard's answer, not a lookup of its own
    table.set("pinned.test", Ok(vec![LOOPBACK]));
    let spec = stub.spec("pinned", "pinned.test");
    let connection = mcp::start_server(
        &mcp::ServerStart::new(spec.clone(), None),
        true,
        Some(&guard),
    )
    .await
    .expect("connected where the guard said");
    assert_eq!(connection.tools.len(), 1);
    let asked = table.asked.load(Ordering::SeqCst);
    assert!(asked >= 2, "asked for each connection, {asked} times");
    let reached = stub.requests.lock().len();
    // the name now resolves to an address the guard refuses: the next connection is not made
    table.set("pinned.test", Err("its address 127.0.0.1 is not public"));
    let error = connection.tools[0]
        .call(json!({}))
        .await
        .expect_err("refused");
    assert!(error.contains("is not public"), "{error}");
    assert_eq!(stub.requests.lock().len(), reached, "nothing was sent");
    mcp::stop_all(vec![connection]).await;

    // an address written in the URL is put to the guard too, before anything is sent
    let literal = McpStub::start(OnDelete::Answer).await;
    table.set("127.0.0.1", Err("its address 127.0.0.1 is not public"));
    let error = mcp::start_server(
        &mcp::ServerStart::new(literal.spec("literal", "127.0.0.1"), None),
        true,
        Some(&guard),
    )
    .await
    .err()
    .expect("refused");
    assert!(error.contains("is not public"), "{error}");
    assert!(literal.requests.lock().is_empty());
    // and without a guard the same server is reached
    let open = mcp::start_server(
        &mcp::ServerStart::new(literal.spec("literal", "127.0.0.1"), None),
        true,
        None,
    )
    .await
    .unwrap();
    mcp::stop_all(vec![open]).await;
}

/// A session opened for a client connects its client-named servers through the client's guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clients_mcp_servers_connect_through_the_guard_of_its_origin() {
    let stub = McpStub::start(OnDelete::Answer).await;
    let table = TableGuard::new();
    table.set("pinned.test", Ok(vec![LOOPBACK]));
    let (host, _jobs) = host_with(quiet_factory());
    let origin = ClientOrigin {
        mcp_guard: Some(table.guard()),
        ..ClientOrigin::unrestricted()
    };
    let options = SessionOptions {
        mcp_servers: vec![stub.spec("pinned", "pinned.test")],
        ..SessionOptions::default()
    };
    let session = host
        .start_session_for_client(options.clone(), origin)
        .await
        .unwrap();
    assert_eq!(session.mcp.lock().await.len(), 1, "connected");
    assert!(session.state.lock().client_set.mcp_servers);
    session.close().await;
    // the host's own servers are not the client's: no guard, and here no such name
    let own = host.start_session(options).await.unwrap();
    assert!(!own.state.lock().client_set.mcp_servers);
    assert!(own.mcp.lock().await.is_empty(), "the name does not resolve");
    own.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_servers_of_a_session_stop_together_under_one_deadline() {
    // each stub answers its DELETE only once all three have theirs: stops made one after the
    // other would each wait out the client's time limit
    let arrived = Arc::new(AtomicUsize::new(0));
    let mut stubs = Vec::new();
    let mut connections = Vec::new();
    for n in 0..3 {
        let stub = McpStub::start(OnDelete::Together(arrived.clone(), 3)).await;
        let spec = stub.spec(&format!("s{n}"), "127.0.0.1");
        connections.push(
            mcp::start_server(&mcp::ServerStart::new(spec.clone(), None), true, None)
                .await
                .unwrap(),
        );
        stubs.push(stub);
    }
    let started = std::time::Instant::now();
    mcp::stop_all(connections).await;
    assert_eq!(arrived.load(Ordering::SeqCst), 3, "all were asked at once");
    assert!(started.elapsed() < mcp::STOP_DEADLINE, "and all answered");

    // servers that never answer cost the one deadline, not one each
    let mut stubs = Vec::new();
    let mut connections = Vec::new();
    for n in 0..3 {
        let stub = McpStub::start(OnDelete::Never).await;
        let spec = stub.spec(&format!("n{n}"), "127.0.0.1");
        connections.push(
            mcp::start_server(&mcp::ServerStart::new(spec.clone(), None), true, None)
                .await
                .unwrap(),
        );
        stubs.push(stub);
    }
    let started = std::time::Instant::now();
    mcp::stop_all(connections).await;
    let took = started.elapsed();
    assert!(took >= mcp::STOP_DEADLINE, "{took:?}");
    assert!(took < mcp::STOP_DEADLINE * 2, "{took:?}");
    for stub in &stubs {
        assert_eq!(stub.seen("DELETE"), 1, "each was asked");
    }
}

/// A session closed while its servers are still starting (a create racing the host's shutdown)
/// keeps none of them: the ones that come up after the close took the connections are stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servers_that_come_up_after_the_close_are_stopped_not_kept() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let (host, _jobs) = host_with(quiet_factory());
    let starting = tokio::spawn({
        let host = host.clone();
        let options = SessionOptions {
            mcp_servers: vec![stub.spec("slow", "127.0.0.1")],
            ..SessionOptions::default()
        };
        async move { host.start_session(options).await }
    });
    // the server is being started: its `initialize` is held
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while stub.seen("POST initialize") == 0 {
        assert!(std::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    host.shutdown().await;
    // the close gave the start up: the open returns while the server still has not answered
    let session = tokio::time::timeout(Duration::from_secs(20), starting)
        .await
        .expect("the open still waited for the server")
        .unwrap()
        .unwrap();
    stub.release.notify_one();
    assert!(session.is_closed());
    assert!(
        session.mcp.lock().await.is_empty(),
        "a closed session keeps no server"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while stub.seen("DELETE") == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the server was never stopped"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A turn that ended without its `turn_end` long before the log's last page: the load ends it
/// from the events of that turn alone, read a page at a time.
#[tokio::test]
async fn a_load_ends_an_interrupted_turn_longer_than_a_page_of_the_store() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let first = host_on(&store, quiet_factory());
    let session = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let id = session.id().to_string();
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t0", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up(
        kind::TURN_END,
        json!({"turn_id": "t0", "stop_reason": "end_turn"}),
    );
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t1", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up(
        kind::TOOL_START,
        json!({"id": "c1", "name": "bash", "kind": "execute"}),
    );
    session.emit_made_up(
        kind::TOOL_END,
        json!({"id": "c1", "name": "bash", "status": "completed"}),
    );
    session.emit_made_up(
        kind::TOOL_START,
        json!({"id": "c2", "name": "bash", "kind": "execute"}),
    );
    for n in 0..STORED_PAGE + 5 {
        session.emit_made_up(kind::TOKEN, json!({"text": n.to_string(), "attempt": 0}));
    }
    session.emit_made_up(
        kind::PERMISSION_REQUESTED,
        json!({"request_id": "r1", "tool_call_id": "c2"}),
    );
    let before = session.last_sequence();
    drop((session, first));
    let second = host_on(&store, quiet_factory());
    // no read of the load, or of the history, is of more than a page
    let largest = || super::store::LARGEST_READ.with(|largest| largest.replace(0));
    largest();
    let loaded = second.load_session(&id, None).await.unwrap();
    assert_eq!(largest(), STORED_PAGE);
    second.stored_history(&id).unwrap();
    assert_eq!(largest(), STORED_PAGE);
    let forked = store.fork(&id, "copy", super::fork::ForkPoint::Whole);
    assert_eq!(forked.unwrap(), super::fork::Copied::Made);
    assert!(largest() <= STORED_PAGE);
    let appended: Vec<(String, Value)> = second
        .stored_events(&id, before)
        .unwrap()
        .into_iter()
        .map(|e| {
            let what = e
                .payload
                .get("outcome")
                .or_else(|| e.payload.get("id"))
                .or_else(|| e.payload.get("turn_id"))
                .cloned()
                .unwrap_or(Value::Null);
            (e.kind, what)
        })
        .collect();
    assert_eq!(
        appended,
        [
            ("permission_resolved".to_string(), json!("interrupted")),
            ("tool_end".to_string(), json!("c2")),
            ("turn_end".to_string(), json!("t1")),
        ]
    );
    loaded.session.close().await;
}

/// A job host whose `end_all` panics, so the close of a session stops half way.
struct PanickingJobs;

impl JobHost for PanickingJobs {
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
        panic!("a bug in the job host");
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded.to_vec()
    }
}

#[tokio::test]
async fn nothing_is_logged_for_an_open_whose_close_panicked() {
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: quiet_factory(),
        jobs: Arc::new(PanickingJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.set_mode("ask").unwrap();
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    let _ = closing.await;
    assert!(session.close_finished());
    session.emit_made_up(kind::WARNING, json!({"code": "test", "message": "late"}));
    session.save_state();
    assert_eq!(host.store().last_sequence(&id).unwrap(), 2);
}

/// A close of a session whose load is still starting its servers waits for that load; the load
/// gives the start up instead of keeping the close waiting for a server that does not answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_that_waits_behind_a_load_ends_its_wait_for_the_servers() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.state.lock().mcp_servers = vec![stub.spec("slow", "127.0.0.1")];
    session.save_state();
    session.close().await;
    let loading = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.load_session(&id, None).await }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while stub.seen("POST initialize") == 0 {
        assert!(std::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let closing = tokio::spawn({
        let host = host.clone();
        async move { host.shutdown().await }
    });
    tokio::time::timeout(Duration::from_secs(20), closing)
        .await
        .expect("the close waited for the server")
        .unwrap();
    let loaded = loading.await.unwrap().unwrap();
    assert!(loaded.session.is_closed());
    stub.release.notify_one();
}

/// A turn whose start the store refuses does not run: the prompt fails with the store's error,
/// no model call is made and the turn slot is free.
#[tokio::test]
async fn a_turn_whose_start_the_store_refuses_does_not_run() {
    let model = ScriptModel::new(vec![]);
    let factory = TestFactory::new(model.clone(), vec![]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    refuse_events(&store, kind::TURN_START);
    let error = session.prompt(text("go")).await.err().expect("refused");
    assert!(error.message.contains("disk full"), "{}", error.message);
    assert!(!session.turn_running());
    assert_eq!(model.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// The `turn_start` of a prompt is refused: the prompt fails with the store's error instead of
/// handing out the end of the turn before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_whose_turn_start_the_store_refuses_fails() {
    let model = ScriptModel::new(vec![response(Some("first"), vec![])]);
    let (host, _jobs) = host_with(TestFactory::new(model.clone(), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut turn = session.prompt(text("one")).await.unwrap();
    while turn.next().await.is_some() {}
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while session.turn_running() {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    refuse_events(host.store(), kind::TURN_START);
    let error = match session.prompt(text("two")).await {
        Ok(_) => panic!("the prompt was accepted"),
        Err(error) => error,
    };
    assert!(error.message.contains("disk full"), "{}", error.message);
    assert!(!session.turn_running());
    tokio::time::timeout(Duration::from_secs(20), session.shutdown.cancelled())
        .await
        .expect("the session closed");
    assert_eq!(model.seen.lock().len(), 1, "the model was called once");
    assert_eq!(
        host.summary(session.id()).unwrap().closed_reason.as_deref(),
        Some("store_failed")
    );
}

/// A control called on a thread of the host language (no runtime there) whose event the store
/// refuses: the call fails with the store's error, the session closes, and nothing runs unlogged.
#[test]
fn a_control_whose_event_is_refused_outside_the_runtime_fails_and_closes_the_session() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let model = ScriptModel::new(vec![]);
    let (host, _jobs) = host_with(TestFactory::new(model.clone(), vec![]));
    let session = runtime
        .block_on(host.start_session(SessionOptions::default()))
        .unwrap();
    refuse_events(host.store(), kind::MODE_CHANGED);
    let error = session
        .set_mode("ask")
        .expect_err("the mode was not logged");
    assert!(error.message.contains("disk full"), "{}", error.message);
    let refused = runtime.block_on(session.prompt(text("go")));
    let error = refused.err().expect("a prompt ran after the log ended");
    assert!(error.message.contains("disk full"), "{}", error.message);
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), session.shutdown.cancelled())
            .await
            .expect("the session closed");
    });
    assert_eq!(model.seen.lock().len(), 0);
}

#[test]
fn a_config_change_whose_event_is_refused_fails() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (host, _jobs) = host_with(quiet_factory());
    let session = runtime
        .block_on(host.start_session(SessionOptions::default()))
        .unwrap();
    refuse_events(host.store(), kind::CONFIG_CHANGED);
    let error = session
        .set_config("effort", json!("high"))
        .expect_err("the change was not logged");
    assert!(error.message.contains("disk full"), "{}", error.message);
}

/// An event refused while the turn slot is held (the end of a turn is logged under it) does not
/// wait for that slot.
#[test]
fn a_refused_event_does_not_wait_for_the_turn_slot() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (host, _jobs) = host_with(quiet_factory());
        let session = runtime
            .block_on(host.start_session(SessionOptions::default()))
            .unwrap();
        refuse_events(host.store(), kind::WARNING);
        let _inside = runtime.enter();
        let slot = session.active.lock();
        session.emit_made_up(kind::WARNING, json!({"code": "test", "message": "x"}));
        drop(slot);
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(20))
        .expect("the refused event waited for the turn slot");
}

/// A host whose owner row another has taken (a process it could not see) writes nothing more: no
/// event, no state, and its session closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_that_was_replaced_writes_nothing_and_closes() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.set_mode("ask").unwrap();
    let state = serde_json::to_value(store.load_state(&id).unwrap().unwrap()).unwrap();
    store.execute_batch(&format!(
        "UPDATE ui_session_owners SET host='the new owner' WHERE session_id='{id}'"
    ));
    // a change of the state alone
    session.state.lock().title = Some("mine".into());
    session.save_state();
    let error = session.set_mode("readonly").expect_err("still writing");
    assert!(error.message.contains("another"), "{}", error.message);
    tokio::time::timeout(Duration::from_secs(20), session.shutdown.cancelled())
        .await
        .expect("the replaced owner closed");
    assert_eq!(store.all_events(&id).unwrap().len(), 2);
    assert_eq!(
        serde_json::to_value(store.load_state(&id).unwrap().unwrap()).unwrap(),
        state
    );
    // the new owner's row is left alone
    let holder = store
        .claim(
            &id,
            &SessionOwner {
                host: "a third".into(),
                pid: 1,
                start_token: None,
            },
            |_| true,
        )
        .unwrap();
    assert_eq!(holder.unwrap().host, "the new owner");
}

/// A load whose caller gave up closes the session it made before the next load of that id gets
/// the load lock: that load opens a session of its own, and nobody closes it under its caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_load_does_not_close_the_session_of_the_next_caller() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let model = ScriptModel::new(vec![response(Some("hello"), vec![])]);
    let (host, _jobs) = host_with(TestFactory::new(model, vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    let servers = Some(vec![stub.spec("slow", "127.0.0.1")]);
    let first = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.load_session(&id, servers).await.map(|_| ()) }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while stub.seen("POST initialize") == 0 {
        assert!(std::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let second = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.load_session_held(&id, None).await }
    });
    crate::session::lifecycle_tests::load_waits_or(&host, &id, || second.is_finished()).await;
    while !second.is_finished() {
        assert!(std::time::Instant::now() < deadline, "the load never ended");
        stub.release.notify_waiters();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let loaded = second.await.unwrap().unwrap();
    // whatever the abandoned load still does, it does under the load lock: wait behind it
    drop(crate::session::lifecycle_tests::hold_load_lock(&host, &id).await);
    assert!(!loaded.session.is_closed(), "closed under its caller");
    assert!(loaded.session.is_held());
    let mut turn = loaded.session.prompt(text("still there?")).await.unwrap();
    while turn.next().await.is_some() {}
    drop(loaded);
    host.close_session(&id).await.unwrap();
}

/// The last handle of a host goes while one of its sessions is still closing: the session stays
/// that host's until the close has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closing_session_keeps_its_owner_when_the_host_is_dropped() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (host, gate) = crate::session::lifecycle_tests::gated_host(store.clone(), quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    gate.entered.await.unwrap();
    drop(host);
    let other = host_on(&store, quiet_factory());
    let early = other.load_session(&id, None).await;
    gate.release.send(()).unwrap();
    closing.await.unwrap();
    let error = early.err().expect("loaded while the close went on");
    assert!(error.message.contains("is open in"), "{}", error.message);
    other.load_session(&id, None).await.unwrap();
}

/// The same for a running turn of a host whose last handle went.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_turn_keeps_its_session_owned_when_the_host_is_dropped() {
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "x"}))]),
        response(Some("done"), vec![]),
    ]);
    let factory = TestFactory::new(model, vec![FixedTool::new("bash", false, "ran")]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host
        .start_session(SessionOptions {
            mode: Some("ask".into()),
            settings: super::tests::asking(),
            ..SessionOptions::default()
        })
        .await
        .unwrap();
    let id = session.id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    loop {
        let event = turn.next().await.expect("the turn asks first");
        if event.kind == kind::PERMISSION_REQUESTED {
            break;
        }
    }
    drop(host);
    let other = host_on(&store, quiet_factory());
    let early = other.load_session(&id, None).await;
    session.cancel();
    while turn.next().await.is_some() {}
    let error = early.err().expect("loaded while the turn ran");
    assert!(error.message.contains("is open in"), "{}", error.message);
}

/// A delete keeps the session owned until its rows are gone: no other process can open it in
/// between.
#[tokio::test]
async fn a_delete_does_not_give_the_session_up_before_it_is_removed() {
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    host.store().execute_batch(
        "CREATE TRIGGER released_first BEFORE DELETE ON ui_sessions WHEN NOT EXISTS \
         (SELECT 1 FROM ui_session_owners WHERE session_id=OLD.id) \
         BEGIN SELECT RAISE(ABORT, 'released before it was removed'); END;",
    );
    host.delete_session(&id).await.unwrap();
    assert!(!host.store().exists(&id).unwrap());
}

/// Load `id` in `host`, retrying while another host still has it, for at most 20 s.
async fn load_once_given_back(host: &SessionHost, id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while let Err(error) = host.load_session(id, None).await {
        assert!(std::time::Instant::now() < deadline, "{}", error.message);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_release_the_store_refused_is_tried_again() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    store.execute_batch(
        "CREATE TRIGGER keep_owner BEFORE DELETE ON ui_session_owners \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    session.close().await;
    let other = host_on(&store, quiet_factory());
    assert!(other.load_session(&id, None).await.is_err());
    store.execute_batch("DROP TRIGGER keep_owner;");
    load_once_given_back(&other, &id).await;
}

/// The release that is tried again waits for the store without the live sessions of the host: they
/// can be found meanwhile.
#[tokio::test]
async fn a_release_tried_again_holds_up_no_other_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&db).unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    store.execute_batch(
        "CREATE TRIGGER keep_owner BEFORE DELETE ON ui_session_owners \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    session.close().await;
    // the first release was refused; the next one finds the store locked
    let other = rusqlite::Connection::open(&db).unwrap();
    other
        .execute_batch("BEGIN IMMEDIATE; DROP TRIGGER keep_owner;")
        .unwrap();
    let (tell, told) = tokio::sync::oneshot::channel();
    let tell = Mutex::new(Some((other, tell)));
    *store.on_busy.lock() = Some(Box::new({
        let inner = host.inner.clone();
        move || {
            if let Some((other, tell)) = tell.lock().take() {
                let _ = tell.send(inner.live.try_lock().is_some());
                other.execute_batch("COMMIT").unwrap();
            }
        }
    }));
    let free = tokio::time::timeout(Duration::from_secs(60), told).await;
    assert!(free.unwrap().unwrap(), "the live sessions are held");
    *store.on_busy.lock() = None;
    load_once_given_back(&host_on(&store, quiet_factory()), &id).await;
}

#[tokio::test]
async fn a_load_that_fails_after_its_claim_gives_the_session_back() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    store.execute_batch("ALTER TABLE ui_events RENAME TO ui_events_away;");
    let failing = host_on(&store, quiet_factory());
    assert!(failing.load_session(&id, None).await.is_err());
    store.execute_batch("ALTER TABLE ui_events_away RENAME TO ui_events;");
    host.load_session(&id, None).await.unwrap();
}

#[tokio::test]
async fn a_start_whose_claim_is_refused_leaves_nothing_stored() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SessionStore::open(&dir.path().join("sessions.db")).unwrap());
    let host = host_on(&store, quiet_factory());
    store.execute_batch(
        "CREATE TRIGGER no_owner BEFORE INSERT ON ui_session_owners \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    assert!(host.start_session(SessionOptions::default()).await.is_err());
    assert_eq!(host.list_sessions().unwrap().len(), 0);
    let marks = std::fs::read_dir(dir.path().join("sessions.db.open")).unwrap();
    let marks = marks.map(|entry| entry.unwrap().file_name());
    assert_eq!(marks.filter(|name| name != ".gate").count(), 0);
}

/// Another connection holds the write lock for longer than one wait: the event and the state are
/// written once it lets go, and the session stays open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_held_past_one_wait_does_not_close_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    store.set_busy_step(Duration::from_millis(20));
    let other = Arc::new(Mutex::new(rusqlite::Connection::open(&path).unwrap()));
    *store.on_busy.lock() = Some(Box::new({
        let other = other.clone();
        move || other.lock().execute_batch("COMMIT").unwrap()
    }));
    for mode in ["ask", "readonly"] {
        other.lock().execute_batch("BEGIN IMMEDIATE").unwrap();
        session.set_mode(mode).unwrap();
    }
    assert!(!session.is_closed());
    assert_eq!(store.all_events(session.id()).unwrap().len(), 3);
    assert_eq!(
        store.load_state(session.id()).unwrap().unwrap().mode,
        "readonly"
    );
    *store.on_busy.lock() = None;
    session.close().await;
}

/// The servers of a session start at the same time: all of them are asked to initialize while
/// none has answered, and they are kept in the order they are listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_mcp_servers_of_a_session_start_together_and_keep_their_order() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let (host, _jobs) = host_with(quiet_factory());
    let names: Vec<String> = (0..16).map(|n| format!("server{n}")).collect();
    let options = SessionOptions {
        mcp_servers: names.iter().map(|n| stub.spec(n, "127.0.0.1")).collect(),
        ..SessionOptions::default()
    };
    let starting = tokio::spawn({
        let host = host.clone();
        async move { host.start_session(options).await }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while stub.seen("POST initialize") < 16 {
        assert!(
            std::time::Instant::now() < deadline,
            "{} of 16 started",
            stub.seen("POST initialize")
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    while !starting.is_finished() {
        assert!(std::time::Instant::now() < deadline, "never started");
        stub.release.notify_waiters();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let session = starting.await.unwrap().unwrap();
    let kept: Vec<String> = session
        .mcp
        .lock()
        .await
        .iter()
        .map(|c| c.spec.name.clone())
        .collect();
    assert_eq!(kept, names);
    session.close().await;
}

/// A close that spares held sessions gives up the start of an unheld session's servers instead
/// of waiting for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_unless_held_does_not_wait_for_servers_that_are_starting() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.close().await;
    // a load holds the load lock of the id while the servers start
    let servers = Some(vec![stub.spec("silent", "127.0.0.1")]);
    let loading = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.load_session(&id, servers).await.map(|_| ()) }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while stub.seen("POST initialize") == 0 {
        assert!(std::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let session = host.session(&id).unwrap();
    // under the start limit of one server (30 s): the close cancels the start
    let closed = tokio::time::timeout(Duration::from_secs(20), session.close_unless_held()).await;
    assert!(closed.expect("the close waited for the server"));
    loading.await.unwrap().unwrap();
    stub.release.notify_waiters();
}

/// A session taken into a handle while a close that spares held sessions was giving up its
/// servers' start keeps the session and gets its servers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_held_after_all_gets_the_servers_whose_start_was_given_up() {
    let stub = McpStub::start(OnDelete::Answer).await;
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.state.lock().mcp_servers = vec![stub.spec("late", "127.0.0.1")];
    // as a load: under the load lock, its hold taken, its servers started
    let load = crate::session::lifecycle_tests::hold_load_lock(&host, &id).await;
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close_unless_held().await }
    });
    crate::session::lifecycle_tests::load_waits_or(&host, &id, || closing.is_finished()).await;
    let hold = session.hold();
    session.start_mcp_servers().await;
    drop(load);
    assert!(!closing.await.unwrap());
    assert_eq!(session.mcp.lock().await.len(), 1);
    drop(hold);
    session.close().await;
}

/// The turn slot and the panicked turn's end go together, as for any other turn: a prompt sent on
/// that event is not refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicked_turn_records_its_end_only_as_it_frees_the_slot() {
    let factory = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let ends = || {
        let events = host.stored_events(session.id(), 0).unwrap();
        events.iter().filter(|e| e.kind == kind::TURN_END).count()
    };
    let held = session.active.lock();
    let ending = std::thread::spawn({
        let session = session.clone();
        move || session.end_panicked_turn("t1", &Default::default(), &"a bug")
    });
    let watched_until = std::time::Instant::now() + Duration::from_millis(500);
    while std::time::Instant::now() < watched_until {
        assert_eq!(
            ends(),
            0,
            "the end was recorded with the turn lock held elsewhere"
        );
        std::thread::yield_now();
    }
    drop(held);
    ending.join().unwrap();
    assert_eq!(ends(), 1);
}

#[tokio::test]
async fn a_panicked_turn_ends_its_open_calls_with_their_terminal_and_signal() {
    let factory = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.in_flight.lock().push(InFlightCall {
        id: "c1".into(),
        name: "bash".into(),
        path: None,
        old_text: None,
        kind: ish_data_plane::events::ToolKind::Execute,
        locations: Vec::new(),
        gated: false,
        refused: None,
        terminal_id: Some("term-1".into()),
        signal: Some("SIGKILL".into()),
        unfinished: true,
    });
    session.end_panicked_turn("t1", &Default::default(), &"a bug");
    let events = host.stored_events(session.id(), 0).unwrap();
    let end = events.iter().find(|e| e.kind == kind::TURN_END).unwrap();
    assert_eq!(end.payload["error"]["code"], "unclassified_error");
    assert_eq!(end.payload["error"]["message"], end.payload["message"]);
    let ended = events.iter().find(|e| e.kind == kind::TOOL_END).unwrap();
    assert_eq!(ended.payload["terminal_id"], "term-1", "{ended:?}");
    assert_eq!(ended.payload["signal"], "SIGKILL", "{ended:?}");
}

/// A turn that outlives its host's last handle keeps its session marked, and the mark is free
/// once the turn has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_turn_keeps_the_mark_after_its_host_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (held, mut began, release) = super::tests::HeldTool::new();
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "x"}))]),
        response(Some("done"), vec![]),
    ]);
    let factory = TestFactory::new(model, vec![held]);
    let db = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&db).unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.set_mode("auto").unwrap();
    let id = session.id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), began.recv())
        .await
        .expect("the call runs")
        .unwrap();
    drop(host);
    assert!(super::open_mark::OpenMark::take(&store, &id).is_err());
    release.send(()).unwrap();
    while turn.next().await.is_some() {}
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while super::open_mark::OpenMark::take(&store, &id).is_err() {
        assert!(std::time::Instant::now() < deadline, "the mark stayed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Wait until `users` callers hold or wait for the load lock of `id`.
async fn load_lock_users(host: &SessionHost, id: &str, users: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while host
        .inner
        .load_locks
        .lock()
        .get(id)
        .is_none_or(|lock| lock.users < users)
    {
        assert!(std::time::Instant::now() < deadline, "nobody came");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// A close of an unheld session waits behind a load that takes a hold: the load still has the
/// servers it names when it returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_load_ahead_of_a_sparing_close_gets_its_servers() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let lock = crate::session::lifecycle_tests::hold_load_lock(&host, &id).await;
    let servers = Some(vec![stub.spec("one", "127.0.0.1")]);
    let loading = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move {
            let loaded = host.load_session_held(&id, servers).await.unwrap();
            let count = loaded.session.mcp.lock().await.len();
            (loaded, count)
        }
    });
    load_lock_users(&host, &id, 2).await;
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close_unless_held().await }
    });
    load_lock_users(&host, &id, 3).await;
    drop(lock);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !loading.is_finished() {
        assert!(std::time::Instant::now() < deadline, "the load never ended");
        stub.release.notify_waiters();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (loaded, count) = loading.await.unwrap();
    assert_eq!(count, 1, "loaded without its server");
    assert!(!closing.await.unwrap());
    drop(loaded);
    session.close().await;
}

/// A store on disk, a session in it, and a second connection to lock it with.
async fn lockable() -> (
    tempfile::TempDir,
    SessionHost,
    Arc<Session>,
    rusqlite::Connection,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let other = rusqlite::Connection::open(&path).unwrap();
    (dir, host, session, other)
}

/// The insert of an event alone meets a lock that lasts longer than one try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_insert_is_tried_again_while_the_store_is_locked() {
    let (_dir, host, session, other) = lockable().await;
    host.store().set_busy_step(Duration::from_millis(20));
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let other = Mutex::new(other);
    *host.store().on_busy.lock() = Some(Box::new(move || {
        other.lock().execute_batch("COMMIT").unwrap()
    }));
    let event = session.emit_made_up(kind::WARNING, json!({"code": "test", "message": "x"}));
    assert!(!event.event_id.is_empty());
    assert_eq!(host.store().all_events(session.id()).unwrap().len(), 2);
    assert!(!session.is_closed());
    *host.store().on_busy.lock() = None;
    session.close().await;
}

/// A lock nobody gives up: a write fails within its limit, and a close that comes while it
/// waits ends in time for a server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_locked_for_good_holds_up_neither_a_write_nor_a_close_for_long() {
    use crate::http_api::SESSION_CLOSE_DEADLINE;
    for closes in [false, true] {
        let (_dir, host, session, other) = lockable().await;
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let writing = tokio::task::spawn_blocking({
            let session = session.clone();
            move || session.emit_made_up(kind::WARNING, json!({"code": "test", "message": "x"}))
        });
        if closes {
            tokio::time::timeout(SESSION_CLOSE_DEADLINE, session.close())
                .await
                .expect("the close outlasted a server's wait");
            writing.await.unwrap();
        } else {
            assert!(writing.await.unwrap().event_id.is_empty());
            let waited = started.elapsed();
            assert!(
                waited < store::BUSY_LIMIT + Duration::from_secs(5),
                "{waited:?}"
            );
        }
        other.execute_batch("COMMIT").unwrap();
        drop(host);
    }
}

/// All that a close writes waits for a locked store within one limit, and the sessions of a store that
/// close together wait at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_writes_of_sessions_that_close_together_share_one_wait() {
    let (_dir, host, first, other) = lockable().await;
    let mut sessions = vec![first];
    for _ in 1..64 {
        sessions.push(host.start_session(SessionOptions::default()).await.unwrap());
    }
    // (long beside a stall of a loaded machine)
    let last = Duration::from_secs(1);
    for session in &sessions {
        session.close_waits.set_limits(store::CloseLimits {
            busy: [last / 2, last],
            ..store::CloseLimits::STANDARD
        });
    }
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    host.shutdown().await;
    let waited = started.elapsed();
    other.execute_batch("COMMIT").unwrap();
    eprintln!("64 sessions closed in {waited:?} with {last:?} each");
    // one after another they would take 64 times as long, and a release alone 10 s
    assert!(waited < last * 32, "{waited:?}");
}

/// The releases a locked store refused are tried again without waiting on the store's connection: a
/// session that closes meanwhile (the last of many on a loaded machine) does not queue behind them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_tried_again_does_not_hold_up_a_close() {
    let (_dir, host, late, other) = lockable().await;
    let mut early = Vec::new();
    for _ in 0..64 {
        early.push(host.start_session(SessionOptions::default()).await.unwrap());
    }
    // (long beside a stall of a loaded machine)
    let last = Duration::from_secs(1);
    for session in early.iter().chain([&late]) {
        session.close_waits.set_limits(store::CloseLimits {
            busy: [last / 2, last],
            ..store::CloseLimits::STANDARD
        });
    }
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    futures::future::join_all(early.iter().map(|session| session.close())).await;
    // every refused release has been tried again once by now
    tokio::time::sleep(last).await;
    let started = std::time::Instant::now();
    late.close().await;
    let waited = started.elapsed();
    other.execute_batch("COMMIT").unwrap();
    // behind 64 tries that each wait for the store it would take 30 s
    assert!(waited < last * 16, "{waited:?}");
}

/// Jobs whose end takes until the test lets it go; it says how long the close waits for it.
struct EndlessJobs {
    within: Mutex<Option<Duration>>,
    go_on: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl JobHost for EndlessJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        NoJobs.subscribe()
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        Vec::new()
    }
    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        NoJobs.end(session_id, job_id)
    }
    fn end_all(&self, _session_id: &str, within: Duration) -> JobsEnded {
        *self.within.lock() = Some(within);
        let _ = self.go_on.lock().recv();
        JobsEnded::default()
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded.to_vec()
    }
}

/// A turn, a job and an MCP server that do not end and a locked store hold up one close together no
/// longer than its one limit, and what it did not wait for is said. A store that is free by the last
/// writes has them all: nothing before uses up their share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_close_that_everything_holds_up_ends_in_its_one_limit() {
    let ms = Duration::from_millis;
    for freed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(SessionStore::open(&path).unwrap());
        store.set_busy_step(ms(20));
        let (go_on, gate) = std::sync::mpsc::channel();
        let jobs = Arc::new(EndlessJobs {
            within: Mutex::default(),
            go_on: Mutex::new(gate),
        });
        let host = SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: quiet_factory(),
            jobs: jobs.clone(),
        });
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        // the limit of the answer is far away: the parts keep to theirs
        session.close_waits.set_limits(store::CloseLimits {
            turn: ms(150),
            stop: ms(350),
            record: ms(450),
            all: ms(950),
            answer: Duration::from_secs(60),
            busy: [ms(100), ms(1_000)],
        });
        let stub = McpStub::start(OnDelete::Never).await;
        let start = mcp::ServerStart::new(stub.spec("deaf", "127.0.0.1"), None);
        let connection = mcp::start_server(&start, true, None).await.unwrap();
        session.mcp.lock().await.push(connection);
        let (turn, _slot) = ActiveTurn::new(CancellationToken::new());
        *session.active.lock() = Some(turn);

        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let other = Arc::new(Mutex::new(other));
        if freed {
            let (other, waits) = (other.clone(), session.close_waits.clone());
            *store.on_busy.lock() = Some(Box::new(move || {
                if waits.at_last_writes() {
                    let _ = other.lock().execute_batch("COMMIT");
                }
            }));
        }
        let started = std::time::Instant::now();
        let said = host.close_session(session.id()).await.unwrap();
        let took = started.elapsed();
        // the wait for the turn alone would be 12 s, that for the server 5 s
        assert!(took < Duration::from_secs(5), "{took:?}");
        for part in ["turn", "jobs", "deaf"] {
            assert!(said.iter().any(|it| it.contains(part)), "{part}: {said:?}");
        }
        assert_eq!(stub.seen("DELETE"), 1, "the server was asked to stop");
        let within = jobs.within.lock().take().expect("the jobs were ended");
        assert!(within <= ms(400), "{within:?}");
        *store.on_busy.lock() = None;
        if freed {
            let last = store.all_events(session.id()).unwrap().pop().unwrap();
            assert_eq!(last.kind, kind::SESSION_CLOSED);
            let owners = "SELECT COUNT(*) FROM ui_session_owners";
            let owners = other
                .lock()
                .query_row(owners, [], |row| row.get::<_, i64>(0));
            assert_eq!(owners.unwrap(), 0, "the session is released");
        } else {
            other.lock().execute_batch("COMMIT").unwrap();
        }
        go_on.send(()).unwrap();
    }
}

/// The MCP servers are stopped while the jobs still end: here the jobs end only once a server was
/// asked to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_close_ends_jobs_and_stops_servers_at_the_same_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SessionStore::open(&dir.path().join("sessions.db")).unwrap());
    let (go_on, gate) = std::sync::mpsc::channel();
    let host = SessionHost::new(SessionHostConfig {
        store,
        factory: quiet_factory(),
        jobs: Arc::new(EndlessJobs {
            within: Mutex::default(),
            go_on: Mutex::new(gate),
        }),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let stub = Arc::new(McpStub::start(OnDelete::Answer).await);
    let start = mcp::ServerStart::new(stub.spec("quick", "127.0.0.1"), None);
    let connection = mcp::start_server(&start, true, None).await.unwrap();
    session.mcp.lock().await.push(connection);
    let asked = stub.clone();
    let letting_go = tokio::spawn(async move {
        while asked.seen("DELETE") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        go_on.send(())
    });
    let said = host.close_session(session.id()).await.unwrap();
    assert_eq!(said, Vec::<String>::new());
    letting_go.await.unwrap().unwrap();
}

/// What a close may not cut short (here an open that has the lock) holds up its answer no longer
/// than the limit; the answer says so, and the close goes on.
#[tokio::test]
async fn a_close_that_cannot_begin_answers_in_time_and_goes_on() {
    let (_dir, host, session, _other) = lockable().await;
    let answer = Duration::from_millis(50);
    session.close_waits.set_limits(store::CloseLimits {
        answer,
        ..store::CloseLimits::STANDARD
    });
    let guard = host.inner.lock_session(session.id()).await;
    let started = std::time::Instant::now();
    let said = host.close_session(session.id()).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        said.iter().any(|it| it.contains("still closing")),
        "{said:?}"
    );
    assert!(!session.close_finished());
    drop(guard);
    session.shutdown.cancelled().await;
    let last = host.store().all_events(session.id()).unwrap().pop();
    assert_eq!(last.unwrap().kind, kind::SESSION_CLOSED);
}

/// Poll `future` once, so that it starts its task, wait until that task has sent its answer,
/// then drop the future with the answer unread. For a test on a
/// one-thread runtime, where the task cannot answer within that first poll.
async fn drop_after_the_answer<F: std::future::Future>(host: &SessionHost, future: F) {
    use futures::FutureExt;
    let before = host.inner.answers.load(Ordering::SeqCst);
    let mut future = Box::pin(future);
    assert!((&mut future).now_or_never().is_none());
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while host.inner.answers.load(Ordering::SeqCst) == before {
        assert!(std::time::Instant::now() < deadline, "no answer");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    drop(future);
}

/// A create or load whose caller goes once the answer is on its way leaves no session behind,
/// and holds its slot until then.
#[tokio::test]
async fn an_answer_nobody_read_closes_the_session() {
    for load in [false, true] {
        let (host, _jobs) = host_with(quiet_factory());
        let slot = Arc::new(());
        let origin = ClientOrigin {
            keep: Some(slot.clone()),
            ..ClientOrigin::unrestricted()
        };
        if load {
            let session = host.start_session(SessionOptions::default()).await.unwrap();
            let id = session.id().to_string();
            session.close().await;
            drop_after_the_answer(&host, host.load_session_for_client(&id, None, origin)).await;
        } else {
            let options = SessionOptions::default();
            drop_after_the_answer(&host, host.start_session_for_client(options, origin)).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while Arc::strong_count(&slot) > 1 || !host.inner.live.lock().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "load {load}: a session nobody has stays live"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// The session and its owner are stored together or not at all.
#[tokio::test]
async fn a_start_whose_owner_cannot_be_stored_stores_no_session() {
    let (host, _jobs) = host_with(quiet_factory());
    host.store().execute_batch(
        "CREATE TRIGGER no_owner BEFORE INSERT ON ui_session_owners \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END; \
         CREATE TRIGGER no_delete BEFORE DELETE ON ui_sessions \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    assert!(host.start_session(SessionOptions::default()).await.is_err());
    assert_eq!(host.list_sessions().unwrap().len(), 0);
}

/// A host that was replaced cannot delete the new owner's session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_that_was_replaced_cannot_delete_the_session() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.set_mode("ask").unwrap();
    store.execute_batch(&format!(
        "UPDATE ui_session_owners SET host='the new owner' WHERE session_id='{id}'"
    ));
    assert!(host.delete_session(&id).await.is_err());
    assert!(store.exists(&id).unwrap());
    assert_eq!(store.all_events(&id).unwrap().len(), 2);
}

/// A mode or option whose change was not logged is not what the session has when loaded again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_was_not_logged_is_not_stored() {
    for config in [false, true] {
        let (host, _jobs) = host_with(quiet_factory());
        let options = SessionOptions {
            mode: Some("ask".into()),
            settings: super::tests::asking(),
            ..SessionOptions::default()
        };
        let session = host.start_session(options).await.unwrap();
        let id = session.id().to_string();
        let effort = |session: &Session| {
            let options = session.config();
            options
                .into_iter()
                .find(|o| o.key == "effort")
                .unwrap()
                .value
        };
        let before = effort(&session);
        let (refused, result) = if config {
            refuse_events(host.store(), kind::CONFIG_CHANGED);
            let other = if before == json!("high") {
                "low"
            } else {
                "high"
            };
            (
                kind::CONFIG_CHANGED,
                session.set_config("effort", json!(other)).map(|_| ()),
            )
        } else {
            refuse_events(host.store(), kind::MODE_CHANGED);
            (kind::MODE_CHANGED, session.set_mode("auto"))
        };
        assert!(result.is_err(), "{refused}");
        tokio::time::timeout(Duration::from_secs(20), session.shutdown.cancelled())
            .await
            .expect("the session closed");
        accept_events(host.store());
        let loaded = host.load_session(&id, None).await.unwrap().session;
        assert_eq!(loaded.mode(), Mode::Ask);
        assert_eq!(effort(&loaded), before);
        assert!(loaded.state.lock().config_set.is_empty());
    }
}

/// A factory whose one option, `model`, takes the listed values and has the first by default.
struct Models(Vec<&'static str>, Arc<TestFactory>);

impl SessionFactory for Models {
    fn config_options(&self, _context: &SessionContext) -> Vec<ConfigOption> {
        let names = self.0.iter().map(|name| json!(name)).collect();
        vec![ConfigOption::model("The model", self.0[0], names)]
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.1.build_turn(build)
    }
}

/// The client's choice of a value that is gone is replaced on load, and that is in the log once.
#[tokio::test]
async fn a_choice_that_no_longer_holds_is_replaced_with_an_event() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = |models: &[&'static str]| {
        SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: Arc::new(Models(models.to_vec(), quiet_factory())),
            jobs: Arc::new(NoJobs),
        })
    };
    let changes = |id: &str| -> Vec<Value> {
        let events = store.all_events(id).unwrap();
        let changed = events.iter().filter(|e| e.kind == kind::CONFIG_CHANGED);
        changed.map(|e| e.payload["value"].clone()).collect()
    };
    let first = host(&["one", "two"]);
    let session = first.start_session(Default::default()).await.unwrap();
    let id = session.id().to_string();
    session.set_config("model", json!("two")).unwrap();
    first.close_session(&id).await.unwrap();
    // a definition that has the value keeps it and says nothing
    let kept = host(&["one", "two"]);
    let loaded = kept.load_session(&id, None).await.unwrap().session;
    assert_eq!(loaded.config()[0].value, json!("two"));
    assert_eq!(changes(&id), [json!("two")]);
    kept.close_session(&id).await.unwrap();

    let gone = host(&["one", "three"]);
    let loaded = gone.load_session(&id, None).await.unwrap();
    assert_eq!(loaded.session.config()[0].value, json!("one"));
    assert_eq!(changes(&id), [json!("two"), json!("one")]);
    let events = store.all_events(&id).unwrap();
    assert_eq!(loaded.last_sequence, events.last().unwrap().sequence);
    gone.close_session(&id).await.unwrap();
    // the value is the definition's now: no choice is left that another load would replace
    let again = host(&["three", "one"]);
    let loaded = again.load_session(&id, None).await.unwrap().session;
    assert_eq!(loaded.config()[0].value, json!("three"));
    assert_eq!(changes(&id).len(), 2);
}

/// A delete whose close panics gives the session up all the same.
#[tokio::test]
async fn a_delete_whose_close_panicked_keeps_no_owner() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory: quiet_factory(),
        jobs: Arc::new(PanickingJobs),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let deleting = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.delete_session(&id).await }
    });
    assert!(deleting.await.unwrap_err().is_panic());
    let other = host_on(&store, quiet_factory());
    other.load_session(&id, None).await.unwrap();
}

/// The last state and the end of a closing session wait for a lock as long as any statement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_waits_out_a_lock_before_its_last_writes() {
    let (_dir, host, session, other) = lockable().await;
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close().await }
    });
    // the lock lasts past the one short try of the other writes of a closing session
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    other.execute_batch("COMMIT").unwrap();
    closing.await.unwrap();
    let summary = host.summary(session.id()).unwrap();
    assert_eq!(summary.closed_reason.as_deref(), Some("closed"));
}

/// The first try of a write waits for a lock however long this process's own connection was
/// waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_that_waited_for_the_connection_still_waits_for_the_lock() {
    let (_dir, host, session, other) = lockable().await;
    let store = host.store().clone();
    // longer than a loaded machine stalls, and shorter than the connection is held
    store.set_busy_limit(Duration::from_secs(2));
    let (taken, is_taken) = std::sync::mpsc::channel::<()>();
    let writing = store.clone();
    let holder = std::thread::spawn(move || {
        writing.with_connection_busy(|| {
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            taken.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(2_500));
        });
        std::thread::sleep(Duration::from_millis(200));
        other.execute_batch("COMMIT").unwrap();
    });
    is_taken.recv_timeout(Duration::from_secs(20)).unwrap();
    let event = session.emit_made_up(kind::WARNING, json!({"code": "test", "message": "x"}));
    holder.join().unwrap();
    assert!(!event.event_id.is_empty());
    assert_eq!(store.all_events(session.id()).unwrap().len(), 2);
    session.close().await;
}

/// A load that takes no hold leaves the start a sparing close gave up given up: the close does
/// not wait for that load's servers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unheld_load_ahead_of_a_sparing_close_does_not_hold_it_up() {
    let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
    let (host, _jobs) = host_with(quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let lock = crate::session::lifecycle_tests::hold_load_lock(&host, &id).await;
    let servers = Some(vec![stub.spec("one", "127.0.0.1")]);
    let loading = tokio::spawn({
        let (host, id) = (host.clone(), id.clone());
        async move { host.load_session(&id, servers).await.map(drop) }
    });
    load_lock_users(&host, &id, 2).await;
    let closing = tokio::spawn({
        let session = session.clone();
        async move { session.close_unless_held().await }
    });
    load_lock_users(&host, &id, 3).await;
    drop(lock);
    // the server is never released
    let closed = tokio::time::timeout(Duration::from_secs(20), closing)
        .await
        .expect("the close ended")
        .unwrap();
    assert!(closed);
    loading.await.unwrap().unwrap();
}

/// Two options changed at once: the later `config_changed` has both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_changed_lists_the_values_as_they_are_when_it_is_logged() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, defined("small", &["small", "large"]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    for round in 0..50 {
        let (effort, model) = if round % 2 == 0 {
            ("high", "large")
        } else {
            ("low", "small")
        };
        let held = session.state.lock();
        let changes: Vec<_> = [("effort", effort), ("model", model)]
            .into_iter()
            .map(|(key, value)| {
                let session = session.clone();
                std::thread::spawn(move || session.set_config(key, json!(value)).unwrap())
            })
            .collect();
        std::thread::sleep(Duration::from_millis(5));
        drop(held);
        for change in changes {
            change.join().unwrap();
        }
        let events = host.stored_events(session.id(), 0).unwrap();
        let last = events
            .iter()
            .rfind(|e| e.kind == kind::CONFIG_CHANGED)
            .unwrap();
        let listed: BTreeMap<&str, &Value> = last.payload["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| (option["key"].as_str().unwrap(), &option["value"]))
            .collect();
        assert_eq!(listed["effort"], effort, "round {round}");
        assert_eq!(listed["model"], model, "round {round}");
    }
    session.close().await;
}

/// A mode change that meets a close is stored exactly when it is reported done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mode_change_that_meets_a_close_is_stored_only_if_it_is_reported_done() {
    let (_dir, host, session, _other) = lockable().await;
    let id = session.id().to_string();
    let (go, may_go) = std::sync::mpsc::channel::<()>();
    let (checked, is_checked) = std::sync::mpsc::channel::<()>();
    let may_go = Mutex::new(may_go);
    let closed = session.shutdown.clone();
    let (written, is_written) = std::sync::mpsc::channel::<()>();
    let is_written = Mutex::new(is_written);
    *session.control_hook.lock() = Some(Arc::new(move |point: &str| match point {
        "checked" => {
            checked.send(()).unwrap();
            let _ = may_go.lock().recv_timeout(Duration::from_secs(20));
        }
        // the change goes on between the close's last save and its end, and gets as far as it
        // can: nothing may let it write there
        "closing" => {
            go.send(()).unwrap();
            let _ = is_written.lock().recv_timeout(Duration::from_millis(500));
        }
        // give the close the time to log its end, if nothing keeps it from doing so
        _ => {
            let _ = written.send(());
            let until = std::time::Instant::now() + Duration::from_millis(500);
            while !closed.is_cancelled() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }));
    let change = std::thread::spawn({
        let session = session.clone();
        move || session.set_mode("ask")
    });
    is_checked.recv_timeout(Duration::from_secs(20)).unwrap();
    session.close().await;
    let done = change.join().unwrap().is_ok();
    let stored = host.store().load_state(&id).unwrap().unwrap().mode;
    assert_eq!(
        stored == "ask",
        done,
        "stored {stored}, reported done: {done}"
    );
}

/// Something a server's notice was told of: the request ids, in the order told.
fn hearing() -> (Arc<RequestNotice>, Arc<Mutex<Vec<String>>>) {
    let heard: Arc<Mutex<Vec<String>>> = Arc::default();
    let told = heard.clone();
    let notice = move |event: &CoreEvent| {
        let id = event.payload_str("request_id").unwrap();
        told.lock().push(id.to_string());
    };
    (Arc::new(notice), heard)
}

/// A session with an open turn that asked `r1`; the next read of its open turn says that it began
/// and waits to be let on.
async fn asked_and_read_held() -> (
    SessionHost,
    Arc<Session>,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let factory = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t1", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up(kind::QUESTION_REQUESTED, json!({"request_id": "r0"}));
    session.emit_made_up(kind::QUESTION_RESOLVED, json!({"request_id": "r0"}));
    session.emit_made_up(kind::PERMISSION_REQUESTED, json!({"request_id": "r1"}));
    let (began, reading) = std::sync::mpsc::channel();
    let (go_on, held) = std::sync::mpsc::channel::<()>();
    *store.on_open_turn.lock() = Some(Box::new(move || {
        began.send(()).unwrap();
        held.recv_timeout(Duration::from_secs(20)).unwrap();
    }));
    (host, session, reading, go_on)
}

const READ_WAIT: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_notice_is_told_of_each_request_once_whenever_it_came() {
    let (_host, session, reading, go_on) = asked_and_read_held().await;
    let (notice, heard) = hearing();
    let read = session.tell_requests_to(&notice).unwrap();
    assert!(session.tell_requests_to(&notice).is_none(), "known");
    reading.recv_timeout(READ_WAIT).unwrap();
    // between the registration and the read: one more is asked, and the first is answered
    session.emit_made_up(kind::PLAN_PRESENTED, json!({"request_id": "r2"}));
    session.emit_made_up(kind::PERMISSION_RESOLVED, json!({"request_id": "r1"}));
    go_on.send(()).unwrap();
    read.await.unwrap().unwrap();
    session.emit_made_up(kind::QUESTION_REQUESTED, json!({"request_id": "r3"}));
    assert_eq!(*heard.lock(), ["r2", "r1", "r3"]);
}

/// Also when that turn is over and the next one runs by the time the store is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_notice_is_told_of_a_request_whose_turn_ended_before_the_read() {
    let (_host, session, reading, go_on) = asked_and_read_held().await;
    let (notice, heard) = hearing();
    let read = session.tell_requests_to(&notice).unwrap();
    reading.recv_timeout(READ_WAIT).unwrap();
    session.emit_made_up(kind::PERMISSION_RESOLVED, json!({"request_id": "r1"}));
    session.emit_made_up(kind::TURN_END, json!({"turn_id": "t1"}));
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t2", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up(kind::QUESTION_REQUESTED, json!({"request_id": "r2"}));
    go_on.send(()).unwrap();
    read.await.unwrap().unwrap();
    assert_eq!(*heard.lock(), ["r2", "r1"]);
}

/// A long turn is read for a new notice while the turn goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_are_recorded_while_the_open_requests_are_read() {
    let (_host, session, reading, go_on) = asked_and_read_held().await;
    let (notice, heard) = hearing();
    let telling = {
        let (session, notice) = (session.clone(), notice.clone());
        std::thread::spawn(move || session.tell_requests_to(&notice))
    };
    reading.recv_timeout(READ_WAIT).unwrap();
    let (done, recorded) = std::sync::mpsc::channel();
    let writer = session.clone();
    std::thread::spawn(move || {
        writer.emit_made_up(kind::TOKEN, json!({"text": "on"}));
        let _ = done.send(());
    });
    let during = recorded.recv_timeout(READ_WAIT);
    go_on.send(()).unwrap();
    assert!(during.is_ok(), "the event waited for the read");
    telling.join().unwrap().unwrap().await.unwrap().unwrap();
    assert_eq!(*heard.lock(), ["r1"]);
}

/// Damage the stored `permission_requested` of a log, or repair it.
fn damage_request(store: &SessionStore) {
    store.execute_batch(
        "UPDATE ui_events SET payload_json='{' || payload_json WHERE kind='permission_requested'",
    );
}

fn repair_request(store: &SessionStore) {
    store.execute_batch(
        "UPDATE ui_events SET payload_json=substr(payload_json, 2) WHERE kind='permission_requested'",
    );
}

/// The later requests come as they are asked, the one it could not read once the store can be read.
#[tokio::test]
async fn a_notice_whose_first_read_fails_is_told_of_every_request_once() {
    let factory = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let host = host_on(&store, factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t1", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up(kind::PERMISSION_REQUESTED, json!({"request_id": "r1"}));
    damage_request(&store);
    let (notice, heard) = hearing();
    let read = session.tell_requests_to(&notice).unwrap().await.unwrap();
    assert!(read.is_err(), "the store's error is known");
    session.emit_made_up(kind::QUESTION_REQUESTED, json!({"request_id": "r2"}));
    assert_eq!(*heard.lock(), ["r2"]);
    assert!(!session.is_closed());

    let read = session.tell_requests_to(&notice).unwrap().await.unwrap();
    assert!(read.is_err(), "still damaged");
    repair_request(&store);
    let read = session.tell_requests_to(&notice).expect("read again");
    read.await.unwrap().unwrap();
    assert_eq!(*heard.lock(), ["r2", "r1"]);
    assert!(session.tell_requests_to(&notice).is_none(), "all is told");
    session.emit_made_up(kind::PLAN_PRESENTED, json!({"request_id": "r3"}));
    assert_eq!(*heard.lock(), ["r2", "r1", "r3"]);
}

/// A session file with a turn its process left open, whose request cannot be read.
async fn damaged_turn(path: &std::path::Path) -> (Arc<SessionStore>, String) {
    let store = Arc::new(SessionStore::open(path).unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t1", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up(kind::PERMISSION_REQUESTED, json!({"request_id": "r1"}));
    damage_request(&store);
    (store.clone(), session.id().to_string())
}

#[tokio::test]
async fn a_load_that_cannot_read_the_open_turn_fails_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let (store, id) = damaged_turn(&path).await;
    let before = store.last_sequence(&id).unwrap();
    let first = host_on(&store, quiet_factory());
    let refused = first.load_session(&id, None).await.err().expect("refused");
    assert!(
        refused.message.starts_with("session store: "),
        "{refused:?}"
    );
    assert!(first.session(&id).is_err(), "it is not live");
    assert_eq!(store.last_sequence(&id).unwrap(), before);

    // another host can own it while the first one lives, and then the first one again
    repair_request(&store);
    let other = Arc::new(SessionStore::open(&path).unwrap());
    let second = host_on(&other, quiet_factory());
    let loaded = second.load_session(&id, None).await.unwrap();
    let added = second.stored_events(&id, before).unwrap();
    let kinds: Vec<&str> = added.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds[..2], [kind::PERMISSION_RESOLVED, kind::TURN_END]);
    loaded.session.close().await;
    first.load_session(&id, None).await.unwrap();
}

#[tokio::test]
async fn a_session_whose_open_turn_cannot_be_read_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id) = damaged_turn(&dir.path().join("s.db")).await;
    let host = host_on(&store, quiet_factory());
    let path = dir.path().join("s.db");
    assert_refused_delete_changes_nothing(&host, &path, &id).await;
    host.delete_session(&id).await.unwrap();
    assert!(!store.exists(&id).unwrap());
}

/// The store refuses to say that a delete was begun, which is written before the first file goes.
fn refuse_delete(store: &SessionStore) {
    store.execute_batch(
        "CREATE TRIGGER refuse_delete BEFORE UPDATE ON ui_sessions WHEN NEW.closed_reason='deleted' \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
}

/// The row of the only session of the store at `path`, and how many events there are.
fn stored_row(path: &std::path::Path) -> (String, Option<String>, i64, i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let row = "SELECT state_json, closed_reason, updated_ms, (SELECT count(*) FROM ui_events) FROM ui_sessions";
    conn.query_row(row, [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .unwrap()
}

/// A delete the store refuses leaves a session as it was, of which a part cannot be read.
async fn assert_refused_delete_changes_nothing(
    host: &SessionHost,
    path: &std::path::Path,
    id: &str,
) {
    let before = stored_row(path);
    refuse_delete(host.store());
    assert!(host.delete_session(id).await.is_err());
    assert_eq!(stored_row(path), before);
    host.store().execute_batch("DROP TRIGGER refuse_delete;");
}

/// A call without a result in the conversation, and the end of the one before it damaged in the log.
#[tokio::test]
async fn a_session_whose_last_results_cannot_be_read_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    session.emit_made_up(
        kind::TURN_START,
        json!({"turn_id": "t1", "prompt": [], "source": "prompt"}),
    );
    let call = |id: &str| json!({"id": id, "name": "bash", "arguments": "{}"});
    let calls =
        json!({"role": "assistant", "content": null, "tool_calls": [call("c1"), call("c2")]});
    session.state.lock().history.push(calls.into());
    session.save_state();
    session.emit_made_up(kind::TOOL_START, json!({"id": "c1", "name": "bash"}));
    let ended = json!({"id": "c1", "name": "bash", "status": "completed", "result": "done"});
    session.emit_made_up(kind::TOOL_END, ended);
    session.emit_made_up(kind::TOOL_START, json!({"id": "c2", "name": "bash"}));
    store.execute_batch("UPDATE ui_events SET payload_json='{' WHERE kind='tool_end'");
    assert_eq!(
        store.load_state(&id).unwrap().unwrap().open_calls().len(),
        2
    );
    assert!(store.results_of_last_turn(&id, false).is_err());
    drop((session, host));

    let host = host_on(&store, quiet_factory());
    assert!(host.load_session(&id, None).await.is_err());
    assert_refused_delete_changes_nothing(&host, &path, &id).await;
    host.delete_session(&id).await.unwrap();
    assert!(!store.exists(&id).unwrap());
    assert!(store.all_events(&id).unwrap().is_empty());
}

/// Remembers which jobs it was given and whether it was told to end them.
#[derive(Default)]
struct TakenJobs(Mutex<Vec<String>>);

impl JobHost for TakenJobs {
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<JobNotice> {
        NoJobs.subscribe()
    }
    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        NoJobs.list(session_id)
    }
    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        NoJobs.end(session_id, job_id)
    }
    fn end_all(&self, session_id: &str, within: Duration) -> JobsEnded {
        self.0.lock().push("end all".into());
        NoJobs.end_all(session_id, within)
    }
    fn cancel_calls(&self, session_id: &str) {
        NoJobs.cancel_calls(session_id)
    }
    fn adopt(&self, _session_id: &str, recorded: &[store::JobRecord]) -> Vec<store::JobRecord> {
        let ids = recorded.iter().map(|job| job.job_id.clone());
        self.0.lock().extend(ids);
        recorded.to_vec()
    }
}

/// Its jobs are ended all the same, and a delete the store refuses leaves the rows as they were.
#[tokio::test]
async fn a_session_whose_conversation_cannot_be_read_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let host = host_on(&store, quiet_factory());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let job = json!({"job_id": "j1", "pid": 1, "command": "serve", "started_at": 1,
        "state": "exited"});
    {
        let mut state = session.state.lock();
        state.jobs = vec![serde_json::from_value(job).unwrap()];
        state
            .history
            .push(json!({"role": "user", "content": "go"}).into());
    }
    session.save_state();
    drop((session, host));
    store.execute_batch("UPDATE ui_history SET message_json='{' WHERE position=0");
    let jobs = Arc::new(TakenJobs::default());
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory: quiet_factory(),
        jobs: jobs.clone(),
    });
    assert!(host.load_session(&id, None).await.is_err());
    assert_refused_delete_changes_nothing(&host, &path, &id).await;
    jobs.0.lock().clear();
    let deleted = host.delete_session(&id).await.unwrap();
    assert_eq!(deleted.warnings, Vec::<String>::new());
    assert_eq!(*jobs.0.lock(), ["j1", "end all"]);
    assert!(!store.exists(&id).unwrap());
}

/// A stored session that is opened to be deleted is nobody else's to use meanwhile.
#[tokio::test]
async fn a_session_opened_to_be_deleted_cannot_be_named() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id) = damaged_turn(&dir.path().join("s.db")).await;
    repair_request(&store);
    let host = host_on(&store, quiet_factory());
    let found: Arc<Mutex<Vec<bool>>> = Arc::default();
    // each write of the state on the way, from the end of the open turn to the close
    let (looks, looked, named) = (host.clone(), found.clone(), id.clone());
    *store.on_save_state.lock() = Some(Box::new(move || {
        looked.lock().push(looks.session(&named).is_ok());
    }));
    host.delete_session(&id).await.unwrap();
    *store.on_save_state.lock() = None;
    let found = found.lock();
    assert!(!found.is_empty() && !found.contains(&true), "{found:?}");
    assert!(!store.exists(&id).unwrap());
}

/// The answer says that the processes of a job whose record is damaged may still run.
#[tokio::test]
async fn a_delete_says_which_jobs_it_could_not_read() {
    // the last one is read by the store but by nothing else
    for (state, said, taken) in [
        (
            r#"{"agent_name": null, "jobs": [{"job_id": "j2"}, {"job_id": "j1", "pid": 1, "command": "serve", "started_at": 1, "state": "exited"}]}"#,
            "1 of its 2 background jobs could",
            &["j1", "end all"][..],
        ),
        (
            r#"{"jobs": 7}"#,
            "and its background jobs could",
            &["end all"],
        ),
        ("{jobs: []}", "and its background jobs could", &["end all"]),
    ] {
        let store = Arc::new(SessionStore::open_in_memory().unwrap());
        let first = host_on(&store, quiet_factory());
        let session = first
            .start_session(SessionOptions::default())
            .await
            .unwrap();
        let id = session.id().to_string();
        drop((session, first));
        store.execute_batch(&format!("UPDATE ui_sessions SET state_json='{state}'"));
        let jobs = Arc::new(TakenJobs::default());
        let host = SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: quiet_factory(),
            jobs: jobs.clone(),
        });
        let warnings = host.delete_session(&id).await.unwrap().warnings;
        assert_eq!(warnings.len(), 1, "{state}: {warnings:?}");
        assert!(warnings[0].contains(said), "{state}: {warnings:?}");
        assert_eq!(*jobs.0.lock(), taken, "{state}");
        assert!(!store.exists(&id).unwrap());
    }
}

/// Panics when it is asked to take jobs over.
struct UntakenJobs;

impl JobHost for UntakenJobs {
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<JobNotice> {
        NoJobs.subscribe()
    }
    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        NoJobs.list(session_id)
    }
    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        NoJobs.end(session_id, job_id)
    }
    fn end_all(&self, session_id: &str, within: Duration) -> JobsEnded {
        NoJobs.end_all(session_id, within)
    }
    fn cancel_calls(&self, session_id: &str) {
        NoJobs.cancel_calls(session_id)
    }
    fn adopt(&self, _session_id: &str, _recorded: &[store::JobRecord]) -> Vec<store::JobRecord> {
        panic!("no job is taken over")
    }
}

/// Its owner row and its mark go: another host opens the session while the first one lives.
#[tokio::test]
async fn a_delete_that_panics_gives_the_session_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let first = host_on(&store, quiet_factory());
    let session = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let id = session.id().to_string();
    let job = json!({"job_id": "j1", "pid": 1, "command": "serve", "started_at": 1,
        "state": "exited"});
    session.state.lock().jobs = vec![serde_json::from_value(job).unwrap()];
    session.save_state();
    session.close().await;
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory: quiet_factory(),
        jobs: Arc::new(UntakenJobs),
    });
    let (deleting, of) = (host.clone(), id.clone());
    let ended = tokio::spawn(async move { deleting.delete_session(&of).await }).await;
    assert!(ended.unwrap_err().is_panic());
    assert!(store.holder(&id).unwrap().is_none());
    let other = Arc::new(SessionStore::open(&path).unwrap());
    let second = host_on(&other, quiet_factory());
    second.load_session(&id, None).await.unwrap();
    second.delete_session(&id).await.unwrap();
    assert!(!store.exists(&id).unwrap());
    drop(host);
}

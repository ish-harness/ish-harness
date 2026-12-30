//! Bounds and access rules of the control plane: `/api/decide` calls, connections and request
//! reads, OTLP ingest, the audit log, rate buckets, the admin key, session bookkeeping and
//! shutdown. Every server here listens on a local port and talks only to the test.

use super::*;
use std::sync::atomic::AtomicUsize;
use std::sync::{Condvar, Mutex as StdMutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ADMIN: &str = "hardening-test-admin-key-at-least-32-characters";

/// A test's own folder, removed when the test ends (also when it panics).
struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("ish-hardening-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl std::ops::Deref for Root {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A core host that records every `model.decide` request and answers it with `reply`; while
/// `hold` is set, a call waits until it is cleared.
struct RecordingHost {
    requests: StdMutex<Vec<Value>>,
    reply: StdMutex<Value>,
    hold: StdMutex<bool>,
    released: Condvar,
    entered: AtomicUsize,
}

impl RecordingHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: StdMutex::new(Vec::new()),
            reply: StdMutex::new(json!({"ok": true, "data": {"answers": []}})),
            hold: StdMutex::new(false),
            released: Condvar::new(),
            entered: AtomicUsize::new(0),
        })
    }

    fn set_hold(&self, hold: bool) {
        *self.hold.lock().unwrap() = hold;
        self.released.notify_all();
    }

    fn last_request(&self) -> Value {
        self.requests.lock().unwrap().last().cloned().unwrap()
    }

    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

/// Clears a host's hold when the test ends, so that a call still held does not outlive a test
/// that failed.
struct ReleaseOnDrop(Arc<RecordingHost>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.set_hold(false);
    }
}

impl CoreHost for RecordingHost {
    fn invoke(&self, operation: &str, request: &[u8]) -> Result<Vec<u8>, ControlPlaneError> {
        if operation != "model.decide" {
            return Ok(json!({"ok": true, "data": {}}).to_string().into_bytes());
        }
        self.requests
            .lock()
            .unwrap()
            .push(serde_json::from_slice(request).unwrap());
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut hold = self.hold.lock().unwrap();
        while *hold {
            hold = self.released.wait(hold).unwrap();
        }
        Ok(self.reply.lock().unwrap().to_string().into_bytes())
    }

    fn abi_version(&self) -> u32 {
        1
    }
}

fn key_hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// A state with the admin key and `keys` (key, tenant, role) registered.
fn state_with_keys(
    root: &Path,
    core: Arc<dyn CoreHost>,
    limits: ServerLimits,
    keys: &[(&str, &str, UserRole)],
) -> AppState {
    let state = test_state(
        root.to_path_buf(),
        root.join("control.sqlite3"),
        core,
        limits,
    );
    let mut registered = state.api_keys.write();
    registered.insert(key_hash(ADMIN), ("default".into(), UserRole::Admin));
    for (key, tenant, role) in keys {
        registered.insert(key_hash(key), (tenant.to_string(), role.clone()));
    }
    drop(registered);
    state
}

/// The one HTTP client of these tests. Making a client can read every certificate of the system on
/// the calling thread (it does on Linux), so a client per request would hold up a server that runs
/// on the same thread, and a time limit would measure that instead of the server. It keeps no idle
/// connection: every request opens its own, and none outlives its test's runtime.
fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap()
    });
    &CLIENT
}

/// `serve` on the current runtime: its base URL, the stop signal and its task.
struct Served {
    base: String,
    address: SocketAddr,
    stop: Option<oneshot::Sender<Duration>>,
    task: tokio::task::JoinHandle<bool>,
}

impl Served {
    fn start(state: Arc<AppState>) -> Self {
        // made before anything is timed
        client();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, signal) = oneshot::channel();
        let task = tokio::spawn(serve(listener, state, signal));
        Self {
            base: format!("http://{address}"),
            address,
            stop: Some(stop),
            task,
        }
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(Duration::ZERO);
        let _ = self.task.await;
    }
}

async fn post(base: &str, key: &str, path: &str, body: Value) -> (u16, Value) {
    let response = client()
        .post(format!("{base}{path}"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn get(base: &str, key: &str, path: &str) -> (u16, Value) {
    let response = client()
        .get(format!("{base}{path}"))
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Wait (at most 10 s) until `condition` holds.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Hold the database so that every other connection waits to read as well as to write: in the
/// rollback journal, which a server on a file system without write-ahead logging is left in.
fn lock_out_everyone(state: &AppState) -> Connection {
    let holder = get_db_conn(state).unwrap();
    let mode: String = holder
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    holder
}

fn decide_body(extra: Value) -> Value {
    let mut body =
        json!({"provider": "openai", "api_key": "caller-own-key", "text": "t", "questions": []});
    for (name, value) in extra.as_object().unwrap() {
        body[name] = value.clone();
    }
    body
}

#[tokio::test]
async fn decide_bounds_every_caller_set_timing_and_retry_field() {
    let root = Root::new("decide-bounds");
    let host = RecordingHost::new();
    let state = Arc::new(state_with_keys(
        &root,
        host.clone(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state);
    let (status, body) = post(
        &server.base,
        ADMIN,
        "/api/decide",
        decide_body(json!({
            "timeout": 86_400,
            "retry_attempts": 10,
            "connect_timeout": 1e9,
            "headers_timeout": 1e9,
            "idle_timeout": 1e9,
            "retry_backoff_base": 1e9,
            "retry_backoff_max": 1e9,
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let sent = host.last_request();
    for (name, max) in DECIDE_BOUNDS {
        assert_eq!(sent[*name].as_f64(), Some(*max), "{name}: {sent}");
    }
    assert!(sent["retry_attempts"].is_u64(), "{sent}");
    // absent fields get the server's maximum; smaller values are kept
    let (status, _) = post(
        &server.base,
        ADMIN,
        "/api/decide",
        decide_body(json!({"timeout": 5, "retry_attempts": 0})),
    )
    .await;
    assert_eq!(status, 200);
    let sent = host.last_request();
    assert_eq!(sent["timeout"], 5);
    assert_eq!(sent["retry_attempts"], 0);
    assert_eq!(sent["headers_timeout"], 60.0);
    assert_eq!(sent["retry_backoff_max"], 5.0);
    server.stop().await;
}

#[test]
fn a_full_blocking_pool_and_hanging_decide_calls_hold_up_neither_status_nor_ui_files() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let root = Root::new("decide-pool");
    let ui = root.join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("index.html"), "<html>studio</html>").unwrap();
    std::fs::write(ui.join("app.js"), "console.log(1)").unwrap();
    let host = RecordingHost::new();
    host.set_hold(true);
    let _release = ReleaseOnDrop(host.clone());
    let limits = ServerLimits {
        decide_deadline: Duration::from_millis(300),
        max_decide_calls: 1,
        ..ServerLimits::default()
    };
    let mut state = state_with_keys(&root, host.clone(), limits, &[]);
    state.ui_dir = Some(ui);
    let state = Arc::new(state);
    runtime.block_on(async {
        let server = Served::start(state.clone());
        let base = server.base.clone();
        let first = tokio::spawn({
            let base = base.clone();
            async move { post(&base, ADMIN, "/api/decide", decide_body(json!({}))).await }
        });
        eventually("the first call to reach the core", || {
            host.entered.load(Ordering::SeqCst) == 1
        })
        .await;
        // the call waits on its own thread, not on the runtime's blocking pool
        tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(|| ()))
            .await
            .expect("the blocking pool is free while a decision call waits")
            .unwrap();
        // the call in flight holds the only slot: another one is refused at once
        let (status, body) = post(&base, ADMIN, "/api/decide", decide_body(json!({}))).await;
        assert_eq!(status, 503, "{body}");
        // and the blocking pool is full
        let (filler_release, filler_wait) = std::sync::mpsc::channel::<()>();
        let filler = tokio::task::spawn_blocking(move || filler_wait.recv());
        let bound = Duration::from_secs(5);
        let (status, body) = tokio::time::timeout(bound, get(&base, ADMIN, "/api/status"))
            .await
            .expect("the status route answers while the blocking pool is full");
        assert_eq!(status, 200, "{body}");
        for path in ["/", "/app.js"] {
            let response =
                tokio::time::timeout(bound, client().get(format!("{base}{path}")).send())
                    .await
                    .expect("a UI file loads while the blocking pool is full")
                    .unwrap();
            assert_eq!(response.status(), 200, "{path}");
        }
        // the first call's reply is a timeout at the server's deadline
        let (status, body) = tokio::time::timeout(Duration::from_secs(10), first)
            .await
            .expect("the first call is answered at the server's deadline")
            .unwrap();
        assert_eq!(status, 504, "{body}");
        filler_release.send(()).unwrap();
        let _ = filler.await;
        host.set_hold(false);
        eventually("the slot to be released", || {
            state.decide_slots.available_permits() == 1
        })
        .await;
        let (status, body) = post(&base, ADMIN, "/api/decide", decide_body(json!({}))).await;
        assert_eq!(status, 200, "{body}");
        server.stop().await;
    });
}

#[tokio::test]
async fn decide_refuses_foreign_endpoints_for_non_admins_and_headers_with_the_server_key() {
    let root = Root::new("decide-policy");
    let host = RecordingHost::new();
    let mut state = state_with_keys(
        &root,
        host.clone(),
        ServerLimits::default(),
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
        ],
    );
    state.settings.provider_api_keys =
        HashMap::from([("openai".to_string(), "server-side-secret-key".to_string())]);
    let server = Served::start(Arc::new(state));
    let base = &server.base;

    // an auditor sends no work to models
    let (status, body) = post(base, "auditor-key-a", "/api/decide", decide_body(json!({}))).await;
    assert_eq!(status, 403, "{body}");

    // a developer's own key goes only to the provider's endpoint or one the operator listed
    for url in ["http://10.0.0.5:8080/admin?x=", "http://127.0.0.1:9/v1"] {
        let (status, body) = post(
            base,
            "developer-key-a",
            "/api/decide",
            decide_body(json!({"base_url": url})),
        )
        .await;
        assert_eq!(status, 400, "{url}: {body}");
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("ISH_ALLOWED_BASE_URLS"));
        assert_eq!(body["code"], "invalid_request", "{body}");
        assert_eq!(body["details"]["kind"], "base_url", "{body}");
    }
    assert_eq!(host.calls(), 0);

    // a blank base_url is absent
    let (status, body) = post(
        base,
        "developer-key-a",
        "/api/decide",
        decide_body(json!({"base_url": "  "})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(host.last_request().get("base_url").is_none());

    // headers are refused on a request that carries the server's key, accepted with one's own
    let mut server_key = decide_body(json!({"extra_headers": {"Host": "attacker.example"}}));
    server_key.as_object_mut().unwrap().remove("api_key");
    let calls = host.calls();
    let (status, body) = post(base, ADMIN, "/api/decide", server_key).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("extra_headers"));
    assert_eq!(body["code"], "invalid_request", "{body}");
    assert_eq!(body["details"]["kind"], "extra_headers", "{body}");
    assert!(!body.to_string().contains("server-side-secret-key"));
    assert_eq!(host.calls(), calls);
    let (status, body) = post(
        base,
        ADMIN,
        "/api/decide",
        decide_body(json!({"extra_headers": {"x-trace": "1"}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    // the server's key is not a developer's to use, and a mistyped field names itself
    let mut no_key = decide_body(json!({}));
    no_key.as_object_mut().unwrap().remove("api_key");
    let (status, body) = post(base, "developer-key-a", "/api/decide", no_key).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "auth_required", "{body}");
    assert_eq!(body["details"]["kind"], "server_key_not_allowed", "{body}");
    for field in [json!({"model": 7}), json!({"retry_attempts": "many"})] {
        let (status, body) = post(base, "developer-key-a", "/api/decide", decide_body(field)).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["code"], "invalid_request", "{body}");
        assert_eq!(body["details"]["kind"], "field", "{body}");
    }

    // a provider's error text comes back cut short
    *host.reply.lock().unwrap() =
        json!({"ok": false, "error": format!("Decisions API error (500): {}", "x".repeat(20_000))});
    let (status, body) = post(
        base,
        "developer-key-a",
        "/api/decide",
        decide_body(json!({})),
    )
    .await;
    assert_eq!(status, 422);
    let error = body["error"].as_str().unwrap();
    assert!(
        error.chars().count() <= MAX_REFLECTED_ERROR_CHARS + 20,
        "{} characters",
        error.chars().count()
    );
    assert!(error.ends_with("(truncated)"));
    server.stop().await;
}

#[tokio::test]
async fn connections_over_the_cap_are_refused_and_slow_heads_and_bodies_time_out() {
    let root = Root::new("connections");
    let limits = ServerLimits {
        max_connections: 2,
        head_timeout: Duration::from_millis(300),
        body_timeout: Duration::from_millis(300),
        ..ServerLimits::default()
    };
    let state = Arc::new(state_with_keys(&root, RecordingHost::new(), limits, &[]));
    let server = Served::start(state);

    // two idle connections hold both slots: a third is answered 503
    let first = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let second = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let mut third = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(5), third.read_to_string(&mut reply))
        .await
        .expect("the refusal arrives")
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");

    // an idle connection is closed after the head timeout, which frees its slot
    for mut idle in [first, second] {
        let mut byte = [0_u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), idle.read(&mut byte))
            .await
            .expect("the server closes an idle connection");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }
    let client = client();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = client
            .get(format!("{}/", server.base))
            .send()
            .await
            .map(|response| response.status().as_u16())
            .ok();
        if status == Some(200) {
            break;
        }
        assert!(Instant::now() < deadline, "no slot was freed: {status:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // a body that stops arriving is answered 408
    let mut slow = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    slow.write_all(
        format!(
            "POST /api/policy/test-mask HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ADMIN}\r\n\
             Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut reply = vec![0_u8; 1024];
    let read = tokio::time::timeout(Duration::from_secs(5), slow.read(&mut reply))
        .await
        .expect("the server answers a stalled body")
        .unwrap();
    let reply = String::from_utf8_lossy(&reply[..read]);
    assert!(reply.starts_with("HTTP/1.1 408"), "{reply}");
    server.stop().await;
}

#[tokio::test]
async fn one_tenant_cannot_hold_every_decide_slot() {
    let root = Root::new("decide-tenant");
    let host = RecordingHost::new();
    let _release = ReleaseOnDrop(host.clone());
    let limits = ServerLimits {
        max_decide_calls: 4,
        max_tenant_decide_calls: 2,
        ..ServerLimits::default()
    };
    let state = Arc::new(state_with_keys(
        &root,
        host.clone(),
        limits,
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("developer-key-b", "b", UserRole::Developer),
        ],
    ));
    let server = Served::start(state.clone());
    let base = server.base.clone();
    host.set_hold(true);
    let decide = |key: &'static str| {
        let base = base.clone();
        tokio::spawn(async move { post(&base, key, "/api/decide", decide_body(json!({}))).await })
    };
    let held = [decide("developer-key-a"), decide("developer-key-a")];
    eventually("tenant a's calls to reach the core", || host.calls() == 2).await;
    let (status, body) = decide("developer-key-a").await.unwrap();
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["max_in_flight"], 2);
    // another tenant is still served
    let other = decide("developer-key-b");
    eventually("tenant b's call to reach the core", || host.calls() == 3).await;
    host.set_hold(false);
    for call in held.into_iter().chain([other]) {
        let (status, body) = call.await.unwrap();
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = decide("developer-key-a").await.unwrap();
    assert_eq!(status, 200, "{body}");
    server.stop().await;
}

#[tokio::test]
async fn decide_refuses_a_timing_or_retry_field_of_the_wrong_type() {
    let root = Root::new("decide-types");
    let host = RecordingHost::new();
    let state = Arc::new(state_with_keys(
        &root,
        host.clone(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state);
    // the model layer would run these with its own defaults (3 retries), over the server's bounds
    for (name, value) in [
        ("retry_attempts", json!("many")),
        ("retry_attempts", json!(-1)),
        ("retry_attempts", json!(1.5)),
        ("timeout", json!("long")),
        ("retry_backoff_max", json!([1])),
    ] {
        let mut extra = serde_json::Map::new();
        extra.insert(name.to_string(), value.clone());
        let (status, body) = post(
            &server.base,
            ADMIN,
            "/api/decide",
            decide_body(Value::Object(extra)),
        )
        .await;
        assert_eq!(status, 400, "{name}={value}: {body}");
        assert!(body["error"].as_str().unwrap().contains(name), "{body}");
    }
    assert_eq!(host.calls(), 0);
    server.stop().await;
}

fn audit_events(state: &AppState, event_type: &str) -> i64 {
    get_db_conn(state)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM audit_merkle_chain WHERE event_type=?1",
            [event_type],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn a_decide_call_whose_client_left_ends_its_request_and_keeps_its_slot_until_the_core_returns(
) {
    let root = Root::new("decide-left");
    let host = RecordingHost::new();
    host.set_hold(true);
    let _release = ReleaseOnDrop(host.clone());
    let limits = ServerLimits {
        max_decide_calls: 1,
        ..ServerLimits::default()
    };
    let state = Arc::new(state_with_keys(&root, host.clone(), limits, &[]));
    let server = Served::start(state.clone());
    let idle = Arc::strong_count(&state);
    let body = decide_body(json!({})).to_string();
    let mut raw = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    raw.write_all(
        format!(
            "POST /api/decide HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ADMIN}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    eventually("the call to reach the core", || {
        host.entered.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(Arc::strong_count(&state) > idle);
    // the client leaves: the request ends with its connection, long before the 200 s deadline
    drop(raw);
    eventually("the abandoned request to end", || {
        Arc::strong_count(&state) == idle
    })
    .await;
    assert_eq!(state.decide_slots.available_permits(), 0);
    // the core call is still running and still holds the only slot: no second call starts, and
    // the refused request is not recorded as sent
    let (status, body) = post(&server.base, ADMIN, "/api/decide", decide_body(json!({}))).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(host.entered.load(Ordering::SeqCst), 1);
    assert_eq!(audit_events(&state, "DECISION_REQUESTED"), 1);
    let (status, body) = get(&server.base, ADMIN, "/api/status").await;
    assert_eq!(status, 200, "{body}");
    host.set_hold(false);
    eventually("the slot to be released", || {
        state.decide_slots.available_permits() == 1
    })
    .await;
    let (status, body) = post(&server.base, ADMIN, "/api/decide", decide_body(json!({}))).await;
    assert_eq!(status, 200, "{body}");
    server.stop().await;
}

/// A model endpoint on a local port that answers every request with `status` and `body`.
struct StubModel {
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl StubModel {
    async fn start(status: u16, body: String) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    // the head, then as many body bytes as it declares
                    let needed = loop {
                        let Ok(count) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..count]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length:"))
                                .and_then(|value| value.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            break end + 4 + length;
                        }
                    };
                    while request.len() < needed {
                        match socket.read(&mut chunk).await {
                            Ok(count) if count > 0 => request.extend_from_slice(&chunk[..count]),
                            _ => return,
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 {status} Stub\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { base, task }
    }
}

impl Drop for StubModel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn chat_refuses_headers_with_the_server_key_and_cuts_a_providers_error_text() {
    let root = Root::new("chat-policy");
    let mut state = state_with_keys(&root, RecordingHost::new(), ServerLimits::default(), &[]);
    state.settings.provider_api_keys =
        HashMap::from([("openai".to_string(), "server-side-secret-key".to_string())]);
    let server = Served::start(Arc::new(state));
    let base = &server.base;

    // headers are refused on a request that would carry the server's key (the skill does not
    // exist, so this request ends before any model call whatever the server decides)
    let (status, body) = post(
        base,
        ADMIN,
        "/api/chat",
        json!({"message": "hi", "provider": "openai", "skill_id": "no-such-skill",
               "extra_headers": {"Host": "attacker.example"}}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("extra_headers"));
    assert!(!body.to_string().contains("server-side-secret-key"));

    // a header the model's request cannot take is the caller's mistake, with the caller's own key too
    let (status, body) = post(
        base,
        ADMIN,
        "/api/chat",
        json!({"message": "hi", "provider": "openai", "api_key": "caller-own-key",
               "extra_headers": {"Authorization": "Bearer another"}}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("ModelConfigurationError: "),
        "{body}"
    );

    // a provider's error text comes back cut short
    let upstream = json!({"error": {"message": "x".repeat(20_000)}}).to_string();
    let model = StubModel::start(400, upstream).await;
    let (status, body) = post(
        base,
        ADMIN,
        "/api/chat",
        json!({"message": "hi", "provider": "openai", "api_key": "caller-own-key",
               "base_url": model.base, "max_turns": 1}),
    )
    .await;
    assert_eq!(status, 502, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.chars().count() <= MAX_REFLECTED_ERROR_CHARS + 20,
        "{} characters",
        error.chars().count()
    );
    assert!(error.ends_with("(truncated)"), "{error}");
    server.stop().await;
}

#[test]
fn a_blank_base_url_of_a_chat_request_is_absent() {
    for blank in [json!(""), json!("   "), Value::Null] {
        let request = json!({"message": "hi", "base_url": blank});
        assert_eq!(request_base_url(&request), None);
        let config = chat_model_config(&request, "openai_chat", "m", "k");
        assert!(config["base_url"].is_null(), "{config}");
    }
    let request = json!({"base_url": "https://models.example/v1", "temperature": 0.5});
    let config = chat_model_config(&request, "openai_chat", "m", "k");
    assert_eq!(config["base_url"], "https://models.example/v1");
    assert_eq!(config["temperature"], 0.5);
    assert!(chat_model_config(&json!({}), "openai_chat", "m", "k")
        .get("temperature")
        .is_none());
}

/// An acceptor that always fails, counting its calls.
struct FailingAcceptor(AtomicUsize);

impl Acceptor for FailingAcceptor {
    async fn accept_stream(&self) -> std::io::Result<tokio::net::TcpStream> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("too many open files"))
    }
}

#[tokio::test]
async fn a_failing_accept_is_retried_after_a_pause() {
    let acceptor = FailingAcceptor(AtomicUsize::new(0));
    let _ = tokio::time::timeout(Duration::from_millis(350), next_connection(&acceptor)).await;
    let calls = acceptor.0.load(Ordering::SeqCst);
    assert!((1..=5).contains(&calls), "{calls} accept calls in 350 ms");
}

fn otlp(trace: &str, span: &str, name: &str, start: u64, end: u64) -> Value {
    json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
        "traceId": trace, "spanId": span, "name": name,
        "startTimeUnixNano": start.to_string(), "endTimeUnixNano": end.to_string(),
        "attributes": [{"key": "ish.score.quality", "value": {"doubleValue": 0.5}}]
    }]}]}]})
}

#[tokio::test]
async fn otlp_ingest_needs_a_writing_role_and_stays_inside_the_tenants_own_traces() {
    let root = Root::new("otlp");
    let limits = ServerLimits {
        otlp_rate_limit: 3,
        ..ServerLimits::default()
    };
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        limits,
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("developer-key-b", "b", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
        ],
    ));
    let server = Served::start(state.clone());
    let base = &server.base;
    let path = "/api/otel/v1/traces";
    let second = 1_000_000_000_u64;

    let (status, body) = post(base, "auditor-key-a", path, otlp("t1", "s1", "x", 0, 1)).await;
    assert_eq!(status, 403, "{body}");

    let (status, body) = post(
        base,
        "developer-key-a",
        path,
        otlp("t1", "s1", "original", 10 * second, 20 * second),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], 1);

    // another tenant cannot write into that trace
    let (status, body) = post(
        base,
        "developer-key-b",
        path,
        otlp("t1", "s1", "overwritten", second, 99 * second),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(
        (
            body["spans_ingested"].clone(),
            body["spans_rejected"].clone()
        ),
        (json!(0), json!(1))
    );
    // a span id names a span within its trace only: in a trace of its own the other tenant may
    // use it, and is told nothing of the first one
    let (_, body) = post(
        base,
        "developer-key-b",
        path,
        otlp("t2", "s1", "its own", second, 2 * second),
    )
    .await;
    assert_eq!(body["spans_ingested"], 1, "{body}");

    let conn = get_db_conn(&state).unwrap();
    // a refused span leaves nothing behind
    let traces: i64 = conn
        .query_row("SELECT COUNT(*) FROM traces", [], |row| row.get(0))
        .unwrap();
    assert_eq!(traces, 2);
    let (name, trace): (String, String) = conn
        .query_row(
            "SELECT name, trace_id FROM spans WHERE span_id='s1' AND trace_id='t1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((name.as_str(), trace.as_str()), ("original", "t1"));
    let (start, end): (f64, f64) = conn
        .query_row(
            "SELECT start_time, end_time FROM traces WHERE trace_id='t1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((start, end), (10.0, 20.0));
    let scores: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM studio_scores WHERE trace_id='t1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scores, 1);

    // tenant b has used its 3 requests this minute; tenant a has one left
    let (status, _) = post(base, "developer-key-b", path, otlp("t3", "s3", "x", 0, 1)).await;
    assert_eq!(status, 202);
    let (status, body) = post(base, "developer-key-b", path, otlp("t3", "s4", "x", 0, 1)).await;
    assert_eq!(status, 429, "{body}");
    let (status, _) = post(base, "developer-key-a", path, otlp("t1", "s5", "x", 0, 1)).await;
    assert_eq!(status, 202);
    server.stop().await;
}

#[tokio::test]
async fn an_ingest_request_is_stored_whole_or_not_at_all() {
    let root = Root::new("otlp-atomic");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[("developer-key-a", "a", UserRole::Developer)],
    ));
    let server = Served::start(state.clone());
    let path = "/api/otel/v1/traces";
    let (status, _) = post(
        &server.base,
        "developer-key-a",
        path,
        otlp("t0", "s0", "x", 0, 1),
    )
    .await;
    assert_eq!(status, 202);
    // the database refuses a span named 'refused'
    let conn = get_db_conn(&state).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER refuse_span BEFORE INSERT ON spans WHEN NEW.name='refused'
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    let mut request = otlp("t1", "s1", "stored-first", 0, 1);
    let spans = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array_mut()
        .unwrap();
    spans.push(spans[0].clone());
    spans[1]["spanId"] = json!("s2");
    spans[1]["name"] = json!("refused");
    let (status, body) = post(&server.base, "developer-key-a", path, request).await;
    assert_eq!(status, 500, "{body}");
    // the span before it, its trace and its score went with it
    for table in ["traces", "spans", "studio_scores"] {
        let rows: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1, "{table}");
    }
    server.stop().await;
}

#[tokio::test]
async fn otlp_ingest_waits_for_the_database_off_the_async_worker() {
    let root = Root::new("otlp-worker");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[("developer-key-a", "a", UserRole::Developer)],
    ));
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let path = "/api/otel/v1/traces";
    let (status, body) = post(&base, "developer-key-a", path, otlp("t1", "s1", "x", 0, 1)).await;
    assert_eq!(status, 202, "{body}");
    // another writer holds the database: the next ingest has to wait for it
    let writer = get_db_conn(&state).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let ingest = tokio::spawn({
        let base = base.clone();
        async move { post(&base, "developer-key-a", path, otlp("t1", "s2", "x", 1, 2)).await }
    });
    eventually("the ingest to be admitted", || {
        state
            .route_limiter
            .read()
            .requests
            .get("otlp:a")
            .map_or(0, Vec::len)
            == 2
    })
    .await;
    // this runtime has one thread: it still answers while the ingest waits
    let response = client().get(format!("{base}/")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    writer.execute_batch("COMMIT").unwrap();
    let (status, body) = ingest.await.unwrap();
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], 1);
    server.stop().await;
}

/// An OTLP request of `spans`: (trace id, span id, parent id).
fn otlp_spans(spans: &[(String, String, Option<String>)]) -> Value {
    let spans: Vec<Value> = spans
        .iter()
        .map(|(trace, span, parent)| {
            json!({"traceId": trace, "spanId": span, "parentSpanId": parent, "name": "n",
                   "startTimeUnixNano": "0", "endTimeUnixNano": "1"})
        })
        .collect();
    json!({"resourceSpans": [{"scopeSpans": [{"spans": spans}]}]})
}

const INGEST: &str = "/api/otel/v1/traces";

/// A state for the trace tests: developers and auditors of tenants a and b.
fn trace_state(root: &Root, limits: ServerLimits) -> Arc<AppState> {
    Arc::new(state_with_keys(
        root,
        RecordingHost::new(),
        limits,
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("developer-key-b", "b", UserRole::Developer),
            ("developer-key-c", "c", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
            ("auditor-key-b", "b", UserRole::Auditor),
            ("auditor-key-c", "c", UserRole::Auditor),
        ],
    ))
}

/// Limits for a test that sends large ingest requests: on a slow machine they are not to run
/// into the write budget, which has its own test.
fn roomy_ingest() -> ServerLimits {
    ServerLimits {
        ingest_budget: Duration::from_secs(120),
        ingest_mask_budget: Duration::from_secs(120),
        otlp_rate_limit: 100_000,
        trace_read_rate_limit: 100_000,
        ..ServerLimits::default()
    }
}

fn count(state: &AppState, sql: &str) -> i64 {
    get_db_conn(state)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn an_ingest_request_is_bounded_in_spans_and_a_span_in_size() {
    let root = Root::new("ingest-size");
    let state = trace_state(&root, roomy_ingest());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let developer = "developer-key-a";

    // one span more than a request may carry: refused whole, before anything is stored
    let spans: Vec<_> = (0..=MAX_INGEST_SPANS)
        .map(|n| ("t0".to_string(), format!("s{n}"), None))
        .collect();
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 413, "{body}");
    assert_eq!(body["max_spans"], MAX_INGEST_SPANS);
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&spans[1..])).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], MAX_INGEST_SPANS);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM spans"),
        MAX_INGEST_SPANS as i64
    );

    // a span's texts, attributes, name and scores are cut to their limits
    let mut attributes = vec![
        json!({"key": "gen_ai.prompt", "value": {"stringValue": "p".repeat(100_000)}}),
        json!({"key": "gen_ai.completion", "value": {"stringValue": "ö".repeat(50_000)}}),
        json!({"key": "ish.estimated_cost_usd", "value": {"doubleValue": 0.25}}),
    ];
    for n in 0..20 {
        let key = format!("ish.score.{n}{}", "k".repeat(1_000));
        attributes.push(json!({"key": key, "value": {"doubleValue": 0.5}}));
    }
    let big = json!({"resourceSpans": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "a".repeat(5_000)}}]},
        "scopeSpans": [{"spans": [{
            "traceId": "t1", "spanId": "big", "name": "n".repeat(5_000),
            "startTimeUnixNano": "0", "endTimeUnixNano": "1", "attributes": attributes,
        }]}],
    }]});
    let (status, body) = post(&base, developer, INGEST, big).await;
    assert_eq!(status, 202, "{body}");
    let conn = get_db_conn(&state).unwrap();
    let (input, output, summary, name): (String, String, String, String) = conn
        .query_row(
            "SELECT input, output, output_json, name FROM spans WHERE span_id='big'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(input.len(), MAX_SPAN_TEXT_BYTES);
    // cut at a character boundary: "ö" is two bytes
    assert_eq!(output.len(), MAX_SPAN_TEXT_BYTES);
    assert!(output.chars().all(|c| c == 'ö'));
    assert_eq!(name.len(), MAX_SPAN_NAME_BYTES);
    assert!(
        summary.len() <= MAX_SPAN_ATTRIBUTES_BYTES,
        "{}",
        summary.len()
    );
    let summary: Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(summary["attributes_truncated"], true);
    assert_eq!(summary["cost_usd"], 0.25);
    let agent: String = conn
        .query_row(
            "SELECT agent_name FROM traces WHERE trace_id='t1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(agent.len(), MAX_SPAN_NAME_BYTES);
    let (scores, longest): (usize, usize) = conn
        .query_row(
            "SELECT COUNT(*), MAX(LENGTH(name)) FROM studio_scores WHERE trace_id='t1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((scores, longest), (MAX_SPAN_SCORES, MAX_SPAN_NAME_BYTES));

    // an id over its limit rejects the span
    let long = "i".repeat(MAX_SPAN_ID_BYTES + 1);
    let spans = [
        (long.clone(), "x1".to_string(), None),
        ("t2".to_string(), long.clone(), None),
        ("t2".to_string(), "x2".to_string(), Some(long)),
        ("t2".to_string(), "x3".to_string(), None),
    ];
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], 1, "{body}");
    assert_eq!(body["spans_rejected"], 3, "{body}");
    server.stop().await;
}

#[tokio::test]
async fn a_trace_is_bounded_in_spans_in_scores_and_in_depth() {
    let root = Root::new("ingest-trace");
    let state = trace_state(&root, roomy_ingest());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let developer = "developer-key-a";

    // depth: a chain sent root first is stored to the limit
    let chain: Vec<_> = (1..=MAX_SPAN_DEPTH + 2)
        .map(|n| {
            let parent = (n > 1).then(|| format!("d{}", n - 1));
            ("deep".to_string(), format!("d{n}"), parent)
        })
        .collect();
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&chain)).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], MAX_SPAN_DEPTH, "{body}");
    assert_eq!(body["spans_rejected"], 2, "{body}");
    // ...also across requests, and a span that names itself as parent is rejected
    let last = format!("d{MAX_SPAN_DEPTH}");
    let spans = [
        ("deep".to_string(), "below".to_string(), Some(last)),
        (
            "deep".to_string(),
            "ring".to_string(),
            Some("ring".to_string()),
        ),
        (
            "deep".to_string(),
            "beside".to_string(),
            Some("d1".to_string()),
        ),
    ];
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], 1, "{body}");
    assert_eq!(body["spans_rejected"], 2, "{body}");
    // two spans that name each other as parent are in no tree; the search for the depth of a
    // span below them ends
    let ring = [
        ("deep".to_string(), "r1".to_string(), Some("r2".to_string())),
        ("deep".to_string(), "r2".to_string(), Some("r1".to_string())),
    ];
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&ring)).await;
    assert_eq!(status, 202, "{body}");
    let below = [("deep".to_string(), "r3".to_string(), Some("r1".to_string()))];
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&below)).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_rejected"], 1, "{body}");

    // spans: a trace takes them to its limit; a span it already has is still replaced
    let mut sent = 0;
    let mut stored = 0;
    while stored < MAX_TRACE_SPANS as u64 {
        let spans: Vec<_> = (0..MAX_INGEST_SPANS)
            .map(|n| ("wide".to_string(), format!("w{}", sent + n), None))
            .collect();
        sent += MAX_INGEST_SPANS;
        let (status, body) = post(&base, developer, INGEST, otlp_spans(&spans)).await;
        assert_eq!(status, 202, "{body}");
        stored += body["spans_ingested"].as_u64().unwrap();
        assert_eq!(
            body["spans_rejected"].as_u64().unwrap(),
            (sent as u64) - stored,
            "{body}"
        );
    }
    assert_eq!(stored, MAX_TRACE_SPANS as u64);
    assert!(sent > MAX_TRACE_SPANS);
    let spans = [
        ("wide".to_string(), "w0".to_string(), None),
        ("wide".to_string(), "one-more".to_string(), None),
    ];
    let (status, body) = post(&base, developer, INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["spans_ingested"], 1, "{body}");
    assert_eq!(body["spans_rejected"], 1, "{body}");
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM spans WHERE trace_id='wide'"),
        MAX_TRACE_SPANS as i64
    );

    // scores: a trace keeps them to its limit
    let scored: Vec<Value> = (0..MAX_TRACE_SCORES / MAX_SPAN_SCORES + 5)
        .map(|n| {
            let attributes: Vec<Value> = (0..MAX_SPAN_SCORES)
                .map(|k| json!({"key": format!("ish.score.{k}"), "value": {"doubleValue": 1.0}}))
                .collect();
            json!({"traceId": "scored", "spanId": format!("c{n}"), "name": "n",
                   "startTimeUnixNano": "0", "endTimeUnixNano": "1", "attributes": attributes})
        })
        .collect();
    let body = json!({"resourceSpans": [{"scopeSpans": [{"spans": scored}]}]});
    let (status, body) = post(&base, developer, INGEST, body).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(
        count(
            &state,
            "SELECT COUNT(*) FROM studio_scores WHERE trace_id='scored'"
        ),
        MAX_TRACE_SCORES as i64
    );
    server.stop().await;
}

#[tokio::test]
async fn an_ingest_request_that_holds_the_database_too_long_is_rolled_back() {
    let root = Root::new("ingest-budget");
    let limits = ServerLimits {
        ingest_budget: Duration::ZERO,
        ..ServerLimits::default()
    };
    let state = trace_state(&root, limits);
    let server = Served::start(state.clone());
    let spans = [
        ("t1".to_string(), "s1".to_string(), None),
        ("t1".to_string(), "s2".to_string(), None),
    ];
    let (status, body) = post(&server.base, "developer-key-a", INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 503, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("nothing was stored"));
    assert_eq!(count(&state, "SELECT COUNT(*) FROM traces"), 0);
    assert_eq!(count(&state, "SELECT COUNT(*) FROM spans"), 0);
    server.stop().await;
}

#[tokio::test]
async fn ingest_requests_in_flight_are_bounded_for_a_tenant_and_for_the_server() {
    let root = Root::new("ingest-flight");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    // create the tables, then hold the database so that every ingest waits
    let first = [("t0".to_string(), "s0".to_string(), None)];
    let (status, body) = post(&base, "developer-key-a", INGEST, otlp_spans(&first)).await;
    assert_eq!(status, 202, "{body}");
    let holder = get_db_conn(&state).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let ingest = |key: &'static str, span: &'static str| {
        let base = base.clone();
        let spans = [(format!("t-{key}"), span.to_string(), None)];
        tokio::spawn(async move { post(&base, key, INGEST, otlp_spans(&spans)).await })
    };
    let in_flight = |key: &str| state.in_flight.counts.lock().get(key).copied().unwrap_or(0);

    let waiting_a = [
        ingest("developer-key-a", "a1"),
        ingest("developer-key-a", "a2"),
    ];
    eventually("tenant a's requests to be counted", || {
        in_flight("ingest:a") == 2
    })
    .await;
    let (status, body) = ingest("developer-key-a", "a3").await.unwrap();
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["max_in_flight"], MAX_TENANT_INGEST_REQUESTS);

    let waiting_b = [
        ingest("developer-key-b", "b1"),
        ingest("developer-key-b", "b2"),
    ];
    eventually("every place to be taken", || in_flight("ingest") == 4).await;
    let (status, body) = ingest("developer-key-c", "c1").await.unwrap();
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["max_in_flight"], MAX_INGEST_REQUESTS);

    holder.execute_batch("COMMIT").unwrap();
    for request in waiting_a.into_iter().chain(waiting_b) {
        let (status, body) = request.await.unwrap();
        assert_eq!(status, 202, "{body}");
    }
    // the places are free again
    eventually("the places to be given back", || {
        state.in_flight.counts.lock().is_empty()
    })
    .await;
    let (status, body) = ingest("developer-key-c", "c2").await.unwrap();
    assert_eq!(status, 202, "{body}");
    server.stop().await;
}

/// Walk `depth` levels down the first children of `node`.
fn descend(mut node: &Value, depth: usize) -> &Value {
    for _ in 0..depth {
        node = &node["children"][0];
    }
    node
}

#[test]
fn a_span_tree_is_built_without_recursion_and_cut_at_the_depth_limit() {
    let span = |id: String, parent: Option<String>| json!({"span_id": id, "parent_id": parent});
    // a chain far deeper than any stack would take, a ring, and a span without its parent
    let mut spans: Vec<Value> = (0..50_000)
        .map(|n| span(format!("s{n}"), (n > 0).then(|| format!("s{}", n - 1))))
        .collect();
    spans.push(span("ring-1".into(), Some("ring-2".into())));
    spans.push(span("ring-2".into(), Some("ring-1".into())));
    spans.push(span("orphan".into(), Some("gone".into())));
    let built = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || span_tree(&spans))
        .unwrap()
        .join()
        .expect("the tree is built on a small stack");
    assert_eq!(built.len(), 1);
    let last = descend(&built[0], MAX_SPAN_DEPTH - 1);
    assert_eq!(last["span_id"], format!("s{}", MAX_SPAN_DEPTH - 1));
    assert_eq!(last["children"], json!([]));
    assert_eq!(last["children_truncated"], true);
    let above = descend(&built[0], MAX_SPAN_DEPTH - 2);
    assert!(above.get("children_truncated").is_none());

    // a wide trace: every child once, in the order given
    let mut spans = vec![span("root".into(), None)];
    spans.extend((0..20_000).map(|n| span(format!("c{n}"), Some("root".into()))));
    spans.push(span("root-2".into(), None));
    let built = span_tree(&spans);
    assert_eq!(built.len(), 2);
    let children = built[0]["children"].as_array().unwrap();
    assert_eq!(children.len(), 20_000);
    assert_eq!(children[0]["span_id"], "c0");
    assert_eq!(children[19_999]["span_id"], "c19999");
    assert!(built[0].get("children_truncated").is_none());
    assert_eq!(built[1]["children"], json!([]));
}

#[tokio::test]
async fn a_trace_stored_deeper_than_the_limit_is_read_as_a_cut_tree() {
    let root = Root::new("trace-deep");
    let state = trace_state(&root, roomy_ingest());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let first = [("deep".to_string(), "s00000".to_string(), None)];
    let (status, body) = post(&base, "developer-key-a", INGEST, otlp_spans(&first)).await;
    assert_eq!(status, 202, "{body}");
    // a chain as an earlier version stored it: 20,000 spans, each the child of the one before
    let mut conn = get_db_conn(&state).unwrap();
    let tx = conn.transaction().unwrap();
    for n in 1..20_000 {
        tx.execute(
            "INSERT INTO spans(span_id,trace_id,parent_id,name) VALUES(?1,'deep',?2,'n')",
            params![format!("s{n:05}"), format!("s{:05}", n - 1)],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let (status, body) = get(&base, "auditor-key-a", "/api/traces/deep").await;
    assert_eq!(status, 200, "{body}");
    let trace = &body["trace"];
    // read to the limit of a trace's spans, and its tree to the limit of its depth
    assert_eq!(trace["spans"].as_array().unwrap().len(), MAX_TRACE_SPANS);
    assert_eq!(trace["spans_truncated"], true);
    let last = descend(&trace["span_tree"][0], MAX_SPAN_DEPTH - 1);
    assert_eq!(last["span_id"], format!("s{:05}", MAX_SPAN_DEPTH - 1));
    assert_eq!(last["children_truncated"], true);
    // the server is still there
    assert_eq!(get(&base, ADMIN, "/api/status").await.0, 200);
    server.stop().await;
}

#[tokio::test]
async fn a_trace_read_is_bounded_in_bytes_and_a_list_carries_previews() {
    let root = Root::new("trace-bytes");
    let limits = ServerLimits {
        max_trace_read_bytes: 10_000,
        ..ServerLimits::default()
    };
    let state = trace_state(&root, limits);
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let spans: Vec<Value> = (0..5)
        .map(|n| {
            json!({"traceId": "t1", "spanId": format!("s{n}"), "name": "n",
            "startTimeUnixNano": "0", "endTimeUnixNano": (n + 1).to_string(),
            "attributes": [
                {"key": "gen_ai.prompt", "value": {"stringValue": "p".repeat(3_000)}},
                {"key": "gen_ai.completion", "value": {"stringValue": "c".repeat(3_000)}},
                {"key": "ish.estimated_cost_usd", "value": {"doubleValue": 0.25}},
            ]})
        })
        .collect();
    let body = json!({"resourceSpans": [{"scopeSpans": [{"spans": spans}]}]});
    let (status, body) = post(&base, "developer-key-a", INGEST, body).await;
    assert_eq!(status, 202, "{body}");
    let conn = get_db_conn(&state).unwrap();
    // a run of the server's own has a checkpoint under the trace's id, and the trace has more
    // scores than one answer carries
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS runner_checkpoints (run_id TEXT PRIMARY KEY, revision INTEGER,
             sequence INTEGER, status TEXT, state_json TEXT, state_sha256 TEXT, updated_at REAL);
         INSERT INTO runner_checkpoints VALUES('t1', 1, 1, 'done', '{\"secret\":1}', 'x', 0.0);",
    )
    .unwrap();
    for n in 0..1_005 {
        conn.execute(
            "INSERT INTO studio_scores(score_id,trace_id,name,value,comment,created_at) VALUES(?1,'t1','q',1.0,'',?2)",
            params![format!("score-{n}"), n as f64],
        )
        .unwrap();
    }

    // the list: a cut prompt and preview, the cost from its own column, and 500 agent names
    conn.execute("UPDATE spans SET output_json='not json'", [])
        .unwrap();
    for n in 0..MAX_LISTED_AGENTS + 5 {
        conn.execute(
            "INSERT INTO traces(trace_id,agent_name,start_time,tenant) VALUES(?1,?2,-1.0,'a')",
            params![format!("other-{n}"), format!("agent-{n}")],
        )
        .unwrap();
    }
    for key in [ADMIN, "auditor-key-a"] {
        let (status, body) = get(&base, key, "/api/traces").await;
        assert_eq!(status, 200, "{body}");
        let listed = &body["traces"][0];
        assert_eq!(
            listed["input_prompt"].as_str().unwrap().len(),
            TRACE_LIST_PROMPT_CHARS
        );
        assert_eq!(
            listed["root_output_preview"].as_str().unwrap().len(),
            TRACE_PREVIEW_CHARS
        );
        assert_eq!(listed["estimated_cost_usd"], 1.25, "{listed}");
        assert_eq!(listed["span_count"], 5);
        assert_eq!(body["agents"].as_array().unwrap().len(), MAX_LISTED_AGENTS);
    }

    // the trace: spans to the byte limit, the prompt whole, at most 1,000 scores
    let (status, body) = get(&base, "auditor-key-a", "/api/traces/t1").await;
    assert_eq!(status, 200, "{body}");
    let trace = &body["trace"];
    assert_eq!(trace["input_prompt"].as_str().unwrap().len(), 3_000);
    assert_eq!(trace["spans_truncated"], true);
    assert_eq!(trace["spans"].as_array().unwrap().len(), 1, "{trace}");
    assert_eq!(trace["scores"].as_array().unwrap().len(), 1_000);
    // the server's checkpoint is the administrator's to read, not the tenant's auditor's
    assert_eq!(trace["checkpoint"], Value::Null);
    let (_, body) = get(&base, ADMIN, "/api/traces/t1").await;
    assert_eq!(body["trace"]["checkpoint"]["status"], "done", "{body}");
    let (status, body) = get(&base, "auditor-key-a", "/api/traces/t1/scores").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["scores"].as_array().unwrap().len(), 1_000);
    server.stop().await;
}

#[tokio::test]
async fn a_tenants_read_has_a_deadline_and_the_administrators_has_none() {
    let root = Root::new("read-deadline");
    let limits = ServerLimits {
        read_deadline: Duration::ZERO,
        ..roomy_ingest()
    };
    let state = trace_state(&root, limits);
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let spans: Vec<_> = (0..MAX_INGEST_SPANS)
        .map(|n| ("t1".to_string(), format!("s{n}"), None))
        .collect();
    let (status, body) = post(&base, "developer-key-a", INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 202, "{body}");
    for path in ["/api/traces/t1", "/api/traces?search=zzz"] {
        let (status, body) = get(&base, "auditor-key-a", path).await;
        assert_eq!(status, 503, "{path}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("took too long"),
            "{body}"
        );
        let (status, body) = get(&base, ADMIN, path).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    // a read thread's deadline ends with its request: the next job on that thread has none
    let client = client();
    for _ in 0..2 * DB_READ_THREADS {
        let metrics = client
            .get(format!("{base}/metrics"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let spans = format!("ish_spans_total {MAX_INGEST_SPANS}\n");
        assert!(metrics.contains(&spans), "{metrics}");
    }
    server.stop().await;
}

#[tokio::test]
async fn audit_and_trace_reads_in_flight_are_bounded_for_a_tenant_and_for_all() {
    let root = Root::new("read-flight");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let first = [("t0".to_string(), "s0".to_string(), None)];
    let (status, body) = post(&base, "developer-key-a", INGEST, otlp_spans(&first)).await;
    assert_eq!(status, 202, "{body}");
    let holder = lock_out_everyone(&state);
    let read = |key: &'static str, path: &'static str| {
        let base = base.clone();
        tokio::spawn(async move { get(&base, key, path).await })
    };
    let in_flight = |key: &str| state.in_flight.counts.lock().get(key).copied().unwrap_or(0);

    let waiting_a = [
        read("auditor-key-a", "/api/traces"),
        read("auditor-key-a", "/api/audit"),
    ];
    eventually("tenant a's reads to be counted", || {
        in_flight("reads:a") == 2
    })
    .await;
    let (status, body) = read("auditor-key-a", "/api/traces/t0").await.unwrap();
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["max_in_flight"], MAX_TENANT_READS);

    let waiting_b = [
        read("auditor-key-b", "/api/traces"),
        read("auditor-key-b", "/api/traces"),
    ];
    eventually("every place to be taken", || {
        in_flight("reads") == MAX_LIMITED_READS
    })
    .await;
    let (status, body) = read("auditor-key-c", "/api/traces").await.unwrap();
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["max_in_flight"], MAX_LIMITED_READS);
    // the administrator's reads take no place
    let admin = read(ADMIN, "/api/traces");

    holder.execute_batch("COMMIT").unwrap();
    for request in waiting_a.into_iter().chain(waiting_b).chain([admin]) {
        let (status, body) = request.await.unwrap();
        assert_eq!(status, 200, "{body}");
    }
    eventually("the places to be given back", || {
        state.in_flight.counts.lock().is_empty()
    })
    .await;
    assert_eq!(get(&base, "auditor-key-c", "/api/traces").await.0, 200);
    server.stop().await;
}

#[test]
fn a_tenants_list_of_traces_reads_only_that_tenants_traces() {
    let root = Root::new("trace-plan");
    let state = trace_state(&root, ServerLimits::default());
    let conn = get_db_conn(&state).unwrap();
    init_sqlite_audit_table(&conn).unwrap();
    let plan = |one_tenant: bool| -> String {
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM traces WHERE {}",
            trace_list_filter(one_tenant)
        );
        let tenant = one_tenant.then_some("a");
        let mut statement = conn.prepare(&sql).unwrap();
        let rows = statement
            .query_map(
                params!["needle", "", "", None::<f64>, None::<f64>, 0.0, 0, tenant],
                |row| row.get::<_, String>(3),
            )
            .unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>().join("\n")
    };
    let scoped = plan(true);
    assert!(scoped.contains("idx_traces_tenant"), "{scoped}");
    // a trace's scores are found by their trace
    let scores: String = conn
        .query_row(
            &format!("EXPLAIN QUERY PLAN {TRACE_SCORES_SQL}"),
            ["t1"],
            |row| row.get(3),
        )
        .unwrap();
    assert!(scores.contains("idx_scores_trace_id"), "{scores}");
    // spans are reached through their trace, never read from end to end
    for plan in [scoped, plan(false)] {
        assert!(plan.contains("idx_spans_trace_id"), "{plan}");
        assert!(!plan.contains("SCAN s"), "{plan}");
    }
}

#[tokio::test]
async fn one_audit_verification_runs_at_a_time_and_waiting_readers_share_it() {
    let root = Root::new("audit-flight");
    let limits = ServerLimits {
        audit_read_rate_limit: 100_000,
        ..ServerLimits::default()
    };
    let state = trace_state(&root, limits);
    {
        let conn = get_db_conn(&state).unwrap();
        init_sqlite_audit_table(&conn).unwrap();
    }
    assert!(append_persistent_audit_event(
        &state,
        "TEST",
        json!({"tenant": "a"})
    ));
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let (status, body) = get(&base, ADMIN, "/api/audit").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["integrity_valid"], true);
    assert!(body["integrity_checked_at"].as_f64().unwrap() > 0.0);
    assert_eq!(state.audit_checks.load(Ordering::SeqCst), 1);

    // while one verification waits for the database, six more readers arrive
    let holder = lock_out_everyone(&state);
    let readers: Vec<_> = (0..7)
        .map(|_| {
            let base = base.clone();
            tokio::spawn(async move { get(&base, ADMIN, "/api/audit").await })
        })
        .collect();
    eventually("six readers to wait for the seventh's verification", || {
        state.audit_check_waiters.load(Ordering::SeqCst) == 6
    })
    .await;
    holder.execute_batch("COMMIT").unwrap();
    let mut checked_at = Vec::new();
    for reader in readers {
        let (status, body) = reader.await.unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["integrity_valid"], true);
        assert_eq!(body["chain"].as_array().unwrap().len(), 1);
        checked_at.push(body["integrity_checked_at"].as_f64().unwrap());
    }
    // one verification answered all seven
    assert_eq!(state.audit_checks.load(Ordering::SeqCst), 2);
    assert!(checked_at.iter().all(|at| *at == checked_at[0]));
    // a reader that arrives afterwards gets a verification of its own
    let (_, body) = get(&base, ADMIN, "/api/audit").await;
    assert_eq!(body["integrity_valid"], true);
    assert_eq!(state.audit_checks.load(Ordering::SeqCst), 3);
    server.stop().await;
}

#[tokio::test]
async fn a_caller_does_not_set_the_size_of_an_audit_entry() {
    let root = Root::new("audit-size");
    let host = RecordingHost::new();
    let state = Arc::new(state_with_keys(
        &root,
        host.clone(),
        ServerLimits::default(),
        &[("developer-key-a", "a", UserRole::Developer)],
    ));
    let server = Served::start(state.clone());
    let base = server.base.clone();
    // a provider or a model that is not a short string is refused before anything is recorded
    let long = "m".repeat(MAX_MODEL_NAME_BYTES + 1);
    for (name, value) in [
        ("provider", json!(long)),
        ("model", json!(long)),
        ("model", json!({"name": "m"})),
        ("provider", json!(7)),
    ] {
        let mut body = decide_body(json!({}));
        body[name] = value;
        let (status, answer) = post(&base, "developer-key-a", "/api/decide", body).await;
        assert_eq!(status, 400, "{name}: {answer}");
        assert!(answer["error"].as_str().unwrap().starts_with(name));
    }
    assert_eq!(host.calls(), 0);
    init_sqlite_audit_table(&get_db_conn(&state).unwrap()).unwrap();
    assert_eq!(count(&state, "SELECT COUNT(*) FROM audit_merkle_chain"), 0);
    let body = decide_body(json!({"model": "m".repeat(MAX_MODEL_NAME_BYTES)}));
    let (status, answer) = post(&base, "developer-key-a", "/api/decide", body).await;
    assert_eq!(status, 200, "{answer}");

    // whatever a route records, an entry's details have a largest size
    assert!(append_persistent_audit_event(
        &state,
        "TEST",
        json!({"tenant": "a", "note": "n".repeat(MAX_AUDIT_DETAILS_BYTES)})
    ));
    let conn = get_db_conn(&state).unwrap();
    let stored: String = conn
        .query_row(
            "SELECT payload_json FROM audit_merkle_chain ORDER BY sequence DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["tenant"], "a");
    assert_eq!(stored["details_truncated"], true);
    assert!(stored["details_bytes"].as_u64().unwrap() > MAX_AUDIT_DETAILS_BYTES as u64);
    assert!(stored.get("note").is_none());
    let longest: usize = conn
        .query_row(
            "SELECT MAX(LENGTH(CAST(payload_json AS BLOB))) FROM audit_merkle_chain",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(longest <= MAX_AUDIT_DETAILS_BYTES, "{longest}");
    // and the chain with the cut entry verifies
    let (status, body) = get(&base, ADMIN, "/api/audit").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["integrity_valid"], true, "{body}");
    server.stop().await;
}

#[tokio::test]
async fn a_prompt_to_a_missing_session_leaves_nothing_behind() {
    let root = Root::new("prompt-missing");
    let (mut server, state) = control_plane(&root, ADMIN);
    for n in 0..3 {
        let path = format!("/api/sessions/nope-{n}/prompt");
        let (status, body) = post(&server.url(), ADMIN, &path, json!({"text": "go"})).await;
        assert_eq!(status, 404, "{body}");
    }
    assert_eq!(state.session_factory.kept_sessions(), 0);
    server.shutdown(Duration::from_secs(5));
}

#[tokio::test]
async fn a_cursor_naming_another_tenants_trace_is_an_unknown_cursor() {
    let root = Root::new("cursor-scope");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let send = |trace: &str, start: &str| {
        json!({"resourceSpans": [{"scopeSpans": [{"spans": [
            {"traceId": trace, "spanId": format!("s-{trace}"), "name": "n",
             "startTimeUnixNano": start, "endTimeUnixNano": start}]}]}]})
    };
    for (key, trace, start) in [
        ("developer-key-a", "mine", "1000000000"),
        ("developer-key-b", "theirs", "9000000000"),
    ] {
        let (status, body) = post(&base, key, INGEST, send(trace, start)).await;
        assert_eq!(status, 202, "{body}");
    }
    let listed = |key: &'static str, cursor: &'static str| {
        let base = base.clone();
        async move {
            let (status, body) = get(&base, key, &format!("/api/traces?cursor={cursor}")).await;
            assert_eq!(status, 200, "{body}");
            body["traces"].as_array().unwrap().len()
        }
    };
    assert_eq!(listed("auditor-key-a", "theirs").await, 0);
    assert_eq!(listed("auditor-key-a", "no-such").await, 0);
    assert_eq!(listed(ADMIN, "theirs").await, 1);
    server.stop().await;
}

#[tokio::test]
async fn otlp_times_that_are_not_finite_are_not_stored() {
    let root = Root::new("otlp-times");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let spans: Vec<Value> = ["NaN", "inf", "-inf", "1e999"]
        .iter()
        .enumerate()
        .map(|(n, time)| {
            json!({"traceId": format!("t{n}"), "spanId": format!("s{n}"), "name": "n",
                   "startTimeUnixNano": time, "endTimeUnixNano": time})
        })
        .collect();
    let body = json!({"resourceSpans": [{"scopeSpans": [{"spans": spans}]}]});
    let (status, body) = post(&server.base, "developer-key-a", INGEST, body).await;
    assert_eq!(status, 202, "{body}");
    let now = chrono::Utc::now().timestamp() as f64;
    let conn = get_db_conn(&state).unwrap();
    let odd: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM spans WHERE start_time IS NULL OR duration_ms IS NULL
                 OR start_time<0 OR start_time>?1 OR duration_ms<>0",
            [now + 60.0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(odd, 0);
    server.stop().await;
}

#[tokio::test]
async fn an_issued_key_is_never_one_of_the_administrators_tenant() {
    let root = Root::new("key-tenant");
    let (mut server, state) = control_plane(&root, ADMIN);
    for tenant in [
        None,
        Some(""),
        Some("  "),
        Some("default"),
        Some(" default "),
    ] {
        let mut request = json!({"name": "n", "role": "developer"});
        if let Some(tenant) = tenant {
            request["tenant"] = json!(tenant);
        }
        let (status, body) = post(&server.url(), ADMIN, "/api/auth/keys", request).await;
        assert_eq!(status, 400, "{tenant:?}: {body}");
    }
    server.shutdown(Duration::from_secs(5));
    // one stored by an earlier version no longer authenticates after a restart
    let old = "ish_live_auditor_0123456789abcdef0123456789abcdef";
    let hash = hex::encode(Sha256::digest(old.as_bytes()));
    get_db_conn(&state)
        .unwrap()
        .execute(
            "INSERT INTO issued_api_keys(key_hash,tenant,role,name,created_at) VALUES(?1,'default','auditor','n',0)",
            [hash],
        )
        .unwrap();
    drop(state);
    let (mut server, state) = control_plane(&root, ADMIN);
    let (status, body) = get(&server.url(), old, "/api/audit").await;
    assert_eq!(status, 401, "{body}");
    server.shutdown(Duration::from_secs(5));
    drop(state);
}

#[tokio::test]
async fn skills_blackboard_entries_and_quotas_are_listed_in_order() {
    let root = Root::new("list-order");
    let (mut server, state) = control_plane(&root, ADMIN);
    let base = server.url();
    let names: Vec<String> = (0..12).map(|n| format!("item-{n:02}")).collect();
    for name in names.iter().rev() {
        let skill =
            json!({"id": name, "name": name, "version": "1", "description": "d", "prompt": "p"});
        let (status, body) = post(&base, ADMIN, "/api/skills", skill).await;
        assert_eq!(status, 200, "{body}");
        let entry = json!({"key": name, "value": 1});
        let (status, body) = post(&base, ADMIN, "/api/blackboard", entry).await;
        assert_eq!(status, 200, "{body}");
        let quota = json!({"tenant": name, "req_per_min": 5});
        let (status, body) = post(&base, ADMIN, "/api/tenants/quotas", quota).await;
        assert_eq!(status, 200, "{body}");
    }
    for (path, list, member) in [
        ("/api/skills", "skills", "id"),
        ("/api/blackboard", "entries", "key"),
        ("/api/tenants/quotas", "quotas", "tenant"),
    ] {
        let (status, body) = get(&base, ADMIN, path).await;
        assert_eq!(status, 200, "{body}");
        let listed: Vec<&str> = body[list]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item[member].as_str())
            .filter(|name| name.starts_with("item-"))
            .collect();
        assert_eq!(listed, names, "{path}");
    }
    server.shutdown(Duration::from_secs(5));
    drop(state);
}

#[tokio::test]
async fn the_audit_log_holds_no_part_of_a_key() {
    let root = Root::new("audit-no-key");
    let (mut server, state) = control_plane(&root, ADMIN);
    let base = server.url();
    let (status, body) = post(
        &base,
        ADMIN,
        "/api/tenants/quotas",
        json!({"tenant": "a", "req_per_min": 5}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let request = json!({"name": "n", "role": "developer", "tenant": "a"});
    let (status, body) = post(&base, ADMIN, "/api/auth/keys", request).await;
    assert_eq!(status, 200, "{body}");
    let issued = body["key"].as_str().unwrap().to_string();
    let conn = get_db_conn(&state).unwrap();
    let log: String = conn
        .query_row(
            "SELECT group_concat(payload_json) FROM audit_merkle_chain",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let admin_hash = hex::encode(Sha256::digest(ADMIN.as_bytes()));
    let issued_hash = hex::encode(Sha256::digest(issued.as_bytes()));
    // an issued key's prefix (`ish_live_{role}_`) is public: its last part is the secret
    for key in [ADMIN, issued.rsplit('_').next().unwrap()] {
        for part in key.as_bytes().windows(8) {
            let part = std::str::from_utf8(part).unwrap();
            assert!(!log.contains(part), "{part} of a key: {log}");
        }
    }
    for part in [&admin_hash[..12], &issued_hash[..12]] {
        assert!(log.contains(part), "{log}");
    }
    server.shutdown(Duration::from_secs(5));
    drop(state);
}

#[tokio::test]
async fn a_client_that_stops_reading_loses_its_connection() {
    let root = Root::new("write-stall");
    let ui = root.join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    // larger than the socket buffers of both ends
    std::fs::write(ui.join("large.js"), vec![b'x'; 32 * 1024 * 1024]).unwrap();
    let limits = ServerLimits {
        max_connections: 1,
        write_timeout: Duration::from_millis(300),
        ..ServerLimits::default()
    };
    let mut state = state_with_keys(&root, RecordingHost::new(), limits, &[]);
    state.ui_dir = Some(ui);
    let server = Served::start(Arc::new(state));
    let mut stalled = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    stalled
        .write_all(b"GET /large.js HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0_u8; 12];
    stalled.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");
    // ...and reads no further: the only slot comes back
    let client = client();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = client
            .get(format!("{}/", server.base))
            .send()
            .await
            .map(|response| response.status().as_u16())
            .ok();
        if status == Some(404) || status == Some(200) {
            break;
        }
        assert!(Instant::now() < deadline, "no slot was freed: {status:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(stalled);
    server.stop().await;
}

#[tokio::test]
async fn a_connection_that_does_not_drain_is_ended_when_serving_ends() {
    let root = Root::new("drain");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state);
    let mut stalled = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    stalled
        .write_all(
            format!(
                "POST /api/policy/test-mask HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ADMIN}\r\n\
                 Expect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    // the request is being served: its body is awaited
    let mut go_on = [0_u8; 25];
    stalled.read_exact(&mut go_on).await.unwrap();
    assert!(go_on.starts_with(b"HTTP/1.1 100"));
    server.stop().await;
    let mut byte = [0_u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), stalled.read(&mut byte))
        .await
        .expect("the connection was ended with the server");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

#[tokio::test]
async fn a_kept_alive_connection_that_sends_no_next_request_is_closed() {
    let root = Root::new("keep-alive");
    let limits = ServerLimits {
        head_timeout: Duration::from_millis(300),
        ..ServerLimits::default()
    };
    let state = Arc::new(state_with_keys(&root, RecordingHost::new(), limits, &[]));
    let server = Served::start(state);
    let mut kept = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    kept.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    // the reply, then the server closes: the read ends
    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), kept.read_to_end(&mut reply))
        .await
        .expect("the server closes the idle connection")
        .unwrap();
    assert!(reply.starts_with(b"HTTP/1.1 200"));
    server.stop().await;
}

#[tokio::test]
async fn an_audit_log_that_cannot_be_read_is_an_error_reply() {
    let root = Root::new("audit-unreadable");
    let state = trace_state(&root, ServerLimits::default());
    let conn = get_db_conn(&state).unwrap();
    init_sqlite_audit_table(&conn).unwrap();
    conn.execute_batch("ALTER TABLE audit_merkle_chain RENAME COLUMN entry_hash TO moved;")
        .unwrap();
    let server = Served::start(state);
    let (status, body) = get(&server.base, ADMIN, "/api/audit").await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "Database unavailable");
    server.stop().await;
}

#[tokio::test]
async fn a_tenants_unread_answers_keep_that_tenants_places() {
    let root = Root::new("unread");
    let limits = ServerLimits {
        max_trace_read_bytes: 32 << 20,
        ..roomy_ingest()
    };
    let state = trace_state(&root, limits);
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let one = vec![("big".to_string(), "s0".to_string(), None)];
    let (status, body) = post(&base, "developer-key-a", INGEST, otlp_spans(&one)).await;
    assert_eq!(status, 202, "{body}");
    // larger than the socket buffers of both ends
    get_db_conn(&state)
        .unwrap()
        .execute("UPDATE spans SET input=?1", ["p".repeat(16 << 20)])
        .unwrap();
    let mut unread = Vec::new();
    for _ in 0..MAX_TENANT_READS {
        let mut stream = tokio::net::TcpStream::connect(server.address)
            .await
            .unwrap();
        stream
            .write_all(
                b"GET /api/traces/big HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer auditor-key-a\r\n\r\n",
            )
            .await
            .unwrap();
        let mut status = [0_u8; 12];
        stream.read_exact(&mut status).await.unwrap();
        assert_eq!(&status, b"HTTP/1.1 200");
        unread.push(stream);
    }
    let (status, body) = get(&base, "auditor-key-a", "/api/traces").await;
    assert_eq!(status, 429, "{body}");
    let (status, body) = get(&base, "auditor-key-b", "/api/traces").await;
    assert_eq!(status, 200, "{body}");
    drop(unread);
    let deadline = Instant::now() + Duration::from_secs(10);
    while get(&base, "auditor-key-a", "/api/traces").await.0 != 200 {
        assert!(Instant::now() < deadline, "the places were not given back");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.stop().await;
}

#[tokio::test]
async fn a_long_read_does_not_make_writes_fail() {
    let root = Root::new("wal");
    let (mut handle, state) = control_plane(&root, ADMIN);
    let base = format!("http://127.0.0.1:{}", handle.port);
    let conn = get_db_conn(&state).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    // a read that stays open, as a long analytics query or chain verification does
    conn.execute_batch("BEGIN; SELECT COUNT(*) FROM audit_merkle_chain;")
        .unwrap();
    let (status, body) = post(&base, ADMIN, "/api/policy/test-mask", json!({"text": "t"})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &base,
        ADMIN,
        "/api/auth/keys",
        json!({"tenant": "a", "role": "developer", "name": "n"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);
    tokio::task::spawn_blocking(move || handle.shutdown(Duration::from_secs(5)))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_verification_does_not_use_up_the_deadline_of_reading_the_entries() {
    let root = Root::new("verify-deadline");
    let limits = ServerLimits {
        read_deadline: Duration::from_millis(300),
        ..ServerLimits::default()
    };
    let state = trace_state(&root, limits);
    let conn = get_db_conn(&state).unwrap();
    init_sqlite_audit_table(&conn).unwrap();
    for _ in 0..200 {
        assert!(append_persistent_audit_event(
            &state,
            "TEST",
            json!({"tenant": "a"})
        ));
    }
    let server = Served::start(state.clone());
    // the verification takes longer than the deadline
    let (held, holding) = std::sync::mpsc::channel();
    let slow = std::thread::spawn({
        let state = state.clone();
        move || {
            let _lock = state.audit_check.lock();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(600));
        }
    });
    holding.recv().unwrap();
    let (status, body) = get(&server.base, "auditor-key-a", "/api/audit").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["chain"].as_array().unwrap().len(), 100);
    slow.join().unwrap();
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_closed_for_a_client_that_left_still_has_its_audit_entry() {
    close_for_a_client_that_left(Duration::from_millis(500), None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_close_that_outlasts_the_wait_for_session_calls_is_still_recorded_at_a_stop() {
    // the close ends after 3 s and its entry after 6.5 s: past the first wait of 5 s, with each
    // hold well within the 5 s that a write waits for its database
    let audit_held = Some(Duration::from_millis(3_500));
    close_for_a_client_that_left(Duration::from_secs(2), audit_held).await;
}

/// A client closes a session and leaves, and the server is stopped, while the session store is
/// held for `held` more. With `audit_held`, the audit log's database is held too, for that much
/// longer.
async fn close_for_a_client_that_left(held: Duration, audit_held: Option<Duration>) {
    let root = Root::new("left-client");
    let (mut handle, state) = control_plane(&root, ADMIN);
    let base = format!("http://127.0.0.1:{}", handle.port);
    let agent = json!({
        "provider": "mock",
        "mock_tools": [{"name": "bash", "delay_ms": 60_000}],
        "mock_responses": [{"tool_calls": [{"id": "c1", "name": "bash", "arguments": {}}]}]
    });
    let (status, body) = post(
        &base,
        ADMIN,
        "/api/sessions",
        json!({"options": {"agent": agent}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let id = body["session_id"].as_str().unwrap().to_string();
    let mut stream = client()
        .post(format!("{base}/api/sessions/{id}/prompt"))
        .bearer_auth(ADMIN)
        .json(&json!({"text": "go"}))
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    while !seen.contains("event: tool_start\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(20), stream.chunk())
            .await
            .expect("the turn starts its tool")
            .unwrap()
            .expect("the stream stays open");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    // the close waits for the turn to end, which waits for the session store, and its caller
    // goes meanwhile
    let holder = Connection::open(root.join(crate::SESSION_STORE_FILE)).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut leaving = tokio::net::TcpStream::connect(("127.0.0.1", handle.port))
        .await
        .unwrap();
    leaving
        .write_all(
            format!("DELETE /api/sessions/{id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ADMIN}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(leaving);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // the server is stopped while the close is still running: it waits for it
    // (no time to drain: the wait for session calls starts at once)
    let stopping = tokio::task::spawn_blocking(move || handle.shutdown(Duration::ZERO));
    tokio::time::sleep(held).await;
    let audit = audit_held.map(|_| {
        let audit = get_db_conn(&state).unwrap();
        audit.execute_batch("BEGIN IMMEDIATE").unwrap();
        audit
    });
    holder.execute_batch("COMMIT").unwrap();
    if let Some((audit, held)) = audit.zip(audit_held) {
        tokio::time::sleep(held).await;
        assert!(
            !stopping.is_finished(),
            "the stop did not wait for the entry"
        );
        audit.execute_batch("COMMIT").unwrap();
    }
    stopping.await.unwrap();
    drop(stream);
    assert_eq!(audit_events(&state, "SESSION_CLOSED"), 1);
}

#[tokio::test]
async fn huge_token_counts_do_not_empty_the_list_of_traces_or_the_analytics() {
    let root = Root::new("token-overflow");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let huge = i64::MAX.to_string();
    let spans: Vec<Value> = (0..2)
        .map(|n| {
            json!({"traceId": "big", "spanId": format!("s{n}"), "name": "n",
            "startTimeUnixNano": "0", "endTimeUnixNano": "1",
            "attributes": [
                {"key": "gen_ai.usage.input_tokens", "value": {"intValue": huge}},
                {"key": "gen_ai.usage.output_tokens", "value": {"intValue": huge}},
                {"key": "gen_ai.request.model", "value": {"intValue": "7"}},
                {"key": "ish.estimated_cost_usd", "value": {"stringValue": "inf"}},
            ]})
        })
        .collect();
    let body = json!({"resourceSpans": [{"scopeSpans": [{"spans": spans}]}]});
    let (status, body) = post(&base, "developer-key-a", INGEST, body).await;
    assert_eq!(status, 202, "{body}");
    let normal = [("small".to_string(), "other".to_string(), None)];
    let (status, body) = post(&base, "developer-key-b", INGEST, otlp_spans(&normal)).await;
    assert_eq!(status, 202, "{body}");

    let check = |base: String| async move {
        for sort in ["start_time", "tokens"] {
            let (status, body) = get(&base, ADMIN, &format!("/api/traces?sort={sort}")).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["total_count"], 2, "{body}");
            assert_eq!(body["traces"].as_array().unwrap().len(), 2, "{body}");
        }
        let (status, body) = get(&base, ADMIN, "/api/analytics").await;
        assert_eq!(status, 200, "{body}");
        assert!(!body["agents"].as_array().unwrap().is_empty(), "{body}");
        assert!(!body["models"].as_array().unwrap().is_empty(), "{body}");
        assert!(body["tokens_processed"].as_u64().unwrap() > 0, "{body}");
    };
    check(base.clone()).await;

    // rows an older version stored, with counts and costs as it took them
    let conn = get_db_conn(&state).unwrap();
    conn.execute(
        "UPDATE spans SET tokens=?1, cost_usd=NULL, output_json=json_object(
             'usage', json_object('total_tokens', ?1, 'prompt_tokens', ?1,
                 'completion_tokens', ?1, 'estimated_cost_usd', ?1),
             'prompt_tokens', ?1, 'cost_usd', ?1)
         WHERE trace_id='big'",
        [i64::MAX],
    )
    .unwrap();
    check(base.clone()).await;

    // a row that cannot be read is an error, not a shorter answer
    conn.execute(
        "UPDATE traces SET agent_name=x'00' WHERE trace_id='big'",
        [],
    )
    .unwrap();
    for path in ["/api/traces", "/api/analytics", "/api/traces/big"] {
        let (status, body) = get(&base, ADMIN, path).await;
        assert_eq!(status, 500, "{path}: {body}");
    }
    server.stop().await;
}

#[tokio::test]
async fn keys_an_earlier_version_issued_in_the_administrators_tenant_are_listed_as_inactive() {
    let root = Root::new("old-keys");
    let (mut first, state) = control_plane(&root, ADMIN);
    assert!(
        !first
            .warnings()
            .iter()
            .any(|warning| warning.code == "api_keys_disabled"),
        "{:?}",
        first.warnings()
    );
    let conn = get_db_conn(&state).unwrap();
    for (key, tenant) in [("old", "default"), ("new", "a")] {
        conn.execute(
            "INSERT INTO issued_api_keys VALUES(?1,?2,'developer',?3,0.0)",
            params![hex::encode(Sha256::digest(key)), tenant, key],
        )
        .unwrap();
    }
    tokio::task::spawn_blocking(move || first.shutdown(Duration::from_secs(5)))
        .await
        .unwrap();

    let (mut handle, _state) = control_plane(&root, ADMIN);
    // an SDK host reads the warning from the handle
    let warning = handle
        .warnings()
        .iter()
        .find(|warning| warning.code == "api_keys_disabled")
        .unwrap_or_else(|| panic!("{:?}", handle.warnings()));
    assert!(warning.message.starts_with("1 API key"), "{warning:?}");
    let base = format!("http://127.0.0.1:{}", handle.port);
    let (status, body) = get(&base, ADMIN, "/api/auth/keys").await;
    assert_eq!(status, 200, "{body}");
    let active: std::collections::BTreeMap<&str, bool> = body["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            (
                key["name"].as_str().unwrap(),
                key["active"].as_bool().unwrap_or(true),
            )
        })
        .collect();
    assert_eq!(active, [("new", true), ("old", false)].into(), "{body}");
    assert_eq!(get(&base, "old", "/api/status").await.0, 401);
    tokio::task::spawn_blocking(move || handle.shutdown(Duration::from_secs(5)))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_waiting_write_does_not_hold_the_locks_chat_reads() {
    let root = Root::new("chat-locks");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let skill = json!({"id": "s1", "name": "one", "prompt": "first"});
    let (status, body) = post(&base, ADMIN, "/api/skills", skill).await;
    assert_eq!(status, 200, "{body}");
    for (path, request) in [
        ("/api/blackboard", json!({"key": "k", "value": 1})),
        (
            "/api/skills/commit",
            json!({"id": "s1", "content": "second"}),
        ),
    ] {
        let holder = get_db_conn(&state).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let base = base.clone();
        let write = tokio::spawn(async move { post(&base, ADMIN, path, request).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!write.is_finished(), "{path}");
        // what a chat reads on an async worker is free while the write waits
        assert!(state.blackboard.try_read().is_some(), "{path}");
        assert!(state.skills.try_read().is_some(), "{path}");
        holder.execute_batch("COMMIT").unwrap();
        let (status, body) = write.await.unwrap();
        assert_eq!(status, 200, "{path}: {body}");
    }
    assert_eq!(state.blackboard.read()["k"].revision, 1);
    assert_eq!(state.skills.read()["s1"].prompt, "second");
    server.stop().await;
}

#[tokio::test]
async fn far_off_times_do_not_break_the_analytics() {
    let root = Root::new("far-times");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let span = |trace: &str, start: &str| {
        json!({"resourceSpans": [{"scopeSpans": [{"spans": [{"traceId": trace,
            "spanId": format!("span-{trace}"), "name": "n",
            "startTimeUnixNano": start, "endTimeUnixNano": start}]}]}]})
    };
    let check = |base: String| async move {
        let (status, body) = get(&base, ADMIN, "/api/analytics").await;
        assert_eq!(status, 200, "{body}");
        assert!(!body["agents"].as_array().unwrap().is_empty(), "{body}");
        assert!(!body["volume"].as_array().unwrap().is_empty(), "{body}");
        let (status, body) = get(&base, ADMIN, "/api/evaluations").await;
        assert_eq!(status, 200, "{body}");
    };
    for (trace, start) in [
        ("far", "1e30"),
        ("before", "-1e30"),
        ("normal", "1000000000"),
    ] {
        let (status, body) = post(&base, "developer-key-a", INGEST, span(trace, start)).await;
        assert_eq!(status, 202, "{body}");
    }
    let conn = get_db_conn(&state).unwrap();
    // a time out of range is taken as not sent: the time of the request
    let outside: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM traces WHERE start_time NOT BETWEEN 0 AND 1e12",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(outside, 0);
    check(base.clone()).await;

    // rows an earlier version stored, with infinite times
    conn.execute_batch(
        "UPDATE traces SET start_time=9e999 WHERE trace_id='far';
         UPDATE traces SET end_time=9e999 WHERE trace_id='before';",
    )
    .unwrap();
    check(base.clone()).await;
    server.stop().await;
}

#[tokio::test]
async fn a_span_whose_output_is_not_json_is_shown_as_text() {
    let root = Root::new("text-output");
    let state = trace_state(&root, ServerLimits::default());
    init_sqlite_audit_table(&get_db_conn(&state).unwrap()).unwrap();
    // as `persistence.span.log` stores a text output
    let logger =
        ish_storage::wal::SqliteWalLogger::new(root.join("control.sqlite3").to_str().unwrap())
            .unwrap();
    logger.start_trace("t1", "engine", "hello", 1.0).unwrap();
    logger
        .log_span("s1", "t1", "tool", "tool", Some("not {json"), 1.0)
        .unwrap();
    drop(logger);
    let server = Served::start(state.clone());
    let base = server.base.clone();
    for path in [
        "/api/traces",
        "/api/traces?sort=tokens",
        "/api/analytics",
        "/api/evaluations",
    ] {
        let (status, body) = get(&base, ADMIN, path).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    let (_, body) = get(&base, ADMIN, "/api/traces?min_tokens=0").await;
    assert_eq!(
        body["traces"][0]["root_output_preview"], "not {json",
        "{body}"
    );
    let (status, body) = get(&base, ADMIN, "/api/traces/t1").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["trace"]["spans"][0]["output"], "not {json", "{body}");
    server.stop().await;
}

#[tokio::test]
async fn a_score_that_cannot_be_read_is_an_error_reply() {
    let root = Root::new("score-unreadable");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let spans = [("t1".to_string(), "s1".to_string(), None)];
    let (status, body) = post(&base, "developer-key-a", INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 202, "{body}");
    get_db_conn(&state)
        .unwrap()
        .execute(
            "INSERT INTO studio_scores(score_id,trace_id,name,value,comment,created_at)
             VALUES('x','t1','n',1.0,'',x'00')",
            [],
        )
        .unwrap();
    let (status, body) = get(&base, ADMIN, "/api/traces/t1/scores").await;
    assert_eq!(status, 500, "{body}");
    server.stop().await;
}

#[test]
fn the_database_work_of_the_routes_waits_off_the_async_worker() {
    let root = Root::new("db-threads");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
        ],
    ));
    // The server has a runtime of its own with one worker, and its callers run on this thread: what
    // holds that worker is the server's own work.
    let one_worker = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let server = {
        let _on_it = one_worker.enter();
        Served::start(state.clone())
    };
    let callers = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    callers.block_on(database_work_leaves_the_worker_free(&state, server));
}

/// The requests of [`the_database_work_of_the_routes_waits_off_the_async_worker`].
async fn database_work_leaves_the_worker_free(state: &AppState, server: Served) {
    let base = server.base.clone();
    let (status, body) = post(&base, ADMIN, "/api/sessions", json!({})).await;
    assert_eq!(status, 200, "{body}");
    // Another process holds the database for itself: every read and every write has to wait.
    let holder = lock_out_everyone(state);
    let call = |key: &'static str, path: &'static str, body: Option<Value>| {
        let base = base.clone();
        tokio::spawn(async move {
            match body {
                Some(body) => post(&base, key, path, body).await.0,
                None => {
                    let request = client().get(format!("{base}{path}"));
                    request
                        .bearer_auth(key)
                        .send()
                        .await
                        .unwrap()
                        .status()
                        .as_u16()
                }
            }
        })
    };
    let waiting = [
        call(ADMIN, "/metrics", None),
        call("auditor-key-a", "/api/audit", None),
        call("auditor-key-a", "/api/traces", None),
        call(ADMIN, "/api/status", None),
        call(
            ADMIN,
            "/api/auth/keys",
            Some(json!({"tenant": "a", "role": "developer", "name": "n"})),
        ),
        call(
            "developer-key-a",
            "/api/decide",
            Some(decide_body(json!({}))),
        ),
        call(ADMIN, "/api/sessions", Some(json!({}))),
        call(
            "developer-key-a",
            "/api/otel/v1/traces",
            Some(otlp("t1", "s1", "x", 0, 1)),
        ),
    ];
    // The server's one worker goes on answering while those requests wait: for a second, every
    // request that needs no database is answered at once. (Three at least: those that wait were
    // sent before the first of them, so the server has them by then.)
    let until = Instant::now() + Duration::from_secs(1);
    let mut answers = 0;
    while Instant::now() < until || answers < 3 {
        let answered = tokio::time::timeout(
            Duration::from_secs(2),
            client().get(format!("{base}/")).send(),
        )
        .await
        .expect("the server answers while database work waits")
        .unwrap();
        assert_eq!(answered.status(), 200);
        answers += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(waiting.iter().all(|request| !request.is_finished()));
    holder.execute_batch("COMMIT").unwrap();
    let mut statuses = Vec::new();
    for request in waiting {
        statuses.push(request.await.unwrap());
    }
    assert_eq!(statuses, [200, 200, 200, 200, 200, 200, 200, 202]);
    server.stop().await;
}

/// The turn of a session prompt opens the database for its log: that wait, too, leaves the worker
/// to the other requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn building_a_turn_does_not_hold_the_worker_while_the_database_is_locked() {
    use ish_engine::session::{SessionFactory, TurnBuild};
    let root = Root::new("turn-database");
    let database = root.join("control.sqlite3");
    let factory = ServerSessionFactory::new(
        root.to_path_buf(),
        database.clone(),
        ResolvedSettings::default(),
    );
    let holder = Connection::open(&database).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let (building, begun) = oneshot::channel();
    let turn = tokio::spawn(async move {
        let config = std::collections::BTreeMap::new();
        let agent = json!({"provider": "mock"});
        building.send(()).unwrap();
        let turn = factory.build_turn(&TurnBuild {
            agent: Some(&agent),
            ..TurnBuild::new("s", ish_data_plane::events::Mode::Auto, &config)
        });
        turn.unwrap().config.wal_logger.is_some()
    });
    // Another task lets go of the database. It needs the worker the turn is built on.
    let other = tokio::spawn(async move {
        begun.await.unwrap();
        holder.execute_batch("COMMIT").unwrap();
    });
    other.await.unwrap();
    assert!(turn.await.unwrap(), "the turn has its log");
}

#[tokio::test]
async fn an_auditor_reads_its_tenants_traces_and_a_developer_none() {
    let root = Root::new("trace-roles");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("developer-key-b", "b", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
        ],
    ));
    let server = Served::start(state);
    let base = &server.base;
    let ingest = "/api/otel/v1/traces";
    for (key, trace, span) in [
        ("developer-key-a", "trace-a", "span-a"),
        ("developer-key-b", "trace-b", "span-b"),
    ] {
        let (status, body) = post(base, key, ingest, otlp(trace, span, "x", 0, 1)).await;
        assert_eq!(status, 202, "{body}");
    }

    // an auditor reads its tenant's traces, their spans and their scores, and no other tenant's
    let (status, body) = get(base, "auditor-key-a", "/api/traces").await;
    assert_eq!(status, 200, "{body}");
    let listed: Vec<&str> = body["traces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|trace| trace["trace_id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["trace-a"], "{body}");
    assert_eq!(body["total_count"], 1, "{body}");
    let (status, body) = get(base, "auditor-key-a", "/api/traces/trace-a").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["trace"]["spans"][0]["span_id"], "span-a", "{body}");
    let (status, body) = get(base, "auditor-key-a", "/api/traces/trace-a/scores").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["scores"].as_array().unwrap().len(), 1, "{body}");
    for path in ["/api/traces/trace-b", "/api/traces/trace-b/scores"] {
        let (status, body) = get(base, "auditor-key-a", path).await;
        assert_eq!(status, 404, "{path}: {body}");
    }
    // it writes nothing
    let (status, body) = post(
        base,
        "auditor-key-a",
        "/api/traces/trace-a/scores",
        json!({"name": "quality", "value": 1}),
    )
    .await;
    assert_eq!(status, 403, "{body}");

    // a developer writes traces and reads none
    for path in [
        "/api/traces",
        "/api/traces/trace-a",
        "/api/traces/trace-a/scores",
    ] {
        let (status, body) = get(base, "developer-key-a", path).await;
        assert_eq!(status, 403, "{path}: {body}");
    }
    // the system administrator reads every tenant's
    let (status, body) = get(base, ADMIN, "/api/traces").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["total_count"], 2, "{body}");
    let (status, _) = get(base, ADMIN, "/api/traces/trace-b").await;
    assert_eq!(status, 200);
    server.stop().await;
}

#[tokio::test]
async fn an_auditor_reads_its_tenants_audit_entries_and_a_developer_none() {
    let root = Root::new("audit-roles");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("developer-key-b", "b", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
        ],
    ));
    let server = Served::start(state);
    let base = &server.base;
    for key in ["developer-key-a", "developer-key-b"] {
        let (status, _) = post(base, key, "/api/decide", decide_body(json!({}))).await;
        assert_eq!(status, 200);
    }
    let (status, body) = get(base, "developer-key-a", "/api/audit").await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = get(base, "auditor-key-a", "/api/audit").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["integrity_valid"], true);
    let chain = body["chain"].as_array().unwrap();
    assert_eq!(chain.len(), 1, "{body}");
    assert_eq!(chain[0]["event_type"], "DECISION_REQUESTED");
    assert_eq!(chain[0]["details"]["tenant"], "a");
    let (status, body) = get(base, ADMIN, "/api/audit").await;
    assert_eq!(status, 200);
    assert_eq!(body["chain"].as_array().unwrap().len(), 2, "{body}");
    // the session routes refuse a non-admin before reading its body: the head alone is answered
    let mut raw = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    raw.write_all(
        b"POST /api/sessions HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer auditor-key-a\r\n\
          Content-Type: application/json\r\nContent-Length: 1000\r\n\r\n",
    )
    .await
    .unwrap();
    let mut reply = vec![0_u8; 1024];
    let read = tokio::time::timeout(Duration::from_secs(5), raw.read(&mut reply))
        .await
        .expect("the refusal does not wait for the body")
        .unwrap();
    let reply = String::from_utf8_lossy(&reply[..read]);
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    server.stop().await;
}

/// Send only the head of a request that declares a body of 1000 bytes; the status line of the
/// answer, which has to come without the body.
async fn answer_to_head(address: SocketAddr, key: &str, method: &str, path: &str) -> String {
    let mut raw = tokio::net::TcpStream::connect(address).await.unwrap();
    raw.write_all(
        format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\n\
             Content-Type: application/json\r\nContent-Length: 1000\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut reply = vec![0_u8; 1024];
    let read = tokio::time::timeout(Duration::from_secs(5), raw.read(&mut reply))
        .await
        .unwrap_or_else(|_| panic!("{method} {path} is answered without its body"))
        .unwrap();
    let reply = String::from_utf8_lossy(&reply[..read]);
    reply.lines().next().unwrap_or_default().to_string()
}

#[tokio::test]
async fn a_role_or_a_route_limit_refuses_a_request_before_its_body_is_read() {
    let root = Root::new("admission");
    let limits = ServerLimits {
        otlp_rate_limit: 1,
        audit_read_rate_limit: 1,
        trace_read_rate_limit: 2,
        mask_test_rate_limit: 1,
        ..ServerLimits::default()
    };
    let mut state = state_with_keys(
        &root,
        RecordingHost::new(),
        limits,
        &[
            ("developer-key-a", "a", UserRole::Developer),
            ("auditor-key-a", "a", UserRole::Auditor),
            ("auditor-key-b", "b", UserRole::Auditor),
        ],
    );
    state.settings.decisions_rate_limit = 1;
    let state = Arc::new(state);
    let server = Served::start(state.clone());
    let (base, address) = (server.base.clone(), server.address);
    let (developer, auditor) = ("developer-key-a", "auditor-key-a");

    // a role: every route that is not the role's own is refused from the head alone
    for (key, method, path) in [
        (auditor, "POST", "/api/decide"),
        (auditor, "POST", "/api/otel/v1/traces"),
        (auditor, "POST", "/api/public/otel/v1/traces"),
        (auditor, "POST", "/api/auth/keys"),
        (auditor, "POST", "/api/traces/t1/scores"),
        (auditor, "POST", "/api/chat"),
        (developer, "POST", "/api/auth/keys"),
        (developer, "POST", "/api/skills"),
        (developer, "POST", "/api/blackboard"),
        (developer, "POST", "/api/tenants/quotas"),
        (developer, "POST", "/api/sessions"),
        (developer, "POST", "/api/chat"),
        (developer, "GET", "/api/audit"),
        (developer, "GET", "/api/traces"),
        (developer, "GET", "/api/status"),
        (developer, "POST", "/api/no-such-route"),
    ] {
        let answer = answer_to_head(address, key, method, path).await;
        assert_eq!(answer, "HTTP/1.1 403 Forbidden", "{method} {path}");
    }

    // a route limit: the request over it is refused from the head alone
    let (status, body) = post(&base, developer, "/api/decide", decide_body(json!({}))).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &base,
        developer,
        "/api/otel/v1/traces",
        otlp("t1", "s1", "x", 0, 1),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let mask = json!({"text": "x", "patterns": []});
    let (status, body) = post(&base, developer, "/api/policy/test-mask", mask).await;
    assert_ne!(status, 429, "{body}");
    for path in [
        "/api/decide",
        "/api/otel/v1/traces",
        "/api/policy/test-mask",
    ] {
        let answer = answer_to_head(address, developer, "POST", path).await;
        assert_eq!(answer, "HTTP/1.1 429 Too Many Requests", "{path}");
    }

    // an auditor's reads are counted per tenant and route; the administrator's are not
    assert_eq!(get(&base, auditor, "/api/audit").await.0, 200);
    let (status, body) = get(&base, auditor, "/api/audit").await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(body["limit_per_minute"], 1);
    assert_eq!(get(&base, auditor, "/api/traces").await.0, 200);
    assert_eq!(get(&base, auditor, "/api/traces/t1").await.0, 200);
    assert_eq!(get(&base, auditor, "/api/traces/t1/scores").await.0, 429);
    assert_eq!(get(&base, "auditor-key-b", "/api/audit").await.0, 200);
    for _ in 0..3 {
        assert_eq!(get(&base, ADMIN, "/api/audit").await.0, 200);
        assert_eq!(get(&base, ADMIN, "/api/traces").await.0, 200);
    }
    server.stop().await;
}

#[test]
fn an_append_verifies_only_the_entries_after_the_servers_head() {
    let root = Root::new("audit-head");
    let db = root.join("control.sqlite3");
    let state = test_state(
        root.to_path_buf(),
        db.clone(),
        Arc::new(StandaloneCoreHost),
        ServerLimits::default(),
    );
    for value in 0..3 {
        assert!(append_persistent_audit_event(
            &state,
            "TEST",
            json!({ "value": value })
        ));
    }
    let conn = Connection::open(&db).unwrap();
    // an entry before the head is not re-hashed by an append; the full check finds it
    conn.execute(
        "UPDATE audit_merkle_chain SET payload_json='{\"value\":9}' WHERE sequence=1",
        [],
    )
    .unwrap();
    assert!(append_persistent_audit_event(&state, "AFTER", json!({})));
    assert!(verify_persistent_audit_chain(&conn).is_err());
    // a server that starts on this database verifies the whole chain and refuses to append
    let fresh = test_state(
        root.to_path_buf(),
        db.clone(),
        Arc::new(StandaloneCoreHost),
        ServerLimits::default(),
    );
    assert!(!append_persistent_audit_event(&fresh, "FRESH", json!({})));
    // the head entry itself is checked on every append
    conn.execute(
        "UPDATE audit_merkle_chain SET payload_json='{\"x\":1}' WHERE sequence=(SELECT MAX(sequence) FROM audit_merkle_chain)",
        [],
    )
    .unwrap();
    assert!(!append_persistent_audit_event(
        &state,
        "AFTER_HEAD",
        json!({})
    ));
}

#[test]
fn an_append_reads_one_audit_entry_whatever_the_length_of_the_chain() {
    let root = Root::new("audit-cost");
    let state = test_state(
        root.to_path_buf(),
        root.join("control.sqlite3"),
        Arc::new(StandaloneCoreHost),
        ServerLimits::default(),
    );
    let rows_read_by_an_append = || {
        AUDIT_ROWS_READ.with(|count| count.set(0));
        assert!(append_persistent_audit_event(&state, "TEST", json!({})));
        AUDIT_ROWS_READ.with(std::cell::Cell::get)
    };
    // the first append of a server verifies the chain it finds (here: none)
    assert_eq!(rows_read_by_an_append(), 0);
    let short = rows_read_by_an_append();
    for _ in 0..200 {
        assert!(append_persistent_audit_event(&state, "TEST", json!({})));
    }
    let long = rows_read_by_an_append();
    // only the entry it links to, with 1 entry before it or with 202
    assert_eq!((short, long), (1, 1));
}

#[tokio::test]
async fn a_changed_audit_entry_shows_on_the_audit_route_and_stops_the_next_start() {
    let root = Root::new("audit-tamper");
    let (mut server, state) = control_plane(&root, ADMIN);
    let base = server.url();
    let (status, body) = post(&base, ADMIN, "/api/sessions", json!({})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = get(&base, ADMIN, "/api/audit").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["integrity_valid"], true, "{body}");
    assert_eq!(body["chain"].as_array().unwrap().len(), 2, "{body}");

    // an entry before the server's head changes: appends go on, the audit route reports it
    get_db_conn(&state)
        .unwrap()
        .execute(
            "UPDATE audit_merkle_chain SET payload_json='{\"status\":\"edited\"}' WHERE sequence=1",
            [],
        )
        .unwrap();
    let (status, body) = post(&base, ADMIN, "/api/sessions", json!({})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = get(&base, ADMIN, "/api/audit").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["integrity_valid"], false, "{body}");
    assert!(
        body["integrity_error"]
            .as_str()
            .unwrap()
            .contains("sequence 1"),
        "{body}"
    );
    tokio::task::spawn_blocking(move || server.shutdown(Duration::from_secs(5)))
        .await
        .unwrap();
    drop(state);

    // and no server starts on the database
    let restart = start_control_plane_resolved(
        ControlPlaneConfig {
            host: "127.0.0.1".into(),
            port: 0,
            database_path: root.join("control.sqlite3"),
            workspace: root.to_path_buf(),
            ui_dir: None,
            admin_api_key: ADMIN.into(),
            settings: ControlPlaneSettings::default(),
        },
        ControlPlaneSettings::default().resolve_with(|_| None),
        Arc::new(StandaloneCoreHost),
    );
    match restart {
        Err(ControlPlaneError::Startup(message)) => {
            assert!(message.contains("audit chain"), "{message}")
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a server started on a changed audit chain"),
    }
}

#[tokio::test]
async fn a_request_whose_audit_entry_cannot_be_written_says_so() {
    let root = Root::new("audit-refused");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state.clone());
    let base = server.base.clone();
    let skill = json!({"id": "s1", "name": "one", "prompt": "first"});
    let (status, body) = post(&base, ADMIN, "/api/skills", skill).await;
    assert_eq!(status, 200, "{body}");
    let skill = json!({"id": "s1", "name": "one", "prompt": "second"});
    let (status, body) = post(&base, ADMIN, "/api/skills", skill).await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = get(&base, ADMIN, "/api/skills/s1/revisions").await;
    let revision = body["revisions"][0]["revision_id"]
        .as_str()
        .unwrap()
        .to_string();
    let entries = audit_events(&state, "SKILL_SAVED");
    assert_eq!(entries, 2);
    let spans = [("t1".to_string(), "s1".to_string(), None)];
    let (status, body) = post(&base, ADMIN, INGEST, otlp_spans(&spans)).await;
    assert_eq!(status, 202, "{body}");

    // the audit table takes no more entries
    let conn = get_db_conn(&state).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER audit_full BEFORE INSERT ON audit_merkle_chain
         BEGIN SELECT RAISE(ABORT, 'audit storage is full'); END;",
    )
    .unwrap();

    // a skill is neither saved nor rolled back without its entry
    let skill = json!({"id": "s1", "name": "one", "prompt": "third"});
    let (status, body) = post(&base, ADMIN, "/api/skills", skill).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "Audit storage unavailable");
    let rollback = json!({"revision_id": revision});
    let (status, body) = post(&base, ADMIN, "/api/skills/s1/rollback", rollback).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "Audit storage unavailable");
    assert_eq!(state.skills.read()["s1"].prompt, "second");
    let stored: String = conn
        .query_row(
            "SELECT prompt FROM studio_skills WHERE id='s1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "second");

    // nor is a score added to a trace
    let score = json!({"name": "quality", "value": 1});
    let (status, body) = post(&base, ADMIN, "/api/traces/t1/scores", score).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "Audit storage unavailable");
    let scores: i64 = conn
        .query_row("SELECT COUNT(*) FROM studio_scores", [], |row| row.get(0))
        .unwrap();
    assert_eq!(scores, 0);

    // a session route has acted by the time its entry is written: the caller is told
    let (status, body) = post(&base, ADMIN, "/api/sessions", json!({})).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(
        body["error"],
        "The request was carried out, but its audit entry could not be recorded"
    );
    assert!(body["result"]["session_id"].is_string(), "{body}");
    assert_eq!(audit_events(&state, "SESSION_CREATED"), 0);
    server.stop().await;
}

#[tokio::test]
async fn route_buckets_never_share_a_tenants_bucket() {
    let root = Root::new("buckets");
    let host = RecordingHost::new();
    let mut state = state_with_keys(
        &root,
        host,
        ServerLimits::default(),
        &[
            ("developer-key-acme", "acme", UserRole::Developer),
            ("developer-key-old", "decisions:acme", UserRole::Developer),
            ("developer-key-new", "decide:acme", UserRole::Developer),
        ],
    );
    state.settings.decisions_rate_limit = 1;
    state.tenant_quotas.write().extend([
        ("decisions:acme".to_string(), 1),
        ("decide:acme".to_string(), 1),
    ]);
    let server = Served::start(Arc::new(state));
    let base = &server.base;
    let (status, _) = post(
        base,
        "developer-key-acme",
        "/api/decide",
        decide_body(json!({})),
    )
    .await;
    assert_eq!(status, 200);
    for key in ["developer-key-old", "developer-key-new"] {
        let (status, body) = post(base, key, "/api/policy/test-mask", json!({"text": "x"})).await;
        assert_eq!(status, 200, "{key}: {body}");
    }
    server.stop().await;
}

fn control_plane(root: &Path, admin_key: &str) -> (ServerHandle, Arc<AppState>) {
    start_control_plane_resolved(
        ControlPlaneConfig {
            host: "127.0.0.1".into(),
            port: 0,
            database_path: root.join("control.sqlite3"),
            workspace: root.to_path_buf(),
            ui_dir: None,
            admin_api_key: admin_key.into(),
            settings: ControlPlaneSettings::default(),
        },
        ControlPlaneSettings::default().resolve_with(|_| None),
        Arc::new(StandaloneCoreHost),
    )
    .unwrap()
}

#[tokio::test]
async fn an_admin_key_with_surrounding_whitespace_authenticates_trimmed() {
    let root = Root::new("admin-key");
    let (mut server, state) = control_plane(&root, &format!("  {ADMIN}\n"));
    let (status, body) = get(&server.url(), ADMIN, "/api/status").await;
    assert_eq!(status, 200, "{body}");
    server.shutdown(Duration::from_secs(5));
    drop(state);
    let short = Root::new("admin-key-short");
    let result = start_control_plane_resolved(
        ControlPlaneConfig {
            host: "127.0.0.1".into(),
            port: 0,
            database_path: short.join("control.sqlite3"),
            workspace: short.to_path_buf(),
            ui_dir: None,
            admin_api_key: format!("{}   {}", "a".repeat(16), "b".repeat(15)),
            settings: ControlPlaneSettings::default(),
        },
        ResolvedSettings::default(),
        Arc::new(StandaloneCoreHost),
    );
    assert!(matches!(result, Err(ControlPlaneError::InvalidArgument(_))));
}

/// Read an SSE response until an event of `kind` (at most 20 s).
async fn read_until(response: &mut reqwest::Response, kind: &str) {
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !seen.contains(&format!("event: {kind}\n")) {
        let left = deadline.saturating_duration_since(Instant::now());
        let chunk = tokio::time::timeout(left, response.chunk())
            .await
            .unwrap_or_else(|_| panic!("no '{kind}' event in time: {seen}"))
            .unwrap()
            .unwrap_or_else(|| panic!("stream ended before '{kind}': {seen}"));
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
}

#[tokio::test]
async fn a_closed_mock_session_leaves_no_script_behind_and_a_prompt_takes_eight_mib() {
    let root = Root::new("scripts");
    let (mut server, state) = control_plane(&root, ADMIN);
    let base = server.url();
    let client = client();
    let (status, body) = post(
        &base,
        ADMIN,
        "/api/sessions",
        json!({"options": {"agent": {"provider": "mock", "mock_responses": [{"content": "hi"}]}}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let id = body["session_id"].as_str().unwrap().to_string();
    // a prompt of 2 MiB (a prompt with an image part) is accepted...
    let text = "y".repeat(2 * 1024 * 1024);
    let mut stream = client
        .post(format!("{base}/api/sessions/{id}/prompt"))
        .bearer_auth(ADMIN)
        .json(&json!({ "text": text }))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    read_until(&mut stream, "turn_end").await;
    drop(stream);
    // ...and so is one that is queued, or changes one that waits (here none does)...
    let queue = format!("{base}/api/sessions/{id}/queue");
    let large = json!({"parts": [{"type": "text", "text": text}]});
    for (request, expected) in [
        (client.post(&queue), 200),
        (client.patch(format!("{queue}/gone")), 404),
    ] {
        let sent = request.bearer_auth(ADMIN).json(&large).send().await;
        let sent = sent.unwrap();
        assert_eq!(sent.status(), expected, "{}", sent.text().await.unwrap());
    }
    // ...and refused on every other route (1 MiB), the other session routes included, from the
    // declared length alone
    let address = base.trim_start_matches("http://").to_string();
    for route in [
        "/api/policy/test-mask".to_string(),
        "/api/sessions".to_string(),
        format!("/api/sessions/{id}/load"),
    ] {
        let mut raw = tokio::net::TcpStream::connect(&address).await.unwrap();
        raw.write_all(
            format!(
                "POST {route} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ADMIN}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                2 * 1024 * 1024
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut reply = vec![0_u8; 1024];
        let read = tokio::time::timeout(Duration::from_secs(5), raw.read(&mut reply))
            .await
            .expect("an oversized declared body is refused at once")
            .unwrap();
        let reply = String::from_utf8_lossy(&reply[..read]);
        assert!(reply.starts_with("HTTP/1.1 413"), "{route}: {reply}");
    }
    assert_eq!(state.session_factory.kept_sessions(), 1);
    let response = client
        .delete(format!("{base}/api/sessions/{id}"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(state.session_factory.kept_sessions(), 0);
    server.shutdown(Duration::from_secs(5));
}

/// A host may delete the workspace as soon as the stop returns (on Windows an open file cannot
/// be). SQLite removes the write-ahead log with the last connection, so the log tells.
#[test]
fn shutdown_returns_with_the_session_store_closed() {
    let root = Root::new("store-closed");
    for attempt in 0..20 {
        let (mut server, state) = control_plane(&root, ADMIN);
        // the embedder's `start_control_plane` keeps no state
        drop(state);
        assert!(root
            .join(format!("{}-wal", crate::SESSION_STORE_FILE))
            .exists());
        server.shutdown(Duration::from_secs(5));
        for log in ["-wal", "-shm"] {
            let file = root.join(format!("{}{log}", crate::SESSION_STORE_FILE));
            assert!(
                !file.exists(),
                "the store was still open (attempt {attempt}): {file:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_returns_once_the_live_sessions_are_closed() {
    let root = Root::new("shutdown");
    let (mut server, state) = control_plane(&root, ADMIN);
    let base = server.url();
    let (status, body) = post(
        &base,
        ADMIN,
        "/api/sessions",
        json!({"options": {"agent": {
            "provider": "mock",
            "mock_tools": [{"name": "bash", "delay_ms": 60_000}],
            "mock_responses": [{"tool_calls": [{"id": "c1", "name": "bash", "arguments": {}}]}]
        }}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let id = body["session_id"].as_str().unwrap().to_string();
    let mut stream = client()
        .post(format!("{base}/api/sessions/{id}/prompt"))
        .bearer_auth(ADMIN)
        .json(&json!({"text": "go"}))
        .send()
        .await
        .unwrap();
    read_until(&mut stream, "tool_start").await;
    tokio::task::spawn_blocking(move || server.shutdown(Duration::from_millis(200)))
        .await
        .unwrap();
    drop(stream);
    let store = ish_engine::session::SessionStore::open(&root.join(SESSION_STORE_FILE)).unwrap();
    let events = store.events_after(&id, 0, usize::MAX).unwrap();
    assert_eq!(
        events.last().map(|event| event.kind.as_str()),
        Some("session_closed"),
        "{:?}",
        events.iter().map(|event| &event.kind).collect::<Vec<_>>()
    );
    drop(state);
}

#[test]
fn a_session_turn_gets_the_server_key_only_when_its_prompts_caller_may_use_it() {
    let root = Root::new("session-key");
    let mut settings = ResolvedSettings::default();
    settings
        .provider_api_keys
        .insert("openai".into(), "server-side-secret-key".into());
    let factory =
        ServerSessionFactory::new(root.to_path_buf(), root.join("control.sqlite3"), settings);
    let identity = |tenant: &str, role: UserRole| AuthIdentity {
        key_prefix: String::new(),
        tenant: tenant.into(),
        role,
    };
    let config = std::collections::BTreeMap::new();
    let agent = json!({"provider": "openai"});
    let build = |origin: Option<&Value>| {
        use ish_engine::session::SessionFactory;
        factory
            .build_turn(&ish_engine::session::TurnBuild {
                agent: Some(&agent),
                origin,
                ..ish_engine::session::TurnBuild::new(
                    "s1",
                    ish_data_plane::events::Mode::Auto,
                    &config,
                )
            })
            .map(|_| ())
            .map_err(|error| error.message)
    };
    // a turn nobody is known to have asked for, then one from each kind of caller
    let refused = Err(KeyRefusal::SERVER_KEY_NOT_ALLOWED.to_string());
    assert_eq!(build(None), refused);
    for (auth, allowed) in [
        (identity("default", UserRole::Developer), false),
        (identity("a", UserRole::Auditor), false),
        (identity("other", UserRole::Admin), false),
        (identity("default", UserRole::Admin), true),
        // it follows the message, not the session: the one before was an administrator's
        (identity("default", UserRole::Developer), false),
    ] {
        assert_eq!(may_use_server_key(&auth), allowed, "{}", auth.tenant);
        let outcome = build(Some(&auth.origin()));
        assert_eq!(outcome.is_ok(), allowed, "{}", auth.tenant);
    }
    for unreadable in [json!(null), json!({"tenant": "default"}), json!("Admin")] {
        assert_eq!(build(Some(&unreadable)), refused, "{unreadable}");
    }
    assert_eq!(factory.kept_sessions(), 0);
}

/// A close that passes no route of the server (the idle expiry) drops what the factory keeps.
#[tokio::test]
async fn an_idle_close_drops_what_the_factory_keeps_for_the_session() {
    let root = Root::new("idle-forget");
    let factory = Arc::new(ServerSessionFactory::new(
        root.to_path_buf(),
        root.join("control.sqlite3"),
        ResolvedSettings::default(),
    ));
    let host = ish_engine::session::SessionHost::new(ish_engine::session::SessionHostConfig {
        store: Arc::new(ish_engine::session::SessionStore::open_in_memory().unwrap()),
        factory: factory.clone(),
        jobs: Arc::new(ish_engine::session::NoJobs),
    });
    let session = host
        .start_session(ish_data_plane::events::SessionOptions {
            agent: Some(json!({"provider": "mock"})),
            ..Default::default()
        })
        .await
        .unwrap();
    let text = ish_data_plane::events::ContentPart::Text { text: "hi".into() };
    let mut turn = session.prompt(vec![text]).await.unwrap();
    while turn.next().await.is_some() {}
    drop(turn);
    assert_eq!(factory.kept_sessions(), 1);
    assert!(session.close_if_idle(Duration::ZERO).await);
    assert_eq!(factory.kept_sessions(), 0);
}

/// A server over a database that holds one approval snapshot and one unresolved side effect.
struct ReviewServer {
    root: PathBuf,
    database: PathBuf,
    server: ServerHandle,
}

const REVIEW_ADMIN: &str = "review-test-admin-key-at-least-32-characters";

impl ReviewServer {
    fn start() -> Self {
        let root = std::env::temp_dir().join(format!("ish-review-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("control.sqlite3");
        drop(ish_storage::wal::SqliteWalLogger::new(&database).unwrap());
        let server = spawn_studio_server_with_admin_key(
            "127.0.0.1",
            0,
            database.to_str().unwrap(),
            root.to_str().unwrap(),
            REVIEW_ADMIN,
        )
        .unwrap();
        let this = Self {
            root,
            database,
            server,
        };
        this.sql(
            "INSERT INTO snapshots(snapshot_id,payload_json,updated_at,revision) VALUES('approval-a','{}',1000,1);
             INSERT INTO side_effect_intents(intent_id,idempotency_key,tool_name,capability_tier,status,created_at,updated_at) VALUES('intent-a','idem-a','send','neither','uncertain',1000,1000);",
        );
        this
    }

    fn sql(&self, batch: &str) {
        Connection::open(&self.database)
            .unwrap()
            .execute_batch(batch)
            .unwrap();
    }

    fn text(&self, query: &str) -> String {
        Connection::open(&self.database)
            .unwrap()
            .query_row(query, [], |row| row.get(0))
            .unwrap()
    }

    fn audited(&self, event_type: &str) -> i64 {
        Connection::open(&self.database)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM audit_merkle_chain WHERE event_type=?1",
                [event_type],
                |row| row.get(0),
            )
            .unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> u16 {
        reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}{path}", self.server.port))
            .bearer_auth(REVIEW_ADMIN)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn approve(&self, id: &str) -> u16 {
        self.post(
            &format!("/api/approvals/{id}/resolve"),
            json!({"decision":"approve"}),
        )
        .await
    }

    async fn reconcile(&self, id: &str) -> u16 {
        self.post(&format!("/api/side-effects/{id}/reconcile"), json!({}))
            .await
    }

    async fn revoke(&self, hash: &str) -> u16 {
        reqwest::Client::new()
            .delete(format!(
                "http://127.0.0.1:{}/api/auth/keys/{hash}",
                self.server.port
            ))
            .bearer_auth(REVIEW_ADMIN)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn roll_back(&self, skill: &str, revision: &str) -> u16 {
        self.post(
            &format!("/api/skills/{skill}/rollback"),
            json!({"revision_id":revision}),
        )
        .await
    }

    fn stop(mut self) {
        self.server.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn an_approval_does_not_replace_a_claim_of_a_resume() {
    let review = ReviewServer::start();
    review.sql("INSERT INTO approval_resume_claims(snapshot_id,snapshot_revision,claim_token,status,updated_at) VALUES('approval-a',1,'owner','running',1000)");
    for claimed in ["running", "completed", "uncertain"] {
        review.sql(&format!(
            "UPDATE approval_resume_claims SET status='{claimed}'"
        ));
        assert_eq!(review.approve("approval-a").await, 409, "{claimed}");
        assert_eq!(
            review.text("SELECT status FROM approval_resume_claims"),
            claimed
        );
        assert_eq!(review.text("SELECT payload_json FROM snapshots"), "{}");
    }
    assert_eq!(review.audited("APPROVAL_RESOLVED"), 0);
    review.stop();
}

#[tokio::test]
async fn a_review_that_changes_nothing_leaves_no_audit_record() {
    let review = ReviewServer::start();
    assert_eq!(review.approve("absent").await, 404);
    assert_eq!(review.reconcile("absent").await, 409);
    assert_eq!(review.audited("APPROVAL_RESOLVED"), 0);
    assert_eq!(review.audited("SIDE_EFFECT_RECONCILED"), 0);

    assert_eq!(review.approve("approval-a").await, 200);
    assert_eq!(review.reconcile("intent-a").await, 200);
    assert_eq!(review.reconcile("intent-a").await, 409);
    assert_eq!(review.audited("APPROVAL_RESOLVED"), 1);
    assert_eq!(review.audited("SIDE_EFFECT_RECONCILED"), 1);
    review.stop();
}

#[tokio::test]
async fn a_database_error_is_not_reported_as_missing_or_conflicting() {
    let review = ReviewServer::start();
    review.sql(
        "CREATE TRIGGER no_review BEFORE UPDATE ON snapshots BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER no_reconcile BEFORE UPDATE ON side_effect_intents BEGIN SELECT RAISE(ABORT,'refused'); END;
         INSERT INTO issued_api_keys(key_hash,tenant,role,name,created_at) VALUES('aaaaaaaaaaaaaaaa','acme','auditor','k',1000);
         CREATE TRIGGER no_revoke BEFORE DELETE ON issued_api_keys BEGIN SELECT RAISE(ABORT,'refused'); END;",
    );
    assert_eq!(review.approve("approval-a").await, 500);
    assert_eq!(review.reconcile("intent-a").await, 500);
    let revoke = reqwest::Client::new()
        .delete(format!(
            "http://127.0.0.1:{}/api/auth/keys/aaaaaaaaaaaaaaaa",
            review.server.port
        ))
        .bearer_auth(REVIEW_ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status().as_u16(), 500);
    assert_eq!(review.audited("APPROVAL_RESOLVED"), 0);
    assert_eq!(review.audited("SIDE_EFFECT_RECONCILED"), 0);
    review.stop();
}

#[tokio::test]
async fn a_review_whose_audit_record_cannot_be_written_is_not_made() {
    let review = ReviewServer::start();
    review.sql("CREATE TRIGGER no_audit BEFORE INSERT ON audit_merkle_chain BEGIN SELECT RAISE(ABORT,'refused'); END");
    assert_eq!(review.approve("approval-a").await, 500);
    assert_eq!(review.reconcile("intent-a").await, 500);
    assert_eq!(review.text("SELECT payload_json FROM snapshots"), "{}");
    assert_eq!(
        review.text("SELECT status FROM side_effect_intents"),
        "uncertain"
    );
    review.stop();
}

#[tokio::test]
async fn a_revocation_or_rollback_that_fails_leaves_no_audit_record() {
    let review = ReviewServer::start();
    // The rollback's revision exists; neither its change nor the revocation can be made.
    review.sql(
        "INSERT INTO studio_skills(id,name,version,description,prompt) VALUES('s','n','2','d','now');
         INSERT INTO studio_skill_revisions(revision_id,skill_id,name,version,description,prompt,created_at) VALUES('r','s','n','1','d','before',1000);
         INSERT INTO issued_api_keys(key_hash,tenant,role,name,created_at) VALUES('aaaaaaaaaaaaaaaa','acme','auditor','k',1000);
         CREATE TRIGGER no_revoke BEFORE DELETE ON issued_api_keys BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER no_insert BEFORE INSERT ON studio_skills BEGIN SELECT RAISE(ABORT,'refused'); END;",
    );
    assert_eq!(review.revoke("aaaaaaaaaaaaaaaa").await, 500);
    assert_eq!(review.roll_back("s", "r").await, 500);
    assert_eq!(review.text("SELECT prompt FROM studio_skills"), "now");
    assert_eq!(review.revoke("bbbbbbbbbbbbbbbb").await, 404);
    assert_eq!(review.roll_back("s", "absent").await, 404);
    assert_eq!(review.audited("API_KEY_REVOKED"), 0);
    assert_eq!(review.audited("SKILL_ROLLED_BACK"), 0);

    review.sql("DROP TRIGGER no_revoke; DROP TRIGGER no_insert;");
    assert_eq!(review.revoke("aaaaaaaaaaaaaaaa").await, 200);
    assert_eq!(review.roll_back("s", "r").await, 200);
    assert_eq!(review.text("SELECT prompt FROM studio_skills"), "before");
    assert_eq!(review.audited("API_KEY_REVOKED"), 1);
    assert_eq!(review.audited("SKILL_ROLLED_BACK"), 1);
    review.stop();
}

#[tokio::test]
async fn ingested_spans_are_stored_without_their_secrets() {
    const KEY: &str = "sk-abcdefghij0123456789ABCDEFGHIJ";
    const OWN: &str = "the-servers-own-provider-key";
    let root = Root::new("ingest-secrets");
    let mut state = state_with_keys(&root, RecordingHost::new(), ServerLimits::default(), &[]);
    state
        .settings
        .provider_api_keys
        .insert("openai".into(), OWN.into());
    let state = Arc::new(state);
    let server = Served::start(state.clone());
    let attribute = |key: &str, value: String| json!({"key": key, "value": {"stringValue": value}});
    let body = json!({"resourceSpans": [{
        "resource": {"attributes": [attribute("service.name", format!("agent {KEY}"))]},
        "scopeSpans": [{"spans": [{
            "traceId": "t", "spanId": "s", "name": format!("call {KEY}"),
            "attributes": [
                attribute("gen_ai.prompt", format!("use {KEY}")),
                attribute("gen_ai.completion", format!("used {OWN}")),
                attribute("http.header", format!("Bearer {KEY}")),
                attribute("gen_ai.request.model", OWN.to_string()),
                {"key": format!("ish.score.{KEY}"), "value": {"doubleValue": 1.0}},
            ],
        }]}],
    }]});
    let (status, reply) = post(&server.base, ADMIN, "/api/otel/v1/traces", body).await;
    assert_eq!(status, 202, "{reply}");
    let conn = get_db_conn(&state).unwrap();
    for sql in [
        "SELECT agent_name || '|' || input_prompt FROM traces",
        "SELECT name || '|' || input || '|' || output || '|' || output_json FROM spans",
        "SELECT name FROM studio_scores",
    ] {
        let stored: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
        assert!(!stored.contains(KEY) && !stored.contains(OWN), "{stored}");
        assert!(stored.contains("[redacted]"), "{stored}");
    }
    server.stop().await;
}

#[tokio::test]
async fn a_change_the_database_refuses_is_an_error_with_no_audit_entry() {
    let root = Root::new("refused-changes");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state.clone());
    let base = &server.base;
    let saved = post(
        base,
        ADMIN,
        "/api/skills",
        json!({"id": "s1", "prompt": "p"}),
    )
    .await;
    assert_eq!(saved.0, 200, "{saved:?}");
    let written = post(
        base,
        ADMIN,
        "/api/blackboard",
        json!({"key": "k", "value": 1}),
    )
    .await;
    assert_eq!(written.0, 200, "{written:?}");
    let conn = get_db_conn(&state).unwrap();
    conn.execute_batch(
        "INSERT INTO traces(trace_id) VALUES('t');
         CREATE TRIGGER r1 BEFORE DELETE ON studio_skills BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r2 BEFORE DELETE ON studio_blackboard BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r3 BEFORE UPDATE ON studio_blackboard BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r4 BEFORE INSERT ON studio_skill_revisions BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r5 BEFORE INSERT ON studio_skills BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r6 BEFORE INSERT ON tenant_quotas BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r7 BEFORE INSERT ON issued_api_keys BEGIN SELECT RAISE(ABORT,'refused'); END;
         CREATE TRIGGER r8 BEFORE INSERT ON studio_scores BEGIN SELECT RAISE(ABORT,'refused'); END;",
    )
    .unwrap();
    let entries = || count(&state, "SELECT COUNT(*) FROM audit_merkle_chain");
    let before = entries();
    for path in ["/api/skills/s1", "/api/blackboard?key=k"] {
        let status = client()
            .delete(format!("{base}{path}"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 500, "{path}");
    }
    for (path, body) in [
        ("/api/skills", json!({"id": "s1", "prompt": "q"})),
        ("/api/skills", json!({"id": "s2", "prompt": "q"})),
        ("/api/skills/commit", json!({"id": "s1", "content": "q"})),
        ("/api/blackboard", json!({"key": "k", "value": 2})),
        (
            "/api/tenants/quotas",
            json!({"tenant": "a", "req_per_min": 5}),
        ),
        ("/api/auth/keys", json!({"tenant": "a"})),
        ("/api/traces/t/scores", json!({"name": "n", "value": 1})),
    ] {
        let (status, reply) = post(base, ADMIN, path, body).await;
        assert_eq!(status, 500, "{path}: {reply}");
    }
    assert_eq!(entries(), before);
    assert_eq!(state.skills.read()["s1"].prompt, "p");
    assert_eq!(state.blackboard.read()["k"].revision, 1);
    server.stop().await;
}

#[test]
fn a_schema_change_that_fails_stops_the_start_and_is_not_recorded_as_done() {
    let root = Root::new("failed-schema");
    let database = root.join("control.sqlite3");
    // A table of another program's: an index of the server's cannot be made on it.
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch("CREATE TABLE traces(trace_id TEXT PRIMARY KEY)")
        .unwrap();
    let started = spawn_studio_server_with_admin_key(
        "127.0.0.1",
        0,
        database.to_str().unwrap(),
        root.to_str().unwrap(),
        ADMIN,
    );
    let error = started.map(|_| ()).expect_err("the server does not start");
    assert!(error.to_string().contains("start_time"), "{error}");
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tables, ["traces"], "nothing of the change is kept");
}

#[tokio::test]
async fn a_request_does_not_run_the_schema_statements() {
    let root = Root::new("schema-once");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state.clone());
    let base = &server.base;
    get(base, ADMIN, "/api/traces").await;
    let conn = get_db_conn(&state).unwrap();
    conn.execute_batch("DROP INDEX idx_traces_tenant").unwrap();
    for path in [
        "/api/traces",
        "/api/traces/t",
        "/api/analytics",
        "/api/audit",
    ] {
        get(base, ADMIN, path).await;
    }
    post(
        base,
        ADMIN,
        "/api/blackboard",
        json!({"key": "k", "value": 1}),
    )
    .await;
    post(
        base,
        ADMIN,
        "/api/otel/v1/traces",
        otlp("t", "s", "n", 0, 1),
    )
    .await;
    let index = "SELECT COUNT(*) FROM sqlite_master WHERE name='idx_traces_tenant'";
    assert_eq!(count(&state, index), 0);
    server.stop().await;
}

#[tokio::test]
async fn a_list_that_cannot_be_read_is_an_error_and_a_long_one_is_cut() {
    let root = Root::new("lists");
    let database = root.join("control.sqlite3");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state.clone());
    let base = &server.base;
    let lists = [
        ("/api/workflows", "steps"),
        ("/api/checkpoints", "checkpoints"),
        ("/api/side-effects", "intents"),
        ("/api/evaluations", "runs"),
        ("/api/approvals", "approvals"),
    ];
    // no run has written the database: it has none of the run log's tables
    for (path, member) in lists {
        let (status, body) = get(base, ADMIN, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(body[member], json!([]), "{path}");
    }
    drop(ish_storage::wal::SqliteWalLogger::new(&database).unwrap());
    let conn = get_db_conn(&state).unwrap();
    let many = |insert: &str| {
        let sql = format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<={MAX_LISTED_ROWS}) {insert} FROM n"
        );
        conn.execute_batch(&sql).unwrap();
    };
    many("INSERT INTO step_snapshots(snapshot_id,workflow_id,step_name,created_at) SELECT i,'w','s',i");
    many("INSERT INTO runner_checkpoints(run_id,revision,sequence,status,state_json,state_sha256,updated_at) SELECT i,1,1,'ready','{}','h',i");
    many("INSERT INTO side_effect_intents(intent_id,created_at) SELECT i,i");
    many("INSERT INTO evaluation_runs(run_id,artifact_json,input_sha256,report_sha256,total,passed,failed,created_at) SELECT i,'{}','a','b',1,1,0,i");
    many("INSERT INTO snapshots(snapshot_id,payload_json,updated_at) SELECT i,'{}',i");
    for (path, member) in lists {
        let (status, body) = get(base, ADMIN, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(
            body[member].as_array().unwrap().len(),
            MAX_LISTED_ROWS,
            "{path}"
        );
        assert_eq!(body["truncated"], true, "{path}");
    }
    conn.execute_batch(
        "ALTER TABLE step_snapshots RENAME COLUMN step_name TO gone;
         UPDATE runner_checkpoints SET revision='x';
         UPDATE side_effect_intents SET created_at='x';
         UPDATE evaluation_runs SET total='x';
         UPDATE snapshots SET updated_at='x';
         INSERT INTO issued_api_keys VALUES('h','a','developer','k','x');
         INSERT INTO studio_skill_revisions VALUES('r','s','n','v','d','p','x');",
    )
    .unwrap();
    let others = [("/api/auth/keys", ""), ("/api/skills/s/revisions", "")];
    for (path, _) in lists.into_iter().chain(others) {
        let (status, body) = get(base, ADMIN, path).await;
        assert_eq!(status, 500, "{path}: {body}");
    }
    server.stop().await;
}

#[test]
fn stored_state_that_cannot_be_read_stops_the_start() {
    for (name, row) in [
        ("quota", "INSERT INTO tenant_quotas VALUES('a','x',0)"),
        (
            "key",
            "INSERT INTO issued_api_keys VALUES(x'00','a','developer','k',0)",
        ),
        (
            "entry",
            "INSERT INTO studio_blackboard VALUES('k','a','p','x',0)",
        ),
    ] {
        let root = Root::new(name);
        let database = root.join("control.sqlite3");
        let start = || {
            spawn_studio_server_with_admin_key(
                "127.0.0.1",
                0,
                database.to_str().unwrap(),
                root.to_str().unwrap(),
                ADMIN,
            )
        };
        start().unwrap().stop();
        Connection::open(&database)
            .unwrap()
            .execute_batch(row)
            .unwrap();
        assert!(start().is_err(), "{name}");
    }
}

#[tokio::test]
async fn a_failed_span_fails_its_trace_whenever_it_arrives() {
    let root = Root::new("trace-status");
    let state = trace_state(&root, roomy_ingest());
    let server = Served::start(state.clone());
    let span = |trace: &str, span: &str, code: u8| {
        let mut request = otlp(trace, span, "x", 0, 1);
        request["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["status"] = json!({"code": code});
        request
    };
    conn_run(
        &state,
        "INSERT INTO traces(trace_id,status) VALUES('own','completed')",
    );
    // the administrator may add to a trace of the server's own run, whose status stays
    for (key, trace, id, code) in [
        ("developer-key-a", "t", "s1", 1),
        ("developer-key-a", "t", "s2", 2),
        ("developer-key-a", "t", "s3", 1),
        (ADMIN, "own", "s4", 2),
    ] {
        let (status, body) = post(&server.base, key, INGEST, span(trace, id, code)).await;
        assert_eq!(
            (status, &body["spans_ingested"]),
            (202, &json!(1)),
            "{body}"
        );
    }
    let failed = "SELECT COUNT(*) FROM traces WHERE status=";
    assert_eq!(
        count(&state, &format!("{failed}'error' AND trace_id='t'")),
        1
    );
    assert_eq!(
        count(&state, &format!("{failed}'completed' AND trace_id='own'")),
        1
    );
    server.stop().await;
}

fn conn_run(state: &AppState, sql: &str) {
    get_db_conn(state).unwrap().execute_batch(sql).unwrap();
}

#[test]
fn a_database_keyed_by_span_id_alone_keeps_its_spans_and_takes_the_id_in_another_trace() {
    let root = Root::new("span-key");
    let database = root.join("control.sqlite3");
    drop(ish_storage::wal::SqliteWalLogger::new(&database).unwrap());
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch("INSERT INTO spans(span_id,trace_id,name) VALUES('s','t1','kept')")
        .unwrap();
    spawn_studio_server_with_admin_key(
        "127.0.0.1",
        0,
        database.to_str().unwrap(),
        root.to_str().unwrap(),
        ADMIN,
    )
    .unwrap()
    .stop();
    conn.execute_batch("INSERT INTO spans(span_id,trace_id,name) VALUES('s','t2','other')")
        .unwrap();
    let names: String = conn
        .query_row("SELECT group_concat(name) FROM spans", [], |row| row.get(0))
        .unwrap();
    assert_eq!(names, "kept,other");
}

#[test]
fn a_turn_without_its_run_log_says_so() {
    use ish_engine::session::{SessionFactory, TurnBuild};
    let root = Root::new("no-run-log");
    // a folder where the database file should be
    let factory = ServerSessionFactory::new(
        root.to_path_buf(),
        root.to_path_buf(),
        ResolvedSettings::default(),
    );
    let config = std::collections::BTreeMap::new();
    let agent = json!({"provider": "mock"});
    let turn = factory
        .build_turn(&TurnBuild {
            agent: Some(&agent),
            ..TurnBuild::new("s", ish_data_plane::events::Mode::Auto, &config)
        })
        .unwrap();
    assert!(turn.config.wal_logger.is_none());
    let codes: Vec<_> = turn
        .config
        .startup_warnings
        .iter()
        .map(|w| w.code.as_str())
        .collect();
    assert_eq!(codes, ["run_log_unavailable"]);
}

#[cfg(unix)]
#[test]
fn skill_discovery_follows_no_link_and_keeps_a_changed_skill() {
    let root = Root::new("discovery");
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    for folder in [
        workspace.join("edited"),
        workspace.join("untouched"),
        workspace.join("linked-file"),
        outside.clone(),
    ] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let write = |folder: &str, text: &str| {
        std::fs::write(workspace.join(folder).join("SKILL.md"), text).unwrap();
    };
    write("edited", "first");
    write("untouched", "first");
    std::fs::write(outside.join("SKILL.md"), "not the workspace's").unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join("linked-folder")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("SKILL.md"),
        workspace.join("linked-file").join("SKILL.md"),
    )
    .unwrap();
    let database = root.join("control.sqlite3");
    let start = || {
        spawn_studio_server_with_admin_key(
            "127.0.0.1",
            0,
            database.to_str().unwrap(),
            workspace.to_str().unwrap(),
            ADMIN,
        )
        .unwrap()
        .stop();
    };
    start();
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch("UPDATE studio_skills SET prompt='mine', version='v2' WHERE id='edited'")
        .unwrap();
    write("edited", "second");
    write("untouched", "second");
    start();
    let stored: String = conn
        .query_row(
            "SELECT group_concat(id||'='||prompt) FROM (SELECT * FROM studio_skills ORDER BY id)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "edited=mine,untouched=second");
}

#[tokio::test]
async fn a_session_request_body_is_parsed_once() {
    let root = Root::new("parsed-once");
    let state = trace_state(&root, ServerLimits::default());
    let auth = AuthIdentity {
        key_prefix: String::new(),
        tenant: "default".into(),
        role: UserRole::Admin,
    };
    let body = json!({"option_id": ish_data_plane::events::PermissionOption::ALLOW_PROJECT});
    let before = sessions::BODIES_READ.get();
    // answered on this thread, the runtime's only one, also where it runs as a task of its own
    let answered = sessions::handle(
        &state,
        &auth,
        &Method::POST,
        "/api/sessions/absent/permissions/request",
        "",
        &HeaderMap::new(),
        body.to_string().into_bytes(),
    )
    .await;
    assert!(answered.is_some());
    assert_eq!(sessions::BODIES_READ.get() - before, 1);
}

/// Start a server on `workspace` and stop it again: its warnings' codes. A start that takes a
/// minute fails the test instead of holding it.
#[cfg(unix)]
fn start_warnings(root: &Root, workspace: PathBuf) -> Vec<String> {
    let database = root.join("control.sqlite3");
    let (started, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut server = spawn_studio_server_with_admin_key(
            "127.0.0.1",
            0,
            database.to_str().unwrap(),
            workspace.to_str().unwrap(),
            ADMIN,
        )
        .unwrap();
        let codes = server.warnings().iter().map(|w| w.code.clone()).collect();
        server.stop();
        let _ = started.send(codes);
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the server starts")
}

#[cfg(unix)]
#[test]
fn links_in_the_workspace_do_not_hold_up_the_start() {
    let root = Root::new("link-cycle");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    // followed, these two make a tree of 2^40 paths
    std::os::unix::fs::symlink(".", workspace.join("a")).unwrap();
    std::os::unix::fs::symlink(".", workspace.join("b")).unwrap();
    let codes = start_warnings(&root, workspace);
    assert!(
        !codes
            .iter()
            .any(|code| code == "skill_discovery_incomplete"),
        "{codes:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_skill_link_out_of_the_workspace_is_warned_about() {
    let root = Root::new("skill-link");
    let skill = |folder: PathBuf| {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), "text").unwrap();
    };
    let workspace = root.join("workspace");
    skill(workspace.join("own"));
    skill(root.join("elsewhere").join("far"));
    skill(root.join("library").join("one"));
    let link = |from: &str, to: PathBuf| std::os::unix::fs::symlink(to, workspace.join(from));
    link("far", root.join("elsewhere").join("far")).unwrap();
    link("borrowed", root.join("library")).unwrap();
    link("again", workspace.join("own")).unwrap();
    link("nothing", root.join("gone")).unwrap();
    let mut state = state_with_keys(&root, RecordingHost::new(), ServerLimits::default(), &[]);
    state.workspace = workspace.clone();
    let mut said: Vec<_> = discover_workspace_skills(&state)
        .unwrap()
        .into_iter()
        .map(|warning| (warning.code, warning.message))
        .collect();
    said.sort();
    let expected = ["borrowed", "far"].map(|name| {
        let path = workspace.join(name);
        let message = format!(
            "skill '{}' is not loaded: it is a link that leads out of the workspace",
            path.display()
        );
        ("skill_not_loaded".to_string(), message)
    });
    assert_eq!(said, expected);
}

#[test]
fn a_skill_of_the_workspace_that_is_too_large_is_left_out_with_a_warning() {
    let root = Root::new("skill-large");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("large")).unwrap();
    let most = ish_context::skills::MAX_SKILL_MANIFEST_BYTES;
    std::fs::write(workspace.join("large/SKILL.md"), "a".repeat(most + 1)).unwrap();
    let mut state = state_with_keys(&root, RecordingHost::new(), ServerLimits::default(), &[]);
    state.workspace = workspace.clone();
    let said = discover_workspace_skills(&state).unwrap();
    // Joined part by part: the message shows the separator of the system.
    let path = workspace.join("large").join("SKILL.md");
    let message = format!(
        "skill '{}' is not loaded: it is larger than {most} bytes",
        path.display()
    );
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].code, "skill_not_loaded");
    assert_eq!(said[0].message, message);
    assert!(state.skills.read().is_empty());
}

#[test]
fn the_search_for_skills_is_bounded_in_depth_and_folders() {
    let search = |root: &Root, limits: ServerLimits| {
        let state = state_with_keys(root, RecordingHost::new(), limits, &[]);
        let warning = discover_workspace_skills(&state).unwrap();
        let mut ids: Vec<_> = state.skills.read().keys().cloned().collect();
        ids.sort();
        (warning.into_iter().next().map(|warning| warning.code), ids)
    };
    let skill = |folder: PathBuf| {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), "text").unwrap();
    };
    let cut = Some("skill_discovery_incomplete".to_string());

    let root = Root::new("skill-depth");
    skill(root.join("one").join("two"));
    skill(root.join("one").join("two").join("three"));
    let limits = ServerLimits {
        max_skill_depth: 2,
        ..ServerLimits::default()
    };
    assert_eq!(
        search(&root, limits),
        (cut.clone(), vec!["two".to_string()])
    );

    // breadth first: what is near the workspace is found before the bound is reached
    let root = Root::new("skill-folders");
    skill(root.join("near"));
    skill(root.join("near").join("far"));
    let limits = ServerLimits {
        max_skill_folders: 2,
        ..ServerLimits::default()
    };
    assert_eq!(search(&root, limits), (cut, vec!["near".to_string()]));
    let all = vec!["far".to_string(), "near".to_string()];
    assert_eq!(search(&root, ServerLimits::default()), (None, all));
}

#[tokio::test]
async fn a_database_that_cannot_be_read_is_an_error_on_every_read() {
    let root = Root::new("unreadable");
    let mut state = state_with_keys(&root, RecordingHost::new(), ServerLimits::default(), &[]);
    // a folder is not a database file
    state.db_path = root.to_path_buf();
    let server = Served::start(Arc::new(state));
    for path in [
        "/api/status",
        "/api/skills/s/revisions",
        "/api/workflows",
        "/api/checkpoints",
        "/api/side-effects",
        "/api/evaluations",
        "/api/approvals",
    ] {
        let (status, body) = get(&server.base, ADMIN, path).await;
        assert_eq!(status, 500, "{path}: {body}");
    }
    server.stop().await;
}

/// One span of `trace` with `attributes`, sent by a resource with `resource`.
fn otlp_one(trace: &str, resource: Value, attributes: Value) -> Value {
    json!({"resourceSpans": [{"resource": {"attributes": resource}, "scopeSpans": [{"spans": [
        {"traceId": trace, "spanId": format!("{trace}-s"), "name": "n", "attributes": attributes,
         "startTimeUnixNano": "0", "endTimeUnixNano": "1"}
    ]}]}]})
}

fn otlp_text(key: &str, value: &str) -> Value {
    json!({"key": key, "value": {"stringValue": value}})
}

#[tokio::test]
async fn an_ingest_request_over_its_masking_budget_holds_up_no_other_tenant() {
    let root = Root::new("ingest-mask-budget");
    let limits = ServerLimits {
        ingest_mask_steps: 100_000,
        ..roomy_ingest()
    };
    let state = trace_state(&root, limits);
    let server = Served::start(state.clone());
    let first = [("t0".to_string(), "s0".to_string(), None)];
    let (status, body) = post(&server.base, "developer-key-a", INGEST, otlp_spans(&first)).await;
    assert_eq!(status, 202, "{body}");
    // every database read thread is busy: reading a request needs none of them
    let (open, closed) = std::sync::mpsc::channel::<()>();
    let closed = Arc::new(parking_lot::Mutex::new(closed));
    for _ in 0..64 {
        let closed = closed.clone();
        // ends when `open` is dropped
        drop(state.db.run(false, move || closed.lock().recv().is_err()));
    }
    let assignments: String = (0..5_000)
        .map(|at| format!("token=\"a{at:07}\" "))
        .collect();
    let big = otlp_one(
        "t-big",
        json!([]),
        json!([otlp_text("gen_ai.prompt", &assignments)]),
    );
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        post(&server.base, "developer-key-a", INGEST, big),
    )
    .await;
    let (status, body) = answer.expect("read without a database thread");
    assert_eq!(status, 503, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("nothing was stored"));
    let small = [("t1".to_string(), "s1".to_string(), None)];
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        post(&server.base, "developer-key-b", INGEST, otlp_spans(&small)),
    )
    .await;
    let (status, body) = answer.expect("stored without a database read thread");
    assert_eq!(status, 202, "{body}");
    drop(open);
    assert_eq!(count(&state, "SELECT COUNT(*) FROM traces"), 2);
    server.stop().await;
}

#[tokio::test]
async fn a_trace_is_named_by_its_service_name_wherever_it_stands() {
    let root = Root::new("ingest-service-name");
    let state = trace_state(&root, roomy_ingest());
    let server = Served::start(state.clone());
    let other = otlp_text("telemetry.sdk.name", "opentelemetry");
    for (trace, resource, agent) in [
        (
            "second",
            json!([other, otlp_text("service.name", "billing")]),
            "billing",
        ),
        ("none", json!([other]), "otel"),
    ] {
        let request = otlp_one(trace, resource, json!([]));
        let (status, body) = post(&server.base, "developer-key-a", INGEST, request).await;
        assert_eq!(status, 202, "{body}");
        let stored: String = get_db_conn(&state)
            .unwrap()
            .query_row(
                "SELECT agent_name FROM traces WHERE trace_id LIKE ?1",
                [format!("%{trace}")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, agent, "{trace}");
    }
    server.stop().await;
}

#[tokio::test]
async fn every_cost_figure_reads_a_span_the_same_way() {
    let root = Root::new("span-cost");
    let state = trace_state(&root, roomy_ingest());
    let server = Served::start(state.clone());
    let request = otlp_one("costed", json!([]), json!([]));
    let (status, body) = post(&server.base, "developer-key-a", INGEST, request).await;
    assert_eq!(status, 202, "{body}");
    for (column, output) in [
        ("0.5", "{}"),
        ("NULL", r#"{"estimated_cost_usd":0.5}"#),
        ("NULL", r#"{"usage":{"estimated_cost_usd":0.5}}"#),
    ] {
        get_db_conn(&state)
            .unwrap()
            .execute(
                &format!("UPDATE spans SET cost_usd={column}, output_json=?1"),
                [output],
            )
            .unwrap();
        let read = |path: &'static str| get(&server.base, ADMIN, path);
        let (status, analytics) = read("/api/analytics").await;
        assert_eq!(status, 200, "{analytics}");
        let (status, evaluations) = read("/api/evaluations").await;
        assert_eq!(status, 200, "{evaluations}");
        let (status, traces) = read("/api/traces").await;
        assert_eq!(status, 200, "{traces}");
        let shown = [
            &analytics["total_cost_usd"],
            &analytics["models"][0]["cost_usd"],
            &analytics["agents"][0]["cost_usd"],
            &evaluations["agent_metrics"][0]["mean_cost_usd"],
            &traces["traces"][0]["estimated_cost_usd"],
        ];
        assert_eq!(shown, [&json!(0.5); 5], "{column} {output}");
    }
    server.stop().await;
}

#[tokio::test]
async fn a_chat_refused_for_its_skill_records_nothing() {
    let root = Root::new("chat-skill");
    let state = trace_state(&root, ServerLimits::default());
    let server = Served::start(state.clone());
    let request = json!({"message": "hi", "provider": "openai", "api_key": "caller-own-key",
                         "skill_id": "no-such-skill"});
    let (status, body) = post(&server.base, ADMIN, "/api/chat", request).await;
    assert_eq!(status, 404, "{body}");
    let rows: i64 = get_db_conn(&state)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='studio_trace_sessions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if rows > 0 {
        assert_eq!(
            count(&state, "SELECT COUNT(*) FROM studio_trace_sessions"),
            0
        );
    }
    server.stop().await;
}

/// Every route of this server that reads a body as a JSON object. A new one is added here: the
/// count below fails until it is.
const BODY_ROUTES: &[(&str, &str)] = &[
    ("POST", "/api/decide"),
    ("POST", "/api/chat"),
    ("POST", "/api/skills"),
    ("PUT", "/api/skills/x"),
    ("POST", "/api/skills/x/rollback"),
    ("POST", "/api/skills/commit"),
    ("POST", "/api/tenants/quotas"),
    ("POST", "/api/auth/keys"),
    ("POST", "/api/traces/x/scores"),
    ("POST", "/api/blackboard"),
    ("POST", "/api/policy/test-mask"),
    ("POST", "/api/side-effects/x/reconcile"),
    ("POST", "/api/approvals/x/resolve"),
];

#[tokio::test]
async fn every_route_that_reads_a_body_refuses_a_member_it_does_not_declare() {
    // one read of the body in the source per entry of the list; `PUT /api/skills/{id}` shares its
    // read with `POST /api/skills`
    let source = include_str!("lib.rs");
    let reads =
        source.matches("body.object(&[").count() + source.matches("body.coded_members(").count();
    assert_eq!(
        reads,
        BODY_ROUTES.len() - 1,
        "a route that reads a body is not in BODY_ROUTES"
    );
    assert_eq!(
        source.matches("body.otlp()").count(),
        1,
        "only OTLP ingest is left open"
    );
    assert_eq!(
        source.matches("body.session()").count(),
        1,
        "only the session routes, whose reader checks the members, take the bytes"
    );

    let root = Root::new("body-members");
    let host = RecordingHost::new();
    let state = Arc::new(state_with_keys(
        &root,
        host.clone(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state);
    for (method, path) in BODY_ROUTES {
        let send = |body: &'static str| {
            client()
                .request(method.parse().unwrap(), format!("{}{path}", server.base))
                .bearer_auth(ADMIN)
                .header("content-type", "application/json")
                .body(body)
                .send()
        };
        let response = send(r#"{"zz_undeclared": 1}"#).await.unwrap();
        assert_eq!(response.status().as_u16(), 400, "{method} {path}");
        let reply: Value = response.json().await.unwrap();
        let error = reply["error"].as_str().unwrap();
        assert!(
            error.starts_with("unknown option 'zz_undeclared'; options are ["),
            "{method} {path}: {reply}"
        );
        if matches!(*path, "/api/decide" | "/api/chat") {
            assert_eq!(
                reply["code"], "invalid_argument",
                "{method} {path}: {reply}"
            );
        }
        for (body, says) in [
            ("", "Invalid JSON body"),
            ("{", "Invalid JSON body"),
            ("[]", "Request body must be a JSON object"),
        ] {
            let response = send(body).await.unwrap();
            assert_eq!(response.status().as_u16(), 400, "{method} {path} {body:?}");
            let reply: Value = response.json().await.unwrap();
            assert_eq!(reply["error"], says, "{method} {path} {body:?}");
        }
    }
    assert_eq!(host.calls(), 0, "nothing refused reaches the core");
    server.stop().await;
}

/// What Studio sends beside the members a route acts on is declared, and so not refused.
#[tokio::test]
async fn the_members_studio_sends_are_declared() {
    let root = Root::new("body-studio");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state);
    for (path, body) in [
        (
            "/api/policy/test-mask",
            json!({"text": "t", "patterns": []}),
        ),
        (
            "/api/blackboard",
            json!({"key": "k", "value": 1, "author": "a", "expected_rev": 0}),
        ),
        (
            "/api/skills",
            json!({"id": "s", "name": "n", "description": "d", "prompt": "p"}),
        ),
    ] {
        let (status, reply) = post(&server.base, ADMIN, path, body).await;
        assert_eq!(status, 200, "{path}: {reply}");
    }
    let (status, reply) = post(
        &server.base,
        ADMIN,
        "/api/traces/none/scores",
        json!({"name": "q", "value": 1, "comment": "c", "source": "studio"}),
    )
    .await;
    assert_eq!(status, 404, "{reply}");
    let (status, reply) = post(
        &server.base,
        ADMIN,
        "/api/traces/none/scores",
        json!({"name": "q", "value": 1, "source": 1}),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert_eq!(reply["error"], "source must be a string");
    // the route masks with its own rules: it takes none of the caller's
    for patterns in [json!(["a"]), json!("a"), json!({}), json!(1)] {
        let asked = json!({"text": "t", "patterns": patterns});
        let (status, reply) = post(&server.base, ADMIN, "/api/policy/test-mask", asked).await;
        assert_eq!(status, 400, "{patterns}: {reply}");
        assert_eq!(
            reply["error"],
            "`patterns` is not supported: the text is masked with the server's own rules"
        );
    }
    for asked in [json!({"text": "t"}), json!({"text": "t", "patterns": null})] {
        let (status, reply) = post(&server.base, ADMIN, "/api/policy/test-mask", asked).await;
        assert_eq!(status, 200, "{reply}");
    }
    server.stop().await;
}

/// The session routes read their bodies in ish-engine, which refuses a stray member in the same words.
#[tokio::test]
async fn every_session_route_that_reads_a_body_refuses_a_member_it_does_not_declare() {
    let root = Root::new("body-session");
    let state = Arc::new(state_with_keys(
        &root,
        RecordingHost::new(),
        ServerLimits::default(),
        &[],
    ));
    let server = Served::start(state);
    let (status, made) = post(&server.base, ADMIN, "/api/sessions", json!({})).await;
    assert_eq!(status, 200, "{made}");
    let session = format!("/api/sessions/{}", made["session_id"].as_str().unwrap());
    // (method, path below the session or a whole one, the members the route requires first)
    for (method, path, mut body) in [
        ("POST", "/api/sessions", json!({})),
        ("POST", "/api/sessions/search", json!({})),
        ("POST", "prompt", json!({})),
        ("POST", "load", json!({})),
        ("POST", "permissions/r", json!({})),
        ("PUT", "mode", json!({})),
        ("PATCH", "config", json!({})),
        ("POST", "queue", json!({})),
        ("POST", "queue/resume", json!({})),
        ("PATCH", "queue/m", json!({})),
        ("POST", "questions/r", json!({})),
        ("POST", "plans/r", json!({})),
        ("PUT", "trust", json!({})),
        ("POST", "folders", json!({"path": "p"})),
        ("POST", "folders/remove", json!({"path": "p"})),
        ("POST", "checkpoints/clear_files", json!({})),
        ("POST", "checkpoints/c/preview", json!({})),
        ("POST", "checkpoints/c/restore", json!({})),
        ("PUT", "title", json!({"title": "t"})),
        ("POST", "fork", json!({})),
        ("POST", "compact", json!({})),
    ] {
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{session}/{path}")
        };
        body["zz_undeclared"] = json!(1);
        let response = client()
            .request(method.parse().unwrap(), format!("{}{path}", server.base))
            .bearer_auth(ADMIN)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400, "{method} {path}");
        let reply: Value = response.json().await.unwrap();
        let error = reply["error"].as_str().unwrap();
        assert!(
            error.starts_with("unknown option 'zz_undeclared'; options are ["),
            "{method} {path}: {reply}"
        );
        assert_eq!(
            reply["code"], "invalid_argument",
            "{method} {path}: {reply}"
        );
    }
    server.stop().await;
}

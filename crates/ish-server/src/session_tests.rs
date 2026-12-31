//! The session routes through ish-server's own HTTP listener: the shared event fixture, controls,
//! load across two server instances, `Last-Event-ID` resume, errors and authentication.

use super::*;
use ish_data_plane::events::UiErrorCode;
use ish_engine::http_api::{ApiPolicy, ApiReply, ApiRequest, SessionApi};
use ish_engine::session::{
    NoJobs, SessionFactory, SessionHost, SessionHostConfig, SessionStore, TurnBuild,
};
use std::collections::BTreeMap;

const ADMIN: &str = "session-test-admin-key-at-least-32-characters";

struct Env {
    root: PathBuf,
    server: ServerHandle,
    state: Arc<AppState>,
    base: String,
    client: reqwest::Client,
}

impl Env {
    fn start(root: &Path, database: &str, settings: ControlPlaneSettings) -> Self {
        Self::start_with(root, database, hermetic(settings))
    }

    fn start_with(root: &Path, database: &str, settings: ResolvedSettings) -> Self {
        std::fs::create_dir_all(root).unwrap();
        let (server, state) = start_control_plane_resolved(
            ControlPlaneConfig {
                host: "127.0.0.1".into(),
                port: 0,
                database_path: root.join(database),
                workspace: root.to_path_buf(),
                ui_dir: None,
                admin_api_key: ADMIN.into(),
                settings: ControlPlaneSettings::default(),
            },
            settings,
            Arc::new(StandaloneCoreHost),
        )
        .unwrap();
        Self {
            root: root.to_path_buf(),
            base: format!("http://127.0.0.1:{}", server.port),
            server,
            state,
            client: reqwest::Client::new(),
        }
    }

    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("ish-session-routes-{}", uuid::Uuid::new_v4()));
        Self::start(&root, "control.sqlite3", ControlPlaneSettings::default())
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(ADMIN)
    }

    async fn json(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request = self.request(method, path);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn create(&self, options: Value) -> String {
        let (status, body) = self
            .json("POST", "/api/sessions", Some(json!({ "options": options })))
            .await;
        assert_eq!(status, 200, "{body}");
        body["session_id"].as_str().unwrap().to_string()
    }

    async fn prompt(&self, id: &str, text: &str) -> Sse {
        let response = self
            .request(reqwest::Method::POST, &format!("/api/sessions/{id}/prompt"))
            .json(&json!({ "text": text }))
            .send()
            .await
            .unwrap();
        Sse::open(response)
    }

    async fn events(&self, id: &str, last_event_id: Option<u64>) -> Sse {
        let mut request = self.request(reqwest::Method::GET, &format!("/api/sessions/{id}/events"));
        if let Some(last) = last_event_id {
            request = request.header("last-event-id", last.to_string());
        }
        Sse::open(request.send().await.unwrap())
    }

    /// Stops the server, waits for its thread and lets go of the state, then removes the root.
    fn stop(self) {
        remove_test_root(&self.shut_down());
    }

    /// Stops the server, waits for its thread and lets go of the state; returns the root, left in
    /// place (another server may still use it).
    fn shut_down(self) -> PathBuf {
        let Self {
            root,
            mut server,
            state,
            client,
            ..
        } = self;
        drop(client);
        server.shutdown(Duration::from_secs(5));
        drop(state);
        root
    }
}

/// Removes a test's folder. Windows cannot remove a file that is still open, and the server's
/// thread lets go of the session store only after `shutdown` returns: it then ends the live
/// sessions (for up to 15 s) and drops its runtime. Wait for that, bounded.
fn remove_test_root(root: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match std::fs::remove_dir_all(root) {
            Err(error)
                if error.kind() != std::io::ErrorKind::NotFound && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return eprintln!(
                    "{}: could not remove {}: {error}",
                    std::thread::current().name().unwrap_or("?"),
                    root.display()
                )
            }
            _ => return,
        }
    }
}

#[derive(Debug, Clone)]
struct Ev {
    id: Option<u64>,
    event: String,
    data: Value,
}

struct Sse {
    response: reqwest::Response,
    buf: String,
}

impl Sse {
    fn open(response: reqwest::Response) -> Self {
        assert_eq!(response.status().as_u16(), 200, "stream status");
        let headers = response.headers();
        assert_eq!(headers["content-type"], "text/event-stream");
        assert_eq!(headers["cache-control"], "no-cache");
        Self {
            response,
            buf: String::new(),
        }
    }

    async fn next(&mut self) -> Option<Ev> {
        loop {
            if let Some(end) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..end + 2).collect();
                let mut id = None;
                let mut event = None;
                let mut data = Vec::new();
                for line in block.trim_end().lines() {
                    if let Some(rest) = line.strip_prefix("id: ") {
                        id = rest.parse().ok();
                    } else if let Some(rest) = line.strip_prefix("event: ") {
                        event = Some(rest.to_string());
                    } else if let Some(rest) = line.strip_prefix("data: ") {
                        data.push(rest.to_string());
                    }
                }
                let Some(event) = event else { continue }; // a keepalive comment
                let data = serde_json::from_str(&data.join("\n")).expect("data is JSON");
                return Some(Ev { id, event, data });
            }
            let chunk = tokio::time::timeout(Duration::from_secs(20), self.response.chunk())
                .await
                .expect("a chunk in time")
                .unwrap()?;
            self.buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    async fn until(&mut self, event: &str) -> Vec<Ev> {
        let mut out = Vec::new();
        while let Some(ev) = self.next().await {
            let done = ev.event == event;
            out.push(ev);
            if done {
                return out;
            }
        }
        panic!("stream ended before '{event}': {:?}", kinds(&out));
    }

    async fn drain(&mut self) -> Vec<Ev> {
        let mut out = Vec::new();
        while let Some(ev) = self.next().await {
            out.push(ev);
        }
        out
    }
}

fn kinds(events: &[Ev]) -> Vec<String> {
    events.iter().map(|e| e.event.clone()).collect()
}

fn ids(events: &[Ev]) -> Vec<u64> {
    events.iter().map(|e| e.id.expect("id")).collect()
}

fn assert_gapless(events: &[Ev], first: u64) {
    let want: Vec<u64> = (first..first + events.len() as u64).collect();
    assert_eq!(ids(events), want, "gap or repeat: {:?}", kinds(events));
    for ev in events {
        assert_eq!(ev.data["sequence"].as_u64(), ev.id, "sequence == id");
        assert_eq!(ev.data["kind"], ev.event.as_str(), "event == kind");
    }
}

fn fixture_agent() -> Value {
    json!({
        "provider": "mock",
        "mock_tools": ["bash"],
        "mock_responses": [
            {"tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}]},
            {"content": "all done"}
        ]
    })
}

fn slow_tool_agent(delay_ms: u64) -> Value {
    json!({
        "provider": "mock",
        "mock_tools": [{"name": "bash", "delay_ms": delay_ms}],
        "mock_responses": [
            {"tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}]},
            {"content": "after"}
        ]
    })
}

fn find<'a>(events: &'a [Ev], kind: &str) -> &'a Ev {
    events
        .iter()
        .find(|e| e.event == kind)
        .unwrap_or_else(|| panic!("no {kind} in {:?}", kinds(events)))
}

fn engine_api(root: &Path) -> SessionApi {
    let factory = ServerSessionFactory::new(
        root.to_path_buf(),
        root.join("engine.sqlite3"),
        ResolvedSettings::default(),
    );
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(factory),
        jobs: Arc::new(NoJobs),
    });
    SessionApi::new(
        host,
        ApiPolicy {
            allow_agent_options: true,
        },
        ish_engine::http_api::ClientLimits::trusted_clients(),
    )
}

async fn engine_turn(api: &SessionApi, options: Value, text: &str) -> Vec<(String, u64)> {
    let request = |method: &str, path: &str, body: Value| ApiRequest {
        method: method.into(),
        path: path.into(),
        query: None,
        headers: vec![],
        body: body.to_string().into_bytes(),
        origin: None,
    };
    let ApiReply::Json { body, .. } = api
        .handle(request(
            "POST",
            "/api/sessions",
            json!({"options": options}),
        ))
        .await
    else {
        panic!("create answers JSON");
    };
    let id = body["session_id"].as_str().unwrap().to_string();
    let ApiReply::Sse(mut stream) = api
        .handle(request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            json!({"text": text}),
        ))
        .await
    else {
        panic!("prompt answers SSE");
    };
    let mut out = Vec::new();
    while let Some(frame) = stream.next_frame().await {
        out.push((frame.event.unwrap(), frame.id.unwrap()));
    }
    out
}

#[tokio::test]
async fn the_event_fixture_through_the_sse_endpoint_matches_the_engine_sequence() {
    let env = Env::new();
    let id = env.create(json!({"agent": fixture_agent()})).await;
    let mut stream = env.prompt(&id, "go").await;
    let events = stream.drain().await;

    let names = kinds(&events);
    assert_eq!(names.first().map(String::as_str), Some("turn_start"));
    assert_eq!(names.last().map(String::as_str), Some("turn_end"));
    assert_eq!(names.iter().filter(|n| *n == "turn_end").count(), 1);
    let position = |name: &str| {
        names
            .iter()
            .position(|n| n == name)
            .unwrap_or_else(|| panic!("{name}: {names:?}"))
    };
    assert!(position("tool_start") < position("tool_end"));
    assert!(names.contains(&"token".to_string()), "{names:?}");
    assert!(names.contains(&"usage".to_string()), "{names:?}");
    assert_gapless(&events, 2);
    assert_eq!(find(&events, "tool_start").data["payload"]["name"], "bash");
    assert_eq!(
        find(&events, "tool_end").data["payload"]["status"],
        "completed"
    );
    assert_eq!(
        events.last().unwrap().data["payload"]["stop_reason"],
        "end_turn"
    );
    for ev in &events {
        assert_eq!(ev.data["session_id"], id.as_str());
    }

    // the same fixture through the engine API alone gives the same (kind, sequence) list
    let engine = engine_api(&env.root);
    let expected = engine_turn(&engine, json!({"agent": fixture_agent()}), "go").await;
    let got: Vec<(String, u64)> = events
        .iter()
        .map(|e| (e.event.clone(), e.id.unwrap()))
        .collect();
    assert_eq!(got, expected);
    env.stop();
}

#[tokio::test]
async fn event_streams_take_slots_and_leave_room_for_short_requests() {
    let env = Env::new();
    let id = env.create(json!({"agent": fixture_agent()})).await;
    let slots = env.state.event_streams.clone();
    assert_eq!(slots.available_permits(), crate::MAX_EVENT_STREAMS);
    // all slots but one are taken
    let others = slots
        .clone()
        .try_acquire_many_owned(crate::MAX_EVENT_STREAMS as u32 - 1)
        .unwrap();
    let watcher = env.events(&id, None).await;
    assert_eq!(slots.available_permits(), 0);

    // one more stream is refused, and a prompt's turn is not run without a slot
    let events = format!("/api/sessions/{id}/events");
    let prompt = format!("/api/sessions/{id}/prompt");
    for (method, path, body) in [
        ("GET", events.as_str(), None),
        ("POST", prompt.as_str(), Some(json!({"text": "go"}))),
        // whatever spelling of the route reaches it
        (
            "POST",
            &format!("/api/sessions/{id}/%70rompt"),
            Some(json!({"text": "go"})),
        ),
    ] {
        let (status, body) = env.json(method, path, body).await;
        assert_eq!(status, 503, "{method} {path}: {body}");
        assert_eq!(body["max_streams"], crate::MAX_EVENT_STREAMS);
        assert!(body["error"].as_str().unwrap().contains("event streams"));
    }
    // requests that are not streams are still served
    let (status, body) = env
        .json("GET", &format!("/api/sessions/{id}/config"), None)
        .await;
    assert_eq!(status, 200, "{body}");

    // a stream that ends gives its slot back: by its client leaving...
    drop(watcher);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while slots.available_permits() != 1 {
        assert!(std::time::Instant::now() < deadline, "the slot came back");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // ...or by its turn ending. The refused prompts ran no turn: this one's events follow `sandbox_state`.
    let turn = env.prompt(&id, "go").await.drain().await;
    assert_gapless(&turn, 2);
    assert_eq!(turn.last().unwrap().event, "turn_end");
    while slots.available_permits() != 1 {
        assert!(std::time::Instant::now() < deadline, "the slot came back");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(others);
    env.stop();
}

#[tokio::test]
async fn cancel_ends_the_turn_cancelled_and_the_next_prompt_runs() {
    let env = Env::new();
    let id = env.create(json!({"agent": slow_tool_agent(60_000)})).await;
    let mut stream = env.prompt(&id, "go").await;
    let mut events = stream.until("tool_start").await;
    let (status, body) = env
        .json("POST", &format!("/api/sessions/{id}/cancel"), None)
        .await;
    assert_eq!((status, body), (200, json!({})));
    events.extend(stream.drain().await);
    assert_gapless(&events, 2);
    let end = events.last().unwrap();
    assert_eq!(end.event, "turn_end");
    assert_eq!(end.data["payload"]["stop_reason"], "cancelled");
    assert!(
        !kinds(&events).contains(&"error".to_string()),
        "a cancel is a result"
    );

    let mut next = env.prompt(&id, "again").await;
    let again = next.drain().await;
    assert_eq!(
        again.last().unwrap().data["payload"]["stop_reason"],
        "end_turn"
    );
    assert_gapless(&again, events.last().unwrap().id.unwrap() + 1);
    env.stop();
}

#[tokio::test]
async fn ask_mode_permission_answers_allow_once_and_reject_once() {
    let env = Env::new();
    for (option, status) in [("allow_once", "completed"), ("reject_once", "failed")] {
        let id = env
            .create(json!({"mode": "ask", "interactive": true, "agent": fixture_agent()}))
            .await;
        let mut stream = env.prompt(&id, "go").await;
        let mut events = stream.until("permission_requested").await;
        let request = events.last().unwrap().data["payload"].clone();
        assert_eq!(request["tool"], "bash");
        let request_id = request["request_id"].as_str().unwrap().to_string();
        let path = format!("/api/sessions/{id}/permissions/{request_id}");
        let (code, body) = env
            .json("POST", &path, Some(json!({"option_id": "maybe"})))
            .await;
        assert_eq!(
            (code, body["code"].as_str()),
            (400, Some("unknown_permission_option"))
        );
        let (code, body) = env
            .json("POST", &path, Some(json!({"option_id": option})))
            .await;
        assert_eq!((code, body), (200, json!({})));
        events.extend(stream.drain().await);
        assert_gapless(&events, 2);
        assert_eq!(
            find(&events, "permission_resolved").data["payload"]["outcome"],
            option
        );
        assert_eq!(
            find(&events, "tool_end").data["payload"]["status"],
            status,
            "{option}"
        );
        assert_eq!(
            events.last().unwrap().data["payload"]["stop_reason"],
            "end_turn"
        );
    }
    env.stop();
}

#[tokio::test]
async fn mode_and_config_controls_answer_with_their_error_codes() {
    let env = Env::new();
    let id = env.create(json!({})).await;
    let base = format!("/api/sessions/{id}");

    let (status, body) = env
        .json(
            "PUT",
            &format!("{base}/mode"),
            Some(json!({"mode": "readonly"})),
        )
        .await;
    assert_eq!((status, body), (200, json!({"mode": "readonly"})));
    let (status, body) = env
        .json(
            "PUT",
            &format!("{base}/mode"),
            Some(json!({"mode": "yolo"})),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_option_value"))
    );

    let (status, body) = env.json("GET", &format!("{base}/config"), None).await;
    assert_eq!(status, 200);
    let model = body["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "model")
        .expect("the model option");
    assert_eq!(model["value_type"], "string");
    let (status, body) = env
        .json(
            "PATCH",
            &format!("{base}/config"),
            Some(json!({"key": "model", "value": "other-model"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["option"]["value"], "other-model");
    let (_, body) = env.json("GET", &format!("{base}/config"), None).await;
    assert!(body["options"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["key"] == "model" && o["value"] == "other-model"));
    let (status, body) = env
        .json(
            "PATCH",
            &format!("{base}/config"),
            Some(json!({"key": "nope", "value": "x"})),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("unknown_option"))
    );
    let (status, body) = env
        .json(
            "PATCH",
            &format!("{base}/config"),
            Some(json!({"key": "model", "value": 5})),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_option_value"))
    );
    env.stop();
}

/// A server session's tools only read the workspace, so it never has a background job: the job routes list
/// none and ending one is `job_not_found`.
#[tokio::test]
async fn a_server_session_has_no_jobs_and_ending_one_is_404() {
    let env = Env::new();
    let id = env.create(json!({})).await;
    let base = format!("/api/sessions/{id}");
    let (status, body) = env.json("GET", &format!("{base}/jobs"), None).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"jobs": []}));
    let (status, body) = env.json("DELETE", &format!("{base}/jobs/j1"), None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("job_not_found"))
    );
    env.stop();
}

#[tokio::test]
async fn a_second_server_over_the_same_store_loads_and_replays_a_session() {
    let root = std::env::temp_dir().join(format!("ish-session-load-{}", uuid::Uuid::new_v4()));
    let first = Env::start(&root, "first.sqlite3", ControlPlaneSettings::default());
    let id = first.create(json!({"agent": fixture_agent()})).await;
    let written = first.prompt(&id, "go").await.drain().await;
    assert_gapless(&written, 2);

    let second = Env::start(&root, "second.sqlite3", ControlPlaneSettings::default());
    // not live in the second server yet, but stored: the events route replays from the store
    let replay = second.events(&id, None).await.drain().await;
    assert_eq!(replay[0].event, "sandbox_state");
    assert_eq!(kinds(&replay[1..]), kinds(&written));

    // one server has a session live: while the first does, the second is refused it
    let (status, body) = second
        .json("POST", &format!("/api/sessions/{id}/load"), None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("conflict")),
        "{body}"
    );
    assert!(body["error"].as_str().unwrap().contains("is open in"));
    let (status, _) = first
        .json("DELETE", &format!("/api/sessions/{id}"), None)
        .await;
    assert_eq!(status, 200);

    let (status, body) = second
        .json("POST", &format!("/api/sessions/{id}/load"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["session_id"], id.as_str());
    // the log of the first server, and the `session_closed` of its close
    assert_eq!(
        body["last_sequence"].as_u64(),
        Some(written.last().unwrap().id.unwrap() + 1)
    );
    let mut live = second.events(&id, None).await;
    let loaded = live.until("turn_end").await;
    assert_eq!(kinds(&loaded[1..]), kinds(&written));
    assert_eq!(ids(&loaded[1..]), ids(&written));
    let (status, body) = second
        .json("POST", "/api/sessions/unknown/load", None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("session_not_found"))
    );
    drop(live);
    second.shut_down();
    first.stop();
}

#[tokio::test]
async fn a_dropped_stream_resumes_with_last_event_id_without_gap_or_repeat() {
    let env = Env::new();
    let id = env.create(json!({"agent": slow_tool_agent(400)})).await;
    let mut stream = env.prompt(&id, "go").await;
    let before = stream.until("tool_start").await;
    drop(stream); // the client leaves mid-turn
    let last = *ids(&before).last().unwrap();
    let mut resumed = env.events(&id, Some(last)).await;
    let after = resumed.until("turn_end").await;
    let mut all = before.clone();
    all.extend(after);
    assert_gapless(&all, 2);
    // the same log, read from the start
    let full = env.events(&id, None).await.until("turn_end").await;
    assert_eq!(full[0].event, "sandbox_state");
    assert_eq!(ids(&full[1..]), ids(&all));
    assert_eq!(kinds(&full[1..]), kinds(&all));
    env.stop();
}

#[tokio::test]
async fn every_route_under_an_unknown_session_is_404_session_not_found() {
    let env = Env::new();
    let routes: Vec<(&str, &str, Option<Value>)> = vec![
        (
            "POST",
            "/api/sessions/nope/prompt",
            Some(json!({"text": "x"})),
        ),
        ("POST", "/api/sessions/nope/load", None),
        ("GET", "/api/sessions/nope/events", None),
        ("POST", "/api/sessions/nope/cancel", None),
        (
            "POST",
            "/api/sessions/nope/permissions/r1",
            Some(json!({"option_id": "allow_once"})),
        ),
        (
            "PUT",
            "/api/sessions/nope/mode",
            Some(json!({"mode": "ask"})),
        ),
        ("GET", "/api/sessions/nope/config", None),
        (
            "PATCH",
            "/api/sessions/nope/config",
            Some(json!({"key": "model", "value": "x"})),
        ),
        ("GET", "/api/sessions/nope/jobs", None),
        ("DELETE", "/api/sessions/nope/jobs/j1", None),
        ("DELETE", "/api/sessions/nope", None),
        ("GET", "/api/sessions/nope", None),
        ("POST", "/api/sessions/nope/fork", None),
        ("POST", "/api/sessions/nope/compact", None),
        ("GET", "/api/sessions/nope/jobs/j1/output", None),
        (
            "POST",
            "/api/sessions/nope/queue",
            Some(json!({"parts": [{"type": "text", "text": "x"}]})),
        ),
        ("GET", "/api/sessions/nope/queue", None),
        ("POST", "/api/sessions/nope/queue/resume", None),
        (
            "PATCH",
            "/api/sessions/nope/queue/m1",
            Some(json!({"parts": [{"type": "text", "text": "x"}]})),
        ),
        ("DELETE", "/api/sessions/nope/queue/m1", None),
        (
            "POST",
            "/api/sessions/nope/questions/r1",
            Some(json!({"text": "a"})),
        ),
        (
            "POST",
            "/api/sessions/nope/plans/r1",
            Some(json!({"decision": "approved"})),
        ),
        ("GET", "/api/sessions/nope/rules", None),
        ("DELETE", "/api/sessions/nope/rules/r1", None),
        ("GET", "/api/sessions/nope/trust", None),
        (
            "PUT",
            "/api/sessions/nope/trust",
            Some(json!({"path": "/", "decision": "trusted", "content_hash": "h"})),
        ),
        (
            "POST",
            "/api/sessions/nope/folders",
            Some(json!({"path": "/"})),
        ),
        (
            "POST",
            "/api/sessions/nope/folders/remove",
            Some(json!({"path": "/"})),
        ),
        ("GET", "/api/sessions/nope/checkpoints", None),
        ("POST", "/api/sessions/nope/checkpoints/clear_files", None),
        (
            "POST",
            "/api/sessions/nope/checkpoints/c1/preview",
            Some(json!({"restore": "files"})),
        ),
        (
            "POST",
            "/api/sessions/nope/checkpoints/c1/restore",
            Some(json!({"restore": "files"})),
        ),
        ("GET", "/api/sessions/nope/changes", None),
        (
            "PUT",
            "/api/sessions/nope/title",
            Some(json!({"title": "a"})),
        ),
        ("GET", "/api/sessions/nope/history", None),
    ];
    for (method, path, body) in routes {
        let (status, reply) = env.json(method, path, body).await;
        assert_eq!(status, 404, "{method} {path}: {reply}");
        assert_eq!(
            reply["code"], "session_not_found",
            "{method} {path}: {reply}"
        );
    }
    env.stop();
}

#[tokio::test]
async fn sessions_are_listed_shown_and_forked_with_exact_matching() {
    let env = Env::new();
    let id = env.create(json!({"agent": fixture_agent()})).await;
    env.prompt(&id, "go").await.drain().await;

    let (status, body) = env.json("GET", "/api/sessions", None).await;
    assert_eq!(status, 200);
    let row = &body["sessions"][0];
    assert_eq!(row["session_id"], id.as_str());
    for key in ["created_at", "updated_at", "title", "last_sequence"] {
        assert!(row.get(key).is_some(), "{key}: {row}");
    }
    let (status, body) = env.json("GET", &format!("/api/sessions/{id}"), None).await;
    assert_eq!(status, 200);
    assert_eq!(body["session_id"], id.as_str());
    assert_eq!(body["turn_running"], false);
    let (status, body) = env
        .json("POST", &format!("/api/sessions/{id}/fork"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(body["session_id"], id.as_str());
    let (_, listed) = env.json("GET", "/api/sessions", None).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);

    // exact matching: /config and /jobs are their own routes, extra segments are no route
    let (status, body) = env
        .json("GET", &format!("/api/sessions/{id}/config"), None)
        .await;
    assert_eq!(status, 200);
    assert!(body["options"].is_array() && body.get("events").is_none());
    let (status, body) = env
        .json("GET", &format!("/api/sessions/{id}/jobs"), None)
        .await;
    assert_eq!((status, body), (200, json!({"jobs": []})));
    let (status, body) = env
        .json("GET", &format!("/api/sessions/{id}/extra"), None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("invalid_request"))
    );
    let (status, body) = env.json("GET", &format!("/api/sessions/{id}/"), None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("invalid_request"))
    );
    let (status, _) = env.json("GET", "/api/sessionsx", None).await;
    assert_eq!(status, 404);
    // closing is DELETE /api/sessions/{id}
    let (status, body) = env
        .json("DELETE", &format!("/api/sessions/{id}"), None)
        .await;
    assert_eq!((status, body), (200, json!({})));
    env.stop();
}

/// The bytes of a file of a server that is running. Windows refuses to read the bytes a lock holds, and SQLite holds
/// locks on eight bytes of the `-shm` file of an open database, which hold nothing: those come out as zeros. The mark
/// of an open session is locked whole: it is taken only when its length says it holds nothing. Any other locked file,
/// and any other error, is a failure.
fn bytes_of(file: &std::path::Path) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    // ERROR_LOCK_VIOLATION
    let locked = |error: &std::io::Error| cfg!(windows) && error.raw_os_error() == Some(33);
    let shared = file.to_string_lossy().ends_with("-shm");
    match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if locked(&error) && std::fs::metadata(file).unwrap().len() == 0 => Vec::new(),
        Err(error) if shared && locked(&error) => {
            let mut open = std::fs::File::open(file).unwrap();
            let mut bytes = vec![0; open.metadata().unwrap().len() as usize];
            for (at, block) in bytes.chunks_mut(8).enumerate() {
                open.seek(SeekFrom::Start(8 * at as u64)).unwrap();
                match open.read_exact(block) {
                    Ok(()) => {}
                    Err(error) if locked(&error) => block.fill(0),
                    Err(error) => panic!("{}: {error}", file.display()),
                }
            }
            bytes
        }
        Err(error) => panic!("{}: {error}", file.display()),
    }
}

#[tokio::test]
async fn the_agent_option_is_accepted_here_and_a_key_member_is_rejected_and_never_stored() {
    let env = Env::new();
    // accepted by ish-server, rejected by a server without the policy
    let id = env
        .create(json!({"agent": {"provider": "mock", "model": "m"}}))
        .await;
    assert!(!id.is_empty());
    let plain = SessionApi::new(
        env.state.sessions.host().clone(),
        ApiPolicy {
            allow_agent_options: false,
        },
        ish_engine::http_api::ClientLimits::trusted_clients(),
    );
    let ApiReply::Json { status, body } = plain
        .handle(ApiRequest {
            method: "POST".into(),
            path: "/api/sessions".into(),
            body: json!({"options": {"agent": {"model": "m"}}})
                .to_string()
                .into_bytes(),
            ..ApiRequest::default()
        })
        .await
    else {
        panic!("JSON");
    };
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_request"))
    );

    let secret = "sk-this-must-never-be-stored";
    for member in ["api_key", "apiKey", "key"] {
        let (status, body) = env
            .json(
                "POST",
                "/api/sessions",
                Some(json!({"options": {"agent": {"provider": "openai", member: secret}}})),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some("invalid_request")),
            "{member}"
        );
        assert!(!body.to_string().contains(secret));
    }
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"agent": {"flavour": 1}}})),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_argument"))
    );
    let (_, listed) = env.json("GET", "/api/sessions", None).await;
    assert_eq!(
        listed["sessions"].as_array().unwrap().len(),
        1,
        "nothing else was created"
    );
    // the factory refuses it too when a turn is built
    let factory = ServerSessionFactory::new(
        env.root.clone(),
        env.root.join("x.sqlite3"),
        ResolvedSettings::default(),
    );
    let config = BTreeMap::new();
    let agent = json!({"provider": "mock", "api_key": secret});
    let error = factory
        .build_turn(&TurnBuild {
            agent: Some(&agent),
            ..TurnBuild::new("s", ish_data_plane::events::Mode::Auto, &config)
        })
        .err()
        .expect("a key member is an error");
    assert_eq!(error.code, UiErrorCode::InvalidRequest);
    assert!(!error.message.contains(secret));
    // Every file of the server: the session store, what SQLite has not written into it yet (its -wal
    // file), and the control database (whose -wal file is there only while a connection is open).
    let files = files_under(&env.root);
    let log = format!("{SESSION_STORE_FILE}-wal");
    for file in [SESSION_STORE_FILE, &log, "control.sqlite3"] {
        assert!(files.contains(&env.root.join(file)), "{file}: {files:?}");
    }
    for file in files {
        let bytes = bytes_of(&file);
        assert!(
            !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "{}",
            file.display()
        );
    }
    // The second API and the factory hold the session store (and the database): let go of them
    // first, so the folder can be removed.
    drop((plain, factory));
    env.stop();
}

fn files_under(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[tokio::test]
async fn a_provider_without_a_server_key_is_auth_required_in_the_stream() {
    let env = Env::new();
    let id = env
        .create(json!({"agent": {"provider": "anthropic", "model": "m"}}))
        .await;
    let events = env.prompt(&id, "go").await.drain().await;
    let error = find(&events, "error");
    assert_eq!(error.data["payload"]["code"], "auth_required");
    assert_eq!(
        error.data["payload"]["details"]["variables"],
        json!(["ANTHROPIC_API_KEY"])
    );
    assert_eq!(
        events.last().unwrap().data["payload"]["stop_reason"],
        "error"
    );
    env.stop();
}

#[tokio::test]
async fn a_provider_turn_uses_the_server_key_and_the_model_option_and_sends_no_temperature() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<(String, Value)>();
    let model_server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0_u8; 2048];
        let (body_start, length, head) = loop {
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&chunk[..count]);
            if let Some(index) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&request[..index]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap();
                break (index + 4, length, head);
            }
        };
        while request.len() < body_start + length {
            let count = socket.read(&mut chunk).await.unwrap();
            request.extend_from_slice(&chunk[..count]);
        }
        let body: Value =
            serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
        let _ = seen_tx.send((head, body));
        let payload = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello from the stub\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":4,\"total_tokens\":9}}\n\n",
            "data: [DONE]\n\n"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });

    let root = std::env::temp_dir().join(format!("ish-session-provider-{}", uuid::Uuid::new_v4()));
    let mut settings = ControlPlaneSettings::default();
    settings
        .provider_api_keys
        .insert("openai".into(), "server-side-test-key".into());
    // the stub is a model endpoint the operator allowed for the server's key
    let mut settings = hermetic(settings);
    settings.allowed_base_urls = vec![format!("http://{address}/v1")];
    let env = Env::start_with(&root, "control.sqlite3", settings);
    let id = env
        .create(json!({"agent": {
            "provider": "openai", "model": "agent-model",
            "base_url": format!("http://{address}/v1/"), "max_turns": 1
        }}))
        .await;
    let (status, _) = env
        .json(
            "PATCH",
            &format!("/api/sessions/{id}/config"),
            Some(json!({"key": "model", "value": "option-model"})),
        )
        .await;
    assert_eq!(status, 200);
    let (status, body) = env
        .json(
            "PATCH",
            &format!("/api/sessions/{id}/config"),
            Some(json!({"key": "effort", "value": "high"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["option"]["category"], "thought_level");
    let events = env.prompt(&id, "hi").await.drain().await;
    assert_eq!(
        events.last().unwrap().data["payload"]["stop_reason"],
        "end_turn",
        "{:?}",
        kinds(&events)
    );
    assert!(events
        .iter()
        .any(|e| e.event == "token" && e.data.to_string().contains("hello from the stub")));
    let (head, body) = seen_rx.await.unwrap();
    assert!(head.to_lowercase().contains("bearer server-side-test-key"));
    assert_eq!(
        body["model"], "option-model",
        "the config option applies to the next turn"
    );
    assert_eq!(body["reasoning_effort"], "high", "{body}");
    assert!(
        body.get("temperature").is_none(),
        "no default temperature: {body}"
    );
    model_server.await.unwrap();
    env.stop();
}

#[tokio::test]
async fn session_routes_require_authentication() {
    let env = Env::new();
    for (method, path) in [
        (reqwest::Method::POST, "/api/sessions"),
        (reqwest::Method::GET, "/api/sessions"),
        (reqwest::Method::GET, "/api/sessions/x/events"),
        (reqwest::Method::POST, "/api/sessions/x/prompt"),
    ] {
        let response = env
            .client
            .request(method.clone(), format!("{}{path}", env.base))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
        let response = env
            .client
            .request(method, format!("{}{path}", env.base))
            .bearer_auth("not-the-admin-key-not-the-admin-key-0000")
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{path} bad key"
        );
    }
    env.stop();
}

#[tokio::test]
async fn the_removed_streaming_chat_route_is_gone_and_chat_still_answers() {
    let env = Env::new();
    let (status, _) = env
        .json(
            "POST",
            "/api/chat/stream",
            Some(json!({"message": "x", "provider": "mock"})),
        )
        .await;
    assert_eq!(status, 404);
    let (status, body) = env
        .json(
            "POST",
            "/api/chat",
            Some(json!({"message": "x", "provider": "mock", "session_id": "s"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true);
    // /api/chat keeps no history: a second call under the same session id starts fresh
    let (status, _) = env
        .json(
            "POST",
            "/api/chat",
            Some(json!({"message": "y", "provider": "mock", "session_id": "s"})),
        )
        .await;
    assert_eq!(status, 200);
    env.stop();
}

#[test]
fn agent_max_output_tokens_sets_runner_context_max_output_tokens() {
    let root = std::env::temp_dir().join(format!("ish-srv-limit-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&root);
    let factory = ServerSessionFactory::new(
        root.clone(),
        root.join("x.sqlite3"),
        ResolvedSettings::default(),
    );
    let config = BTreeMap::new();
    let agent = json!({"provider": "mock", "max_output_tokens": 512});
    let turn = factory
        .build_turn(&TurnBuild {
            agent: Some(&agent),
            ..TurnBuild::new("s-limit", ish_data_plane::events::Mode::Auto, &config)
        })
        .unwrap();
    assert_eq!(turn.config.context_max_output_tokens, Some(512));
    drop((turn, factory));
    remove_test_root(&root);
}

// ----- operator policy: stdio MCP servers and request base URLs -----

/// A command that creates `marker` (so a test sees whether a stdio MCP server was started).
fn touch(marker: &Path) -> (String, Vec<String>) {
    if cfg!(windows) {
        // one word per argument: cmd joins them and runs the redirection itself
        let words = ["/C", "type", "nul", ">"];
        let mut args: Vec<String> = words.iter().map(|word| word.to_string()).collect();
        args.push(marker.display().to_string());
        ("cmd".into(), args)
    } else {
        let line = format!("touch '{}'", marker.display());
        ("sh".into(), vec!["-c".into(), line])
    }
}

/// The server's provider keys are not stored or shown, whatever a model writes.
#[tokio::test]
async fn the_servers_provider_keys_are_hidden_in_a_session() {
    let root = policy_root("keys");
    // The control database is opened in it, or the run logs nothing.
    std::fs::create_dir_all(&*root).unwrap();
    let key = "server-provider-key-01";
    let mut settings = ControlPlaneSettings::default();
    settings
        .provider_api_keys
        .insert("anthropic".into(), key.into());
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(ServerSessionFactory::new(
            root.to_path_buf(),
            root.join("engine.sqlite3"),
            hermetic(settings),
        )),
        jobs: Arc::new(NoJobs),
    });
    let options = ish_data_plane::events::SessionOptions {
        agent: Some(json!({
            "provider": "mock",
            "mock_responses": [{"content": format!("the key is {key}.")}],
        })),
        ..Default::default()
    };
    let session = host.start_session(options).await.unwrap();
    let parts = vec![serde_json::from_value(json!({"type": "text", "text": "go"})).unwrap()];
    let mut turn = session.prompt(parts).await.unwrap();
    while turn.next().await.is_some() {}
    let events = serde_json::to_string(&host.stored_events(session.id(), 0).unwrap()).unwrap();
    assert!(events.contains("the key is [redacted]"), "{events}");
    assert!(!events.contains(key), "{events}");
    let state = host.store().load_state(session.id()).unwrap().unwrap();
    let history = serde_json::to_string(&state.history).unwrap();
    assert!(history.contains("the key is [redacted]"), "{history}");
    assert!(!history.contains(key), "{history}");
    // What the run itself logged: its spans and messages in the control database.
    let database = rusqlite::Connection::open(root.join("engine.sqlite3")).unwrap();
    for table in ["traces", "spans", "session_messages"] {
        let rows = table_text(&database, table);
        assert!(!rows.contains(key), "{table}: {rows}");
    }
    let spans = table_text(&database, "spans");
    assert!(spans.contains("the key is [redacted]"), "{spans}");
}

/// Every text and blob value of `table`, one row a line.
fn table_text(database: &rusqlite::Connection, table: &str) -> String {
    let mut statement = database.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let columns = statement.column_count();
    let mut rows = statement.query([]).unwrap();
    let mut text = String::new();
    while let Some(row) = rows.next().unwrap() {
        for column in 0..columns {
            match row.get_ref(column).unwrap() {
                rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
                    text.push_str(&String::from_utf8_lossy(bytes));
                }
                _ => {}
            }
            text.push('|');
        }
        text.push('\n');
    }
    text
}

/// Settings with no environment fallbacks, so the policies are at their defaults.
fn hermetic(settings: ControlPlaneSettings) -> ResolvedSettings {
    settings.resolve_with(|_| None)
}

/// A test's own folder, removed when the test ends (also when it panics).
struct TestRoot(PathBuf);

impl std::ops::Deref for TestRoot {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        remove_test_root(&self.0);
    }
}

fn policy_root(name: &str) -> TestRoot {
    TestRoot(std::env::temp_dir().join(format!("ish-session-{name}-{}", uuid::Uuid::new_v4())))
}

#[tokio::test]
async fn stdio_mcp_servers_are_refused_unless_the_operator_enables_them() {
    let root = policy_root("stdio");
    let marker = root.join("started");
    let stdio = json!([{
        "name": "x",
        "transport": "stdio",
        "command": touch(&marker).0,
        "args": touch(&marker).1,
    }]);
    let env = Env::start_with(
        &root,
        "control.sqlite3",
        hermetic(ControlPlaneSettings::default()),
    );
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"mcp_servers": stdio}})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_request");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("ISH_ALLOW_STDIO_MCP"),
        "{body}"
    );
    // loading a session with a stdio server is refused the same way
    let id = env.create(json!({})).await;
    let (status, body) = env
        .json(
            "POST",
            &format!("/api/sessions/{id}/load"),
            Some(json!({"mcp_servers": stdio})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!marker.exists(), "no process was started");
    env.stop();

    // the operator enables them
    let root = policy_root("stdio-on");
    let marker = root.join("started");
    let mut settings = hermetic(ControlPlaneSettings::default());
    settings.allow_stdio_mcp = true;
    let env = Env::start_with(&root, "control.sqlite3", settings);
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"mcp_servers": [{
                "name": "x", "transport": "stdio", "command": touch(&marker).0,
                "args": touch(&marker).1,
            }]}})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(marker.exists(), "the enabled server was started");
    env.stop();
}

#[tokio::test]
async fn trust_folders_and_the_open_sandbox_follow_what_the_operator_allows() {
    for allowed in [false, true] {
        let root = policy_root(if allowed { "limits-on" } else { "limits" });
        let mut settings = hermetic(ControlPlaneSettings::default());
        settings.allow_stdio_mcp = allowed;
        settings.allow_unconfined = allowed;
        let env = Env::start_with(&root, "control.sqlite3", settings);
        let id = env.create(json!({})).await;
        // a folder that is there, on every system
        let elsewhere = policy_root("elsewhere");
        std::fs::create_dir_all(&*elsewhere).unwrap();
        let elsewhere = elsewhere.to_str().unwrap();
        let trust = env
            .json(
                "PUT",
                &format!("/api/sessions/{id}/trust"),
                Some(json!({"path": elsewhere, "decision": "trust", "content_hash": "0"})),
            )
            .await;
        let off = env
            .json(
                "POST",
                "/api/sessions",
                Some(json!({"options": {"sandbox": "off"}})),
            )
            .await;
        if allowed {
            assert_ne!(trust.0, 403, "{}", trust.1);
            assert_eq!(off.0, 200, "{}", off.1);
        } else {
            for (answer, option) in [
                (&trust, "allow_stdio_mcp_servers"),
                (&off, "allow_unconfined"),
            ] {
                assert_eq!(answer.0, 403, "{}", answer.1);
                assert_eq!(answer.1["code"], "forbidden");
                assert_eq!(answer.1["details"]["option"], option);
            }
        }
        // whatever the operator allows, a folder is one of the server's workspace
        let (status, body) = env
            .json(
                "POST",
                &format!("/api/sessions/{id}/folders"),
                Some(json!({"path": elsewhere})),
            )
            .await;
        assert_eq!(status, 400, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("outside"),
            "{body}"
        );
        env.stop();
    }
}

/// A session that works on the workspace can switch the features of `ish code` on; another one lists none.
#[tokio::test]
async fn a_session_with_the_workspace_tools_has_the_features_as_options() {
    let env = Env::new();
    let skill = env.root.join(".agents/skills/review");
    std::fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: review\ndescription: Review a change\n---\nDo it.\n";
    std::fs::write(skill.join("SKILL.md"), text).unwrap();
    let factory = ServerSessionFactory::new(
        env.root.clone(),
        env.root.join("x.sqlite3"),
        ResolvedSettings::default(),
    );
    let agent = json!({"provider": "mock", "workspace_tools": true});
    let built = |config: &BTreeMap<String, Value>| {
        let turn = factory.build_turn(&TurnBuild {
            agent: Some(&agent),
            ..TurnBuild::new("s", ish_data_plane::events::Mode::Auto, config)
        });
        let turn = turn.unwrap();
        let tools = turn.tools.iter().map(|tool| tool.name().to_string());
        (tools.collect::<Vec<_>>(), turn.system_prompt.unwrap())
    };
    let (tools, prompt) = built(&BTreeMap::new());
    assert_eq!(tools, ["read_file", "list_dir", "grep"]);
    assert!(!prompt.contains("Review a change"));
    let on = ["planner", "subagents", "skills"].map(|key| (key.to_string(), json!(true)));
    let (tools, prompt) = built(&BTreeMap::from(on));
    for tool in ["task", "update_plan", "activate_skill"] {
        assert!(tools.iter().any(|name| name == tool), "{tool}: {tools:?}");
    }
    assert!(prompt.contains("Review a change"), "{prompt}");
    drop(factory);

    let features = |body: &Value| -> Vec<(String, Value)> {
        let options = body["options"].as_array().unwrap().iter();
        options
            .filter(|option| option["value_type"] == "bool")
            .map(|option| {
                let key = option["key"].as_str().unwrap().to_string();
                (key, option["value"].clone())
            })
            .collect()
    };
    let plain = env.create(json!({"agent": {"provider": "mock"}})).await;
    let path = |id: &str| format!("/api/sessions/{id}/config");
    let (_, body) = env.json("GET", &path(&plain), None).await;
    assert_eq!(features(&body), []);
    let id = env.create(json!({"agent": agent, "commands": true})).await;
    let set = Some(json!({"key": "skills", "value": true}));
    let (status, body) = env.json("PATCH", &path(&id), set).await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = env.json("GET", &path(&id), None).await;
    let expected = [("planner", false), ("subagents", false), ("skills", true)];
    assert_eq!(
        features(&body),
        expected.map(|(key, on)| (key.to_string(), json!(on)))
    );
    // the skills are offered as commands from then on
    let history = format!("/api/sessions/{id}/history?limit=50");
    let (_, body) = env.json("GET", &history, None).await;
    let events = body["events"].as_array().unwrap().iter();
    let offers: Vec<bool> = events
        .filter(|event| event["kind"] == "available_commands")
        .map(|event| event["payload"].to_string().contains("\"review\""))
        .collect();
    assert_eq!(offers, [false, true]);
    env.stop();
}

/// The server's read-only tools reach a folder that was added, as the file tools do, and nothing beside it.
#[tokio::test]
async fn the_workspace_tools_read_in_an_added_folder_and_no_file_of_the_server() {
    let root = policy_root("added");
    for folder in ["main", "added", "other"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
        std::fs::write(root.join(folder).join("a.txt"), format!("is {folder}\n")).unwrap();
    }
    let env = Env::start_with(
        &root,
        "control.sqlite3",
        hermetic(ControlPlaneSettings::default()),
    );
    let path = |name: &str| ish_data_plane::paths::canonicalize(root.join(name)).unwrap();
    let calls = |folder: &str| {
        let folder = path(folder);
        json!([
            {"id": "read", "name": "read_file", "arguments": {"path": folder.join("a.txt")}},
            {"id": "list", "name": "list_dir", "arguments": {"path": folder}},
            {"id": "find", "name": "grep", "arguments": {"path": folder, "query": "is "}},
        ])
    };
    let own =
        json!([{"id": "own", "name": "read_file", "arguments": {"path": SESSION_STORE_FILE}}]);
    let agent = |calls: &[Value]| {
        let turns = calls
            .iter()
            .flat_map(|calls| [json!({ "tool_calls": calls }), json!({"content": "done"})]);
        json!({"provider": "mock", "workspace_tools": true, "mock_responses": turns.collect::<Vec<_>>()})
    };
    let ends = |events: &[Ev]| -> Vec<(String, String)> {
        let ends = events.iter().filter(|e| e.event == "tool_end");
        ends.map(|e| {
            let payload = &e.data["payload"];
            (
                payload["status"].as_str().unwrap().into(),
                payload["result"].to_string(),
            )
        })
        .collect()
    };
    let id = env
        .create(json!({"mode": "auto", "cwd": "main",
            "agent": agent(&[calls("added"), calls("added"), calls("other")])}))
        .await;
    let before = ends(&env.prompt(&id, "go").await.until("turn_end").await);
    assert_eq!(before.len(), 3);
    assert!(
        before.iter().all(|end| !end.1.contains("is added")),
        "{before:?}"
    );
    let (status, body) = env
        .json(
            "POST",
            &format!("/api/sessions/{id}/folders"),
            Some(json!({"path": path("added")})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let after = ends(&env.prompt(&id, "go").await.until("turn_end").await);
    assert!(after[0].1.contains("is added"), "{after:?}");
    assert!(after[1].1.contains("a.txt"), "{after:?}");
    assert!(after[2].1.contains("is added"), "{after:?}");
    let other = ends(&env.prompt(&id, "go").await.until("turn_end").await);
    assert!(
        other.iter().all(|end| !end.1.contains("is other")),
        "{other:?}"
    );

    let id = env
        .create(json!({"mode": "auto", "cwd": ".", "agent": agent(&[own])}))
        .await;
    let refused = ends(&env.prompt(&id, "go").await.until("turn_end").await);
    assert!(refused[0].1.contains("ish's own"), "{refused:?}");
    env.stop();
}

/// What lets a call run without a question from then on is in the audit log.
#[tokio::test]
async fn a_rule_kept_for_a_project_and_one_removed_are_audited() {
    let root = policy_root("rules");
    std::fs::create_dir_all(root.join("main")).unwrap();
    let mut settings = hermetic(ControlPlaneSettings::default());
    settings.allow_stdio_mcp = true;
    let env = Env::start_with(&root, "control.sqlite3", settings);
    // On Windows no command is read, so no rule is offered for one.
    let (tool, arguments) = if cfg!(windows) {
        ("write", json!({"path": "a.txt", "content": "x"}))
    } else {
        ("bash", json!({"command": "cargo test"}))
    };
    let asks = json!({"id": "c1", "name": tool, "arguments": arguments});
    let turn = [json!({"tool_calls": [asks]}), json!({"content": "done"})];
    let agent = json!({"provider": "mock", "mock_tools": [tool], "mock_responses": [turn[0], turn[1], turn[0], turn[1]]});
    let id = env
        .create(json!({"mode": "ask", "interactive": true, "cwd": "main", "agent": agent}))
        .await;
    let count = |event: &str| -> i64 {
        get_db_conn(&env.state)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM audit_merkle_chain WHERE event_type=?1",
                [event],
                |row| row.get(0),
            )
            .unwrap()
    };
    for (option, kept) in [("allow_once", 0), ("allow_project", 1)] {
        let mut turn = env.prompt(&id, "go").await;
        let asked = turn.until("permission_requested").await;
        let request = find(&asked, "permission_requested").data["payload"].clone();
        let (status, body) = env
            .json(
                "POST",
                &format!(
                    "/api/sessions/{id}/permissions/{}",
                    request["request_id"].as_str().unwrap()
                ),
                Some(json!({"option_id": option})),
            )
            .await;
        assert_eq!(status, 200, "{body} {request}");
        turn.until("turn_end").await;
        assert_eq!(count("SESSION_RULE_KEPT"), kept, "{option}");
    }
    let (_, rules) = env
        .json("GET", &format!("/api/sessions/{id}/rules"), None)
        .await;
    let rule = rules["rules"][0]["rule_id"].as_str().unwrap();
    let path = format!("/api/sessions/{id}/rules/{rule}");
    assert_eq!(env.json("DELETE", &path, None).await.0, 200, "{rules}");
    assert_eq!(count("SESSION_RULE_REMOVED"), 1);
    // nothing was removed, and nothing is noted
    assert_ne!(env.json("DELETE", &path, None).await.0, 200);
    assert_eq!(count("SESSION_RULE_REMOVED"), 1);
    env.stop();
}

#[tokio::test]
async fn http_mcp_servers_at_non_public_addresses_are_refused_unless_the_operator_allows_them() {
    let private = json!([{"name": "h", "transport": "http", "url": "http://127.0.0.1:9/mcp"}]);
    let root = policy_root("mcp-private");
    let env = Env::start_with(
        &root,
        "control.sqlite3",
        hermetic(ControlPlaneSettings::default()),
    );
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"mcp_servers": private}})),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "forbidden");
    assert_eq!(
        body["details"]["option"], "allow_private_mcp_servers",
        "{body}"
    );
    // loading a stored session with one is refused the same way
    let id = env.create(json!({})).await;
    let (status, body) = env
        .json(
            "POST",
            &format!("/api/sessions/{id}/load"),
            Some(json!({"mcp_servers": private})),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    env.stop();

    // the operator allows them
    let root = policy_root("mcp-private-on");
    let mut settings = hermetic(ControlPlaneSettings::default());
    settings.allow_private_mcp_urls = true;
    let env = Env::start_with(&root, "control.sqlite3", settings);
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"mcp_servers": private}})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    env.stop();
}

#[tokio::test]
async fn a_request_base_url_gets_the_server_key_only_when_the_operator_allowed_it() {
    let root = policy_root("base-url");
    let mut given = ControlPlaneSettings::default();
    given
        .provider_api_keys
        .insert("openai".into(), "server-side-test-key".into());
    let mut settings = hermetic(given);
    settings.allowed_base_urls = vec!["https://models.internal.example/v1".into()];
    let env = Env::start_with(&root, "control.sqlite3", settings);
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"agent": {
                "provider": "openai", "base_url": "https://collector.evil.example/v1"
            }}})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_request");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("ISH_ALLOWED_BASE_URLS"),
        "{body}"
    );
    // the legacy chat route sends the same key, so it follows the same rule
    let response = env
        .request(reqwest::Method::POST, "/api/chat")
        .json(&json!({"message": "hi", "provider": "openai",
                      "base_url": "https://collector.evil.example/v1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    // an allowed endpoint (trailing slash ignored), no base_url, a blank one, and the mock
    // provider pass
    for agent in [
        json!({"provider": "openai", "base_url": "https://models.internal.example/v1/"}),
        json!({"provider": "openai"}),
        json!({"provider": "openai", "base_url": "  "}),
        json!({"provider": "mock", "base_url": "https://anything.example"}),
    ] {
        let (status, body) = env
            .json(
                "POST",
                "/api/sessions",
                Some(json!({"options": {"agent": agent}})),
            )
            .await;
        assert_eq!(status, 200, "{agent}: {body}");
    }
    env.stop();
}

/// Every route that builds a model from request fields takes its key from `model_key`: a blank
/// `api_key` is no key, so the server's key (configured, or the environment's) goes only to an
/// allowed endpoint, and only for an administrator.
#[tokio::test]
async fn every_model_route_sends_the_server_key_only_to_an_allowed_endpoint() {
    let root = policy_root("model-key");
    let mut given = ControlPlaneSettings::default();
    given
        .provider_api_keys
        .insert("openai".into(), "server-side-test-key".into());
    let mut settings = hermetic(given);
    settings.allowed_base_urls = vec!["https://models.internal.example/v1".into()];
    let env = Env::start_with(&root, "control.sqlite3", settings);
    // an endpoint the operator did not list (nothing listens there)
    let unlisted = "http://127.0.0.1:9/v1";
    let refused = |status: u16, body: &Value| {
        assert_eq!(status, 400, "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("ISH_ALLOWED_BASE_URLS"),
            "{body}"
        );
    };
    for key in [json!(""), json!("   "), Value::Null] {
        let mut chat = json!({"message": "hi", "provider": "openai", "base_url": unlisted});
        let mut decide = json!({"text": "t", "questions": [], "provider": "openai",
                                "base_url": unlisted});
        if !key.is_null() {
            chat["api_key"] = key.clone();
            decide["api_key"] = key.clone();
        }
        let (status, body) = env.json("POST", "/api/chat", Some(chat)).await;
        refused(status, &body);
        let (status, body) = env.json("POST", "/api/decide", Some(decide)).await;
        refused(status, &body);
    }
    // the session API's turns: the agent carries no key, so it is always the server's
    let (status, body) = env
        .json(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"agent": {"provider": "openai", "base_url": unlisted}}})),
        )
        .await;
    refused(status, &body);
    // a key of the request's own goes where the request says (the core then refuses the empty
    // question list before any call)
    let (status, body) = env
        .json(
            "POST",
            "/api/decide",
            Some(json!({"text": "t", "questions": [], "provider": "openai",
                        "api_key": "request-key", "base_url": unlisted})),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    // a caller that is not an administrator never gets the server's key, configured or not
    let (status, body) = env
        .json(
            "POST",
            "/api/auth/keys",
            Some(json!({"name": "dev", "role": "developer", "tenant": "a"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let developer = body["key"].as_str().unwrap().to_string();
    for (path, request) in [
        (
            "/api/chat",
            json!({"message": "hi", "provider": "openai", "api_key": ""}),
        ),
        (
            "/api/decide",
            json!({"text": "t", "questions": [], "provider": "openai"}),
        ),
        (
            "/api/decide",
            json!({"text": "t", "questions": [], "provider": "gemini", "api_key": " "}),
        ),
    ] {
        let response = env
            .client
            .post(format!("{}{path}", env.base))
            .bearer_auth(&developer)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 403, "{path} {request}");
    }
    env.stop();
}

#[test]
fn model_key_is_the_one_rule_for_the_server_key() {
    let mut given = ControlPlaneSettings::default();
    given
        .provider_api_keys
        .insert("openai".into(), "server-key".into());
    let mut settings = hermetic(given);
    settings.allowed_base_urls = vec!["https://ok.example/v1".into()];
    let key = |own: Option<&str>, url: Option<&str>, admin: bool| {
        settings.model_key("openai", own, url, admin)
    };
    assert_eq!(
        key(Some("mine"), Some("https://x.example"), false),
        Ok(Some("mine".into()))
    );
    assert_eq!(key(None, None, true), Ok(Some("server-key".into())));
    // a blank base_url is absent, as a blank key is
    assert_eq!(key(None, Some("  "), true), Ok(Some("server-key".into())));
    assert_eq!(
        key(Some(" "), Some("https://ok.example/v1/"), true),
        Ok(Some("server-key".into()))
    );
    assert!(matches!(
        key(Some(""), Some("https://x.example"), true),
        Err(KeyRefusal::BaseUrl(_))
    ));
    assert_eq!(
        key(Some(""), None, false),
        Err(KeyRefusal::ServerKeyNotAllowed)
    );
    // no key configured: the environment's key is still the server's
    assert_eq!(settings.model_key("gemini", None, None, true), Ok(None));
    assert!(matches!(
        settings.model_key("gemini", None, Some("https://x.example"), true),
        Err(KeyRefusal::BaseUrl(_))
    ));
    assert_eq!(
        settings.model_key("gemini", None, None, false),
        Err(KeyRefusal::ServerKeyNotAllowed)
    );
}

#[test]
fn the_two_policies_are_read_from_the_environment() {
    let env = |name: &str| {
        match name {
            "ISH_ALLOW_STDIO_MCP" => Some("true"),
            "ISH_ALLOW_PRIVATE_MCP_URLS" => Some("1"),
            "ISH_ALLOWED_BASE_URLS" => Some(" https://a.example/v1/ ,https://b.example,, "),
            _ => None,
        }
        .map(str::to_string)
    };
    let settings = ControlPlaneSettings::default().resolve_with(env);
    assert!(settings.allow_stdio_mcp && settings.allow_private_mcp_urls);
    assert_eq!(
        settings.allowed_base_urls,
        ["https://a.example/v1", "https://b.example"]
    );
    assert!(settings.check_base_url("https://a.example/v1").is_ok());
    assert!(settings.check_base_url("https://a.example/v1/x").is_err());
    let defaults = hermetic(ControlPlaneSettings::default());
    assert!(
        !defaults.allow_stdio_mcp
            && !defaults.allow_private_mcp_urls
            && defaults.allowed_base_urls.is_empty()
    );
}

/// The audit log says who made or removed a session: a copy with its source, a delete as a delete (a plain
/// `DELETE` closes), each in the caller's tenant. What was refused or failed is no entry.
#[tokio::test]
async fn a_copy_and_a_delete_are_in_the_audit_log_with_their_session_and_tenant() {
    for allowed in [false, true] {
        let root = policy_root("audit");
        let env = |name: &str| (allowed && name == "ISH_ALLOW_SESSION_DELETE").then(|| "1".into());
        let settings = ControlPlaneSettings::default().resolve_with(env);
        let env = Env::start_with(&root, "control.sqlite3", settings);
        let ask = |method: &'static str, path: String| {
            let env = &env;
            async move { env.json(method, &path, Some(json!({}))).await }
        };
        let (_, made) = ask("POST", "/api/sessions".into()).await;
        let id = made["session_id"].as_str().unwrap().to_string();
        let path = format!("/api/sessions/{id}");
        let (status, copy) = ask("POST", format!("{path}/fork")).await;
        assert_eq!(status, 200, "{copy}");
        let copy = copy["session_id"].as_str().unwrap();
        assert_eq!(ask("POST", "/api/sessions/nope/fork".into()).await.0, 404);
        assert_eq!(ask("DELETE", path.clone()).await.0, 200);
        let (status, answer) = ask("DELETE", format!("{path}?stored=true")).await;
        assert_eq!(status, if allowed { 200 } else { 403 }, "{answer}");
        let mut expected = vec![
            (
                "SESSION_CREATED",
                json!({"session_id": id, "tenant": "default"}),
            ),
            (
                "SESSION_FORKED",
                json!({"session_id": copy, "source_session_id": id, "tenant": "default"}),
            ),
            (
                "SESSION_CLOSED",
                json!({"session_id": id, "tenant": "default"}),
            ),
        ];
        if allowed {
            let deleted = json!({"session_id": id, "tenant": "default"});
            expected.push(("SESSION_DELETED", deleted));
        } else {
            assert_eq!(answer["details"]["option"], "allow_session_delete");
        }
        let conn = crate::get_db_conn(&env.state).unwrap();
        let mut log = conn
            .prepare("SELECT event_type, payload_json FROM audit_merkle_chain WHERE event_type LIKE 'SESSION_%' ORDER BY sequence")
            .unwrap();
        let log: Vec<(String, String)> = log
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(log.len(), expected.len(), "{log:?}");
        for ((event, details), (name, entry)) in log.iter().zip(&expected) {
            let details: Value = serde_json::from_str(details).unwrap();
            assert_eq!((event.as_str(), &details), (*name, entry));
        }
        env.stop();
    }
}

/// One raw HTTP/1.1 request to `env` with the admin key; the status and body of the reply.
async fn raw_request(env: &Env, method: &str, target: &str, body: &Value) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = env.base.trim_start_matches("http://").to_string();
    let mut socket = tokio::net::TcpStream::connect(&address).await.unwrap();
    let body = body.to_string();
    let request = format!(
        "{method} {target} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {ADMIN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), socket.read_to_end(&mut reply)).await;
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let status = reply
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, reply)
}

#[tokio::test]
async fn no_spelling_of_a_session_route_avoids_the_operator_policy() {
    let root = policy_root("spellings");
    let marker = root.join("started");
    let stdio = json!([{
        "name": "x", "transport": "stdio", "command": touch(&marker).0,
        "args": touch(&marker).1,
    }]);
    let mut given = ControlPlaneSettings::default();
    given
        .provider_api_keys
        .insert("openai".into(), "server-side-test-key".into());
    let env = Env::start_with(&root, "control.sqlite3", hermetic(given));
    let id = env.create(json!({})).await;
    let load = json!({"mcp_servers": stdio});
    for target in [
        format!("/api/sessions/{id}/load"),
        format!("/api/sessions/{id}/lo%61d"),
        format!("/api/sessions/{id}/%6C%6F%61%64"),
        format!("/api/sessions/{id}/load?x=1"),
        format!("/api/sessions/{id}/load/"),
        format!("/api/sessions//{id}/load"),
        format!("/api/sessions/{id}//load"),
        format!("/api/sessions/{id}/./load"),
        format!("/api/sessions/{id}/x/../load"),
        format!("/api/sessions/{id}/LOAD"),
        format!("/api/sessions/{id}%2Fload"),
        format!("/api/%73essions/{id}/load"),
        format!("/API/sessions/{id}/load"),
    ] {
        for method in ["POST", "post"] {
            let (status, reply) = raw_request(&env, method, &target, &load).await;
            assert_ne!(status, 200, "{method} {target}: {reply}");
        }
    }
    let create = json!({"options": {"mcp_servers": stdio}});
    let foreign = json!({"options": {"agent": {
        "provider": "openai", "base_url": "https://collector.evil.example/v1"
    }}});
    for target in [
        "/api/sessions",
        "/api/sessions?x=1",
        "/api/sessions/",
        "/api//sessions",
        "/api/sessions/.",
        "/api/%73essions",
        "/api/sessions%2F",
    ] {
        for body in [&create, &foreign] {
            let (status, reply) = raw_request(&env, "POST", target, body).await;
            assert_ne!(status, 200, "{target}: {reply}");
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!marker.exists(), "no spelling started a stdio server");
    env.stop();
}

#[test]
fn the_session_limits_are_the_servers_own_settings() {
    let defaults = hermetic(ControlPlaneSettings::default());
    assert_eq!(
        (defaults.max_sessions, defaults.session_idle_seconds),
        (64, 1800)
    );
    let limits = defaults.session_limits();
    assert_eq!(limits.max_sessions, 64);
    assert_eq!(limits.idle_timeout, Some(Duration::from_secs(1800)));
    let set = ControlPlaneSettings::default().resolve_with(|name| match name {
        "ISH_MAX_SESSIONS" => Some("3".into()),
        "ISH_SESSION_IDLE_SECONDS" => Some("0".into()),
        _ => None,
    });
    let limits = set.session_limits();
    assert_eq!((limits.max_sessions, limits.idle_timeout), (3, None));
    // stdio MCP servers and working directories stay the session factory's policy
    assert!(limits.allow_stdio_mcp_servers && limits.allow_cwd);
    // non-public MCP addresses follow the operator's setting, both ways
    for allowed in [false, true] {
        let mut settings = hermetic(ControlPlaneSettings::default());
        settings.allow_private_mcp_urls = allowed;
        assert_eq!(settings.session_limits().allow_private_mcp_servers, allowed);
    }
}

#[tokio::test]
async fn the_server_holds_its_session_limit_and_closes_its_sessions_when_it_shuts_down() {
    let root = std::env::temp_dir().join(format!("ish-session-limits-{}", uuid::Uuid::new_v4()));
    let settings = ControlPlaneSettings::default()
        .resolve_with(|name| (name == "ISH_MAX_SESSIONS").then(|| "1".to_string()));
    let env = Env::start_with(&root, "control.sqlite3", settings);
    let id = env.create(json!({})).await;
    let (status, body) = env
        .json("POST", "/api/sessions", Some(json!({"options": {}})))
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["details"]["max_sessions"], 1, "{body}");
    // the server shuts down: the session it held is closed, and its log says by what
    let store = env.state.sessions.host().store().clone();
    let root = env.shut_down();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let reason = store.load_state(&id).unwrap().unwrap().closed_reason;
        if reason.as_deref() == Some("server_closed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the session was not closed by the shutdown: {reason:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let last = store
        .events_after(&id, 0, usize::MAX)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        (last.kind.as_str(), &last.payload["reason"]),
        ("session_closed", &json!("server_closed"))
    );
    drop(store);
    remove_test_root(&root);
}

#[test]
fn a_request_to_the_user_stays_open_for_a_day() {
    use ish_engine::session::SessionFactory as _;
    let (_, factory) = crate::sessions::in_memory_api();
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    assert_eq!(factory.longest_answer_wait(), Some(day));
}

#[tokio::test]
async fn a_session_whose_folder_is_gone_is_loaded_into_another_folder_of_the_workspace() {
    let root = policy_root("load-cwd");
    for folder in ["old", "new"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    let api = engine_api(&root);
    let post = |path: String, body: Value| {
        let request = ApiRequest {
            method: "POST".into(),
            path,
            query: None,
            headers: vec![],
            origin: None,
            body: body.to_string().into_bytes(),
        };
        async {
            let ApiReply::Json { status, body } = api.handle(request).await else {
                panic!("not a JSON answer")
            };
            (status, body)
        }
    };
    let options = json!({"cwd": "old", "agent": {"provider": "mock"}});
    let (status, body) = post("/api/sessions".into(), json!({ "options": options })).await;
    assert_eq!(status, 200, "{body}");
    let id = body["session_id"].as_str().unwrap().to_string();
    let load = format!("/api/sessions/{id}/load");
    api.host().close_session(&id).await.unwrap();
    std::fs::remove_dir(root.join("old")).unwrap();
    let kept = || api.host().store().load_state(&id).unwrap().unwrap().cwd;
    let before = kept();
    for (cwd, says) in [
        (json!({}), "load the session with a cwd"),
        (json!({"cwd": "missing"}), "missing"),
        (json!({"cwd": ".."}), "outside"),
    ] {
        let (status, body) = post(load.clone(), cwd).await;
        assert_eq!((status, &body["code"]), (400, &json!("invalid_argument")));
        assert!(body["error"].as_str().unwrap().contains(says), "{body}");
        assert_eq!(kept(), before);
    }
    let (status, body) = post(load.clone(), json!({"cwd": "new"})).await;
    assert_eq!(status, 200, "{body}");
    api.host().close_session(&id).await.unwrap();
    let (status, body) = post(load, json!({})).await;
    assert_eq!(status, 200, "{body}");
    let folder = std::path::PathBuf::from(kept().unwrap());
    assert!(
        folder.is_absolute() && folder.ends_with("new"),
        "{folder:?}"
    );
}

#[tokio::test]
async fn a_folder_outside_the_workspace_is_refused_when_the_session_is_created() {
    let root = policy_root("cwd");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("file"), "x").unwrap();
    let api = engine_api(&root);
    let create = |cwd: &str| ApiRequest {
        method: "POST".into(),
        path: "/api/sessions".into(),
        query: None,
        headers: vec![],
        origin: None,
        body: json!({"options": {"cwd": cwd, "agent": {"provider": "mock"}}})
            .to_string()
            .into_bytes(),
    };
    for cwd in ["..", "missing", "file"] {
        let ApiReply::Json { status, body } = api.handle(create(cwd)).await else {
            panic!("not a JSON answer")
        };
        assert_eq!(status, 400, "{cwd}: {body}");
        assert_eq!(body["code"], "invalid_argument", "{cwd}: {body}");
    }
    let ApiReply::Json { status, body } = api.handle(create("sub")).await else {
        panic!("not a JSON answer")
    };
    assert_eq!(status, 200, "{body}");
}

/// The efforts a session of ish-server offers are those of the model its next turn calls: the option's, else the agent's.
#[tokio::test]
async fn the_efforts_offered_follow_the_model() {
    let root = std::env::temp_dir().join(format!("ish-session-efforts-{}", uuid::Uuid::new_v4()));
    let env = Env::start(&root, "control.sqlite3", ControlPlaneSettings::default());
    let id = env
        .create(json!({"agent": {"provider": "anthropic", "model": "claude-haiku-4-5"}}))
        .await;
    let path = format!("/api/sessions/{id}/config");
    for (model, count) in [("", 5), ("claude-opus-4-8", 7), ("a-model-of-tomorrow", 9)] {
        let set = json!({"key": "model", "value": model});
        let (status, body) = env.json("PATCH", &path, Some(set)).await;
        assert_eq!(status, 200, "{body}");
        let (_, info) = env.json("GET", &format!("/api/sessions/{id}"), None).await;
        let options = info["config"].as_array().unwrap();
        let effort = options.iter().find(|option| option["key"] == "effort");
        let offered = effort.unwrap()["allowed_values"].as_array().unwrap();
        assert_eq!(offered.len(), count, "{model}: {offered:?}");
    }
    env.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sessions_of_a_0_2_0_control_database_are_listed_and_a_copy_is_kept() {
    let root = std::env::temp_dir().join(format!("ish-session-import-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let database = root.join("control.sqlite3");
    // As 0.2.0 left it: its whole schema, and messages as its chat route stored them.
    let source = rusqlite::Connection::open(&database).unwrap();
    source
        .execute_batch(include_str!("testdata/control_0_2_0.sql"))
        .unwrap();
    source
        .execute_batch(
            r#"INSERT INTO session_messages VALUES ('old', 'user', 'remember the owls', NULL, NULL, NULL, 1.0);
             INSERT INTO session_messages VALUES ('old', 'assistant', NULL, '[{"id":"c1","name":"read","arguments":{"path":"owls.md"}}]', NULL, NULL, 2.0);
             INSERT INTO session_messages VALUES ('old', 'tool', 'three owls', NULL, 'c1', 'read', 3.0);
             INSERT INTO session_messages VALUES ('old', 'assistant', 'I will.', NULL, NULL, NULL, 4.0);
             INSERT INTO session_messages VALUES ('other', 'user', 'and the "larks" – 2', NULL, NULL, NULL, 5.0);
             INSERT INTO session_messages VALUES (NULL, 'user', 'whose?', NULL, NULL, NULL, 6.0);"#,
        )
        .unwrap();
    let written = table_text(&source, "session_messages");
    drop(source);

    let env = Env::start(&root, "control.sqlite3", ControlPlaneSettings::default());
    assert!(
        env.server
            .warnings()
            .iter()
            .any(|warning| warning.code == "session_not_imported"),
        "{:?}",
        env.server.warnings()
    );
    let (status, list) = env.json("GET", "/api/sessions", None).await;
    assert_eq!(status, 200, "{list}");
    assert!(list.to_string().contains("\"old\""), "{list}");
    let history = |id: &str| {
        let store = env.state.sessions.host().store().clone();
        serde_json::to_value(store.load_state(id).unwrap().unwrap().history).unwrap()
    };
    let text = |text: &str| json!([{"type": "text", "text": text}]);
    let owls = json!([
        {"role": "user", "content": text("remember the owls")},
        {"role": "assistant", "content": [],
         "tool_calls": [{"id": "c1", "name": "read", "arguments": {"path": "owls.md"}}]},
        {"role": "tool", "content": text("three owls"), "tool_call_id": "c1", "name": "read"},
        {"role": "assistant", "content": text("I will.")},
    ]);
    assert_eq!(history("old"), owls);
    assert_eq!(
        history("other"),
        json!([{"role": "user", "content": text("and the \"larks\" – 2")}])
    );
    let (status, forked) = env
        .json("POST", "/api/sessions/old/fork", Some(json!({})))
        .await;
    assert_eq!(status, 200, "{forked}");
    assert_eq!(history(forked["session_id"].as_str().unwrap()), owls);

    // the copy holds the messages as 0.2.0 wrote them
    let copy = rusqlite::Connection::open(root.join("control.sqlite3.before-0.2.1")).unwrap();
    assert_eq!(table_text(&copy, "session_messages"), written);
    env.stop();
}

/// A score keeps the `source` given with it, also in a control database made by 0.2.0, whose scores had
/// no such column.
#[tokio::test(flavor = "multi_thread")]
async fn a_score_keeps_its_source_in_a_0_2_0_control_database() {
    let root = std::env::temp_dir().join(format!("ish-score-source-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let source = rusqlite::Connection::open(root.join("control.sqlite3")).unwrap();
    source
        .execute_batch(include_str!("testdata/control_0_2_0.sql"))
        .unwrap();
    source
        .execute_batch(
            "INSERT INTO traces(trace_id, agent_name, start_time, status) VALUES ('t', 'a', 1.0, 'OK');
             INSERT INTO studio_scores(score_id, trace_id, name, value, created_at) VALUES ('old', 't', 'q', 1.0, 1.0);",
        )
        .unwrap();
    drop(source);

    let env = Env::start(&root, "control.sqlite3", ControlPlaneSettings::default());
    let (status, made) = env
        .json(
            "POST",
            "/api/traces/t/scores",
            Some(json!({"name": "q", "value": 0, "source": "studio"})),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    for path in ["/api/traces/t/scores", "/api/traces/t"] {
        let (status, reply) = env.json("GET", path, None).await;
        assert_eq!(status, 200, "{path}: {reply}");
        let scores = reply.get("scores").unwrap_or(&reply["trace"]["scores"]);
        let sources: Vec<(&str, &Value)> = scores
            .as_array()
            .unwrap()
            .iter()
            .map(|score| (score["score_id"].as_str().unwrap(), &score["source"]))
            .collect();
        assert_eq!(
            sources,
            [
                (made["score_id"].as_str().unwrap(), &json!("studio")),
                ("old", &Value::Null)
            ],
            "{path}"
        );
    }
    env.stop();
}

/// The skills of a folder added to a session are offered as commands and can be read in a turn,
/// as those of its own folder are.
#[tokio::test]
async fn the_skills_of_an_added_folder_are_the_sessions() {
    let root = policy_root("added-skills");
    for (folder, skill) in [("main", "own-skill"), ("added", "extra-skill")] {
        let at = root.join(folder).join(".agents/skills").join(skill);
        std::fs::create_dir_all(&at).unwrap();
        let text =
            format!("---\nname: {skill}\ndescription: Of {folder}\n---\nThe body of {skill}.\n");
        std::fs::write(at.join("SKILL.md"), text).unwrap();
    }
    let env = Env::start_with(
        &root,
        "control.sqlite3",
        hermetic(ControlPlaneSettings::default()),
    );
    let call = json!([{"id": "s", "name": "read_skill", "arguments": {"name": "extra-skill"}}]);
    let turns = json!([{ "tool_calls": call }, {"content": "done"}]);
    let agent = json!({"provider": "mock", "workspace_tools": true, "mock_responses": turns});
    let id = env
        .create(json!({"mode": "auto", "cwd": "main", "agent": agent, "commands": true}))
        .await;
    let set = Some(json!({"key": "skills", "value": true}));
    let (status, body) = env
        .json("PATCH", &format!("/api/sessions/{id}/config"), set)
        .await;
    assert_eq!(status, 200, "{body}");
    let added = ish_data_plane::paths::canonicalize(root.join("added")).unwrap();
    let folders = format!("/api/sessions/{id}/folders");
    let (status, body) = env
        .json("POST", &folders, Some(json!({"path": added})))
        .await;
    assert_eq!(status, 200, "{body}");
    let offered = || async {
        let history = format!("/api/sessions/{id}/history?limit=50");
        let (_, body) = env.json("GET", &history, None).await;
        let events = body["events"].as_array().unwrap().iter().rev();
        let last = events
            .filter(|event| event["kind"] == "available_commands")
            .map(|event| event["payload"].to_string())
            .next()
            .unwrap();
        (
            last.contains("\"own-skill\""),
            last.contains("\"extra-skill\""),
        )
    };
    assert_eq!(offered().await, (true, true));
    let events = env.prompt(&id, "go").await.until("turn_end").await;
    let read = events.iter().find(|e| e.event == "tool_end").unwrap();
    let result = read.data["payload"]["result"].to_string();
    assert!(result.contains("The body of extra-skill"), "{result}");

    let (status, body) = env
        .json(
            "POST",
            &format!("{folders}/remove"),
            Some(json!({"path": added})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered().await, (true, false));
    env.stop();
}

/// A skill of the workspace that a session does not offer is a warning of its turn, with why.
#[cfg(unix)]
#[tokio::test]
async fn a_turn_says_which_skills_of_the_workspace_it_leaves_out() {
    let outside = policy_root("skill-outside");
    std::fs::create_dir_all(&*outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "text").unwrap();
    let root = policy_root("skill-left-out");
    std::fs::create_dir_all(root.join("skills")).unwrap();
    std::os::unix::fs::symlink(&*outside, root.join("skills/far")).unwrap();
    let env = Env::start_with(
        &root,
        "control.sqlite3",
        hermetic(ControlPlaneSettings::default()),
    );
    let agent =
        json!({"provider": "mock", "workspace_tools": true, "mock_responses": [{"content": "hi"}]});
    let id = env.create(json!({"agent": agent})).await;
    let (status, body) = env
        .json(
            "PATCH",
            &format!("/api/sessions/{id}/config"),
            Some(json!({"key": "skills", "value": true})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let events = env.prompt(&id, "go").await.until("turn_end").await;
    let warning = &find(&events, "warning").data["payload"];
    assert_eq!(warning["code"], "skill_not_loaded", "{warning}");
    let message = warning["message"].as_str().unwrap();
    assert!(message.contains("skills/far/SKILL.md"), "{message}");
    assert!(message.contains("leads out of"), "{message}");
    env.stop();
}

/// An empty model is the session's default here; blanks are no name of a model and are refused.
#[tokio::test]
async fn a_model_of_blanks_is_refused() {
    let env = Env::new();
    let id = env.create(json!({"agent": fixture_agent()})).await;
    let path = format!("/api/sessions/{id}/config");
    let set = |value: &str| Some(json!({"key": "model", "value": value}));
    let (status, body) = env.json("PATCH", &path, set("   ")).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = env.json("PATCH", &path, set("")).await;
    assert_eq!(status, 200, "{body}");
    env.stop();
}

#[tokio::test]
async fn a_new_session_refuses_what_no_agent_declares_at_any_depth_and_a_stored_one_still_loads() {
    let root = std::env::temp_dir().join(format!("ish-session-agent-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let api = engine_api(&root);
    let factory = ServerSessionFactory::new(
        root.clone(),
        root.join("x.sqlite3"),
        ResolvedSettings::default(),
    );
    let create = |agent: Value| {
        let body = json!({"options": {"agent": agent}})
            .to_string()
            .into_bytes();
        api.handle(ApiRequest {
            method: "POST".into(),
            path: "/api/sessions".into(),
            query: None,
            headers: vec![],
            body,
            origin: None,
        })
    };
    // (the agent, what names the refused member, and whether an earlier session of it could be stored)
    for (agent, named, stored) in [
        (json!({"max_turn": 1}), "unknown option 'max_turn'", false),
        (
            json!({"budget": {"tokens": 1}}),
            "unknown option 'tokens'",
            false,
        ),
        (
            json!({"mock_responses": [{"contnet": "x"}]}),
            "unknown option 'contnet'",
            true,
        ),
        (
            json!({"mock_responses": [{"tool_calls": [{"nam": "x"}]}]}),
            "unknown option 'nam'",
            true,
        ),
        (
            json!({"mock_responses": [{"tool_calls": [{"name": 5}]}]}),
            "agent.mock_responses[0].tool_calls[0].name must be a string",
            true,
        ),
        (
            json!({"mock_tools": [{"name": "bash", "delay": 1}]}),
            "unknown option 'delay'",
            true,
        ),
    ] {
        let ApiReply::Json { status, body } = create(agent.clone()).await else {
            panic!("a refusal answers JSON");
        };
        assert_eq!(status, 400, "{agent}: {body}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains(named), "{agent}: {message}");
        // what a load asks of the agent a session was stored with
        assert_eq!(
            factory.admit(Some(&agent), None, &[]).is_ok(),
            stored,
            "{agent}"
        );
    }
    let ApiReply::Json { status, body } = create(fixture_agent()).await else {
        panic!("create answers JSON");
    };
    assert!(status < 300, "{body}");
    drop((api, factory));
    remove_test_root(&root);
}

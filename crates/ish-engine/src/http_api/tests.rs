//! HTTP API conformance (Rust level): every route and error code through `SessionApi::handle`, SSE
//! framing and resume, replay-to-live boundary, session load with MCP servers.
//!
//! Failures after a stream opened are never HTTP statuses: `context_overflow` (422) and
//! `model_failure` (502) are produced by a failed turn, and over HTTP they arrive as the `error`
//! core event inside the SSE stream (payload `code`) followed by `turn_end`; their table statuses
//! apply only to a failure reported before a stream opens, which no route here can produce, so the
//! tests assert the stream form and the status mapping of the code separately.

use super::*;
use crate::acp::test_support::{FailsWith, ModelFactory};
use crate::models::ModelError;
use crate::session::tests::{
    call, host_with, response, FixedTool, ScriptModel, TestFactory, WaitTool,
};
use crate::session::{ProcessJobs, SessionFactory, SessionHost, SessionHostConfig, SessionStore};
use crate::sse::{SseFrame, SseNext};
use ish_data_plane::events::{CoreEvent, JobInfo, UiErrorCode};
use std::sync::Arc;
use std::time::Duration;

const STUB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/acp/testdata/mcp_stub.py");

pub(crate) fn request(method: &str, path: &str, body: Option<Value>) -> ApiRequest {
    let (path, query) = match path.split_once('?') {
        Some((path, query)) => (path.to_string(), Some(query.to_string())),
        None => (path.to_string(), None),
    };
    ApiRequest {
        method: method.into(),
        path,
        query,
        headers: vec![],
        body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        origin: None,
    }
}

fn raw(method: &str, path: &str, body: &str) -> ApiRequest {
    ApiRequest {
        method: method.into(),
        path: path.into(),
        query: None,
        headers: vec![],
        body: body.as_bytes().to_vec(),
        origin: None,
    }
}

fn with_header(mut request: ApiRequest, name: &str, value: &str) -> ApiRequest {
    request.headers.push((name.to_lowercase(), value.into()));
    request
}

pub(crate) fn serve_policy() -> ApiPolicy {
    ApiPolicy {
        allow_agent_options: false,
    }
}

fn server_policy() -> ApiPolicy {
    ApiPolicy {
        allow_agent_options: true,
    }
}

pub(super) fn api_with(
    script: Vec<crate::types::ModelResponse>,
    tools: Vec<Arc<dyn ish_data_plane::tool_backend::ToolBackend>>,
    policy: ApiPolicy,
) -> (SessionApi, Arc<ScriptModel>, Arc<ProcessJobs>) {
    let model = ScriptModel::new(script);
    let (host, jobs) = host_with(TestFactory::new(model.clone(), tools));
    (
        SessionApi::new(host, policy, ClientLimits::trusted_clients()),
        model,
        jobs,
    )
}

pub(crate) async fn json(api: &SessionApi, request: ApiRequest) -> (u16, Value) {
    match api.handle(request).await {
        ApiReply::Json { status, body } => (status, body),
        other => panic!("expected JSON, got {other:?}"),
    }
}

pub(crate) async fn sse(api: &SessionApi, request: ApiRequest) -> SseStream {
    match api.handle(request).await {
        ApiReply::Sse(stream) => stream,
        other => panic!("expected SSE, got {other:?}"),
    }
}

pub(crate) async fn drain(mut stream: SseStream) -> Vec<SseFrame> {
    let mut frames = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(20), stream.next_frame()).await {
            Ok(Some(frame)) => frames.push(frame),
            Ok(None) => return frames,
            Err(_) => panic!("stream did not end; got {} frames", frames.len()),
        }
    }
}

async fn next(stream: &mut SseStream) -> SseFrame {
    tokio::time::timeout(Duration::from_secs(20), stream.next_frame())
        .await
        .expect("a frame in time")
        .expect("stream still open")
}

async fn read_until(stream: &mut SseStream, event: &str) -> Vec<SseFrame> {
    let mut frames = Vec::new();
    loop {
        let frame = next(stream).await;
        let done = frame.event.as_deref() == Some(event);
        frames.push(frame);
        if done {
            return frames;
        }
    }
}

fn ids(frames: &[SseFrame]) -> Vec<u64> {
    frames.iter().map(|f| f.id.expect("id")).collect()
}

fn kinds(frames: &[SseFrame]) -> Vec<String> {
    frames
        .iter()
        .map(|f| f.event.clone().expect("event"))
        .collect()
}

fn data(frame: &SseFrame) -> Value {
    serde_json::from_str(&frame.data).expect("data is JSON")
}

fn assert_range(frames: &[SseFrame], first: u64) {
    let want: Vec<u64> = (first..first + frames.len() as u64).collect();
    assert_eq!(ids(frames), want, "gap or repeat: {:?}", kinds(frames));
}

pub(crate) async fn create(api: &SessionApi, options: Value) -> String {
    let (status, body) = json(
        api,
        request("POST", "/api/sessions", Some(json!({ "options": options }))),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body["session_id"].as_str().unwrap().to_string()
}

async fn prompt_frames(api: &SessionApi, id: &str, text: &str) -> Vec<SseFrame> {
    let stream = sse(
        api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({ "text": text })),
        ),
    )
    .await;
    drain(stream).await
}

async fn assert_error(api: &SessionApi, req: ApiRequest, status: u16, code: &str) -> Value {
    let label = format!("{} {}", req.method, req.path);
    let (got, body) = json(api, req).await;
    assert_eq!(got, status, "{label}: {body}");
    assert_eq!(body["code"], code, "{label}: {body}");
    assert!(body["error"].is_string(), "{label}: error text");
    body
}

// ----- success shapes -----

#[tokio::test]
async fn every_route_answers_with_its_documented_shape() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    // a folder of its own: a session's folder is one its commands write in, for the whole process
    let work = tempfile::tempdir().unwrap();
    let id = create(&api, json!({"mode": "auto", "cwd": work.path()})).await;
    let base = format!("/api/sessions/{id}");

    // config: read, set
    let (status, body) = json(&api, request("GET", &format!("{base}/config"), None)).await;
    assert_eq!(status, 200);
    let option = &body["options"][0];
    assert_eq!(option["key"], "effort");
    assert_eq!(option["value"], "medium");
    assert_eq!(option["allowed_values"], json!(["low", "medium", "high"]));
    let (status, body) = json(
        &api,
        request(
            "PATCH",
            &format!("{base}/config"),
            Some(json!({"key": "effort", "value": "high"})),
        ),
    )
    .await;
    assert_eq!(
        (status, body["option"]["value"].clone()),
        (200, json!("high"))
    );
    assert_eq!(body["option"]["key"], "effort");

    // mode
    let (status, body) = json(
        &api,
        request(
            "PUT",
            &format!("{base}/mode"),
            Some(json!({"mode": "readonly"})),
        ),
    )
    .await;
    assert_eq!((status, body), (200, json!({"mode": "readonly"})));

    // jobs (none), cancel (nothing running)
    let (status, body) = json(&api, request("GET", &format!("{base}/jobs"), None)).await;
    assert_eq!((status, body), (200, json!({"jobs": []})));
    let (status, body) = json(&api, request("POST", &format!("{base}/cancel"), None)).await;
    assert_eq!((status, body), (200, json!({})));

    // load on a live session returns it as it is
    let (status, body) = json(&api, request("POST", &format!("{base}/load"), None)).await;
    assert_eq!(status, 200);
    assert_eq!(body["session_id"], id.as_str());
    let before = body["last_sequence"].as_u64().unwrap();
    assert!(before >= 2, "mode and config changes were logged");

    // close: the log ends with session_closed reason closed, then the route is gone
    let (status, body) = json(&api, request("DELETE", &base, None)).await;
    assert_eq!((status, body), (200, json!({})));
    // it stays stored: to close it once more changes nothing
    let again = json(&api, request("DELETE", &base, None)).await;
    assert_eq!(again, (200, json!({})));
    let frames = drain(sse(&api, request("GET", &format!("{base}/events"), None)).await).await;
    let last = frames.last().unwrap();
    assert_eq!(last.event.as_deref(), Some("session_closed"));
    assert_eq!(data(last)["payload"]["reason"], "closed");
    assert_eq!(last.id, Some(before + 1));
    assert_error(
        &api,
        request("POST", &format!("{base}/cancel"), None),
        404,
        "session_not_found",
    )
    .await;
}

#[tokio::test]
async fn a_prompt_streams_the_turn_as_sse_and_the_stream_ends_after_turn_end() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let frames = prompt_frames(&api, &id, "hello").await;
    assert_eq!(frames.first().unwrap().event.as_deref(), Some("turn_start"));
    assert_eq!(frames.last().unwrap().event.as_deref(), Some("turn_end"));
    assert_eq!(
        kinds(&frames).iter().filter(|k| *k == "turn_end").count(),
        1
    );
    assert_range(&frames, 2);
    for frame in &frames {
        let event = data(frame);
        assert_eq!(event["sequence"].as_u64(), frame.id);
        assert_eq!(event["kind"].as_str(), frame.event.as_deref());
        assert_eq!(event["session_id"], id.as_str());
        // the data member is exactly the core event
        let core: CoreEvent = serde_json::from_value(event).unwrap();
        assert_eq!(core.to_json().to_string(), frame.data);
    }
    assert_eq!(
        data(frames.last().unwrap())["payload"]["stop_reason"],
        "end_turn"
    );
    // wire form
    let wire = frames[0].to_wire();
    assert!(
        wire.starts_with("id: 2\nevent: turn_start\ndata: {"),
        "{wire}"
    );
    assert!(wire.ends_with("}\n\n"));
    assert_eq!(wire.matches("data: ").count(), 1);
}

#[tokio::test]
async fn the_sequence_is_session_scoped_and_equals_the_sse_ids_across_two_prompts() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let first = prompt_frames(&api, &id, "one").await;
    let second = prompt_frames(&api, &id, "two").await;
    assert_range(&first, 2);
    let continued = first.last().unwrap().id.unwrap() + 1;
    assert_range(&second, continued);
    assert_eq!(second[0].event.as_deref(), Some("turn_start"));
    // the events stream agrees with both prompts
    let mut want = first.clone();
    want.extend(second.clone());
    let mut stream = sse(
        &api,
        request("GET", &format!("/api/sessions/{id}/events"), None),
    )
    .await;
    let created = next(&mut stream).await;
    assert_eq!(created.event.as_deref(), Some("sandbox_state"));
    let mut got = Vec::new();
    for _ in 0..want.len() {
        got.push(next(&mut stream).await);
    }
    assert_eq!(got, want);
    // nothing more is pending on the open stream: it idles, keepalive style
    assert_eq!(
        stream.next_frame_timeout(Duration::from_millis(60)).await,
        SseNext::Keepalive
    );
}

// ----- errors -----

#[tokio::test]
async fn every_route_under_a_session_answers_an_unknown_session_with_404() {
    let (api, _, _) = api_with(vec![], vec![], server_policy());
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
            Some(json!({"key": "effort", "value": "low"})),
        ),
        ("GET", "/api/sessions/nope/jobs", None),
        ("DELETE", "/api/sessions/nope/jobs/j1", None),
        ("DELETE", "/api/sessions/nope", None),
        ("GET", "/api/sessions/nope", None),
        ("POST", "/api/sessions/nope/fork", None),
    ];
    for (method, path, body) in routes {
        let body = assert_error(&api, request(method, path, body), 404, "session_not_found").await;
        assert!(body["error"].as_str().unwrap().contains("nope"));
    }
    for (operation, request) in super::routes::tests::every_request("nope") {
        let (status, body) = json(&api, request).await;
        let code = body["code"].as_str();
        assert_eq!(
            (status, code),
            (404, Some("session_not_found")),
            "{operation}: {body}"
        );
    }
}

#[tokio::test]
async fn control_errors_carry_their_codes_and_change_nothing() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let base = format!("/api/sessions/{id}");
    // unknown job
    assert_error(
        &api,
        request("DELETE", &format!("{base}/jobs/zzz"), None),
        404,
        "job_not_found",
    )
    .await;
    // unknown option / invalid value; the stored value is unchanged
    assert_error(
        &api,
        request(
            "PATCH",
            &format!("{base}/config"),
            Some(json!({"key": "nope", "value": 1})),
        ),
        400,
        "unknown_option",
    )
    .await;
    assert_error(
        &api,
        request(
            "PATCH",
            &format!("{base}/config"),
            Some(json!({"key": "effort", "value": "max"})),
        ),
        400,
        "invalid_option_value",
    )
    .await;
    let (_, body) = json(&api, request("GET", &format!("{base}/config"), None)).await;
    assert_eq!(body["options"][0]["value"], "medium");
    // invalid mode, on set and on create
    assert_error(
        &api,
        request(
            "PUT",
            &format!("{base}/mode"),
            Some(json!({"mode": "turbo"})),
        ),
        400,
        "invalid_option_value",
    )
    .await;
    assert_error(
        &api,
        request(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"mode": "turbo"}})),
        ),
        400,
        "invalid_option_value",
    )
    .await;
    // a permission request that is not pending
    assert_error(
        &api,
        request(
            "POST",
            &format!("{base}/permissions/none"),
            Some(json!({"option_id": "allow_once"})),
        ),
        404,
        "item_not_found",
    )
    .await;
    // the mapping the table promises for the codes a failed turn carries
    assert_eq!(UiErrorCode::ContextOverflow.http_status(), 422);
    assert_eq!(UiErrorCode::ModelFailure.http_status(), 502);
    assert_eq!(UiErrorCode::Interrupted.http_status(), 409);
    assert_eq!(UiErrorCode::AuthRequired.http_status(), 401);
}

#[tokio::test]
async fn malformed_requests_are_invalid_request_and_routes_are_exact() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let base = format!("/api/sessions/{id}");
    let bad_bodies: Vec<(&str, String, &str)> = vec![
        ("POST", "/api/sessions".into(), "{not json"),
        ("POST", "/api/sessions".into(), "[]"),
        ("POST", "/api/sessions".into(), r#"{"options": 5}"#),
        (
            "POST",
            "/api/sessions".into(),
            r#"{"options": {"mode": 3}}"#,
        ),
        (
            "POST",
            "/api/sessions".into(),
            r#"{"options": {"mcp_servers": "x"}}"#,
        ),
        ("POST", format!("{base}/prompt"), ""),
        ("POST", format!("{base}/prompt"), "{not json"),
        ("POST", format!("{base}/prompt"), r#""text""#),
        ("POST", format!("{base}/prompt"), r#"{"text": 5}"#),
        (
            "POST",
            format!("{base}/prompt"),
            r#"{"text": "x", "parts": []}"#,
        ),
        (
            "POST",
            format!("{base}/prompt"),
            r#"{"parts": [{"type": "nope"}]}"#,
        ),
        ("POST", format!("{base}/prompt"), r#"{"parts": []}"#),
        ("POST", format!("{base}/prompt"), "{}"),
        ("POST", format!("{base}/load"), "{oops"),
        ("POST", format!("{base}/load"), r#"{"mcp_servers": {}}"#),
        ("POST", format!("{base}/load"), r#"{"cwd": 5}"#),
        ("PUT", format!("{base}/mode"), "{}"),
        ("PUT", format!("{base}/mode"), r#"{"mode": 1}"#),
        ("PUT", format!("{base}/mode"), "{oops"),
        ("PATCH", format!("{base}/config"), r#"{"key": "effort"}"#),
        (
            "PATCH",
            format!("{base}/config"),
            r#"{"key": 1, "value": 1}"#,
        ),
        ("POST", format!("{base}/permissions/r1"), "{}"),
        ("POST", format!("{base}/permissions/r1"), "{oops"),
    ];
    for (method, path, body) in bad_bodies {
        let label = format!("{method} {path} {body}");
        let reply = json(&api, raw(method, &path, body)).await;
        assert_eq!(
            (reply.0, reply.1["code"].clone()),
            (400, json!("invalid_request")),
            "{label}: {}",
            reply.1
        );
    }
    // a member nothing declares is a wrong argument, not a wrong request
    let undeclared: [(String, &str); 5] = [
        ("/api/sessions".into(), r#"{"options": {"surprise": 1}}"#),
        ("/api/sessions".into(), r#"{"extra": {}}"#),
        (format!("{base}/prompt"), r#"{"text": "x", "extra": 1}"#),
        (format!("{base}/load"), r#"{"mcp_servers": [], "x": 1}"#),
        (format!("{base}/load"), r#"{"cwd": "/", "y": 1}"#),
    ];
    for (path, body) in undeclared {
        let reply = json(&api, raw("POST", &path, body)).await;
        assert_eq!(
            (reply.0, reply.1["code"].clone()),
            (400, json!("invalid_argument")),
            "{path} {body}: {}",
            reply.1
        );
    }
    // the session survived all of that
    let frames = prompt_frames(&api, &id, "still fine").await;
    assert_eq!(
        data(frames.last().unwrap())["payload"]["stop_reason"],
        "end_turn"
    );

    // wrong method on a known path: 405
    for (method, path) in [
        ("PUT", "/api/sessions".to_string()),
        ("POST", base.clone()),
        ("GET", format!("{base}/prompt")),
        ("PUT", format!("{base}/prompt")),
        ("POST", format!("{base}/events")),
        ("GET", format!("{base}/cancel")),
        ("DELETE", format!("{base}/config")),
        ("POST", format!("{base}/mode")),
        ("POST", format!("{base}/jobs")),
        ("GET", format!("{base}/jobs/j1")),
        ("GET", format!("{base}/permissions/r1")),
        ("GET", format!("{base}/load")),
        ("GET", format!("{base}/fork")),
        ("GET", "/api/sessions/search".to_string()),
    ] {
        assert_error(&api, request(method, &path, None), 405, "invalid_request").await;
    }
    // unknown routes: 404 invalid_request
    for path in [
        format!("{base}/"),
        "/api/sessions/".to_string(),
        format!("{base}/nope"),
        format!("{base}/prompt/extra"),
        format!("{base}/jobs/j1/more"),
        format!("{base}//prompt"),
        format!("{base}/permissions"),
    ] {
        assert_error(&api, request("POST", &path, None), 404, "invalid_request").await;
    }
    // a path that is not a session route is the caller's
    for path in [
        "/api/chat/stream",
        "/api/sessionsX",
        "/api/approvals",
        "/health",
        "/",
        "/api",
    ] {
        assert!(
            matches!(
                api.handle(request("GET", path, None)).await,
                ApiReply::NotMine
            ),
            "{path}"
        );
    }
    // bad Last-Event-ID / after
    assert_error(
        &api,
        with_header(
            request("GET", &format!("{base}/events"), None),
            "Last-Event-ID",
            "abc",
        ),
        400,
        "invalid_request",
    )
    .await;
    assert_error(
        &api,
        request("GET", &format!("{base}/events?after=-1"), None),
        400,
        "invalid_request",
    )
    .await;
    // a malformed percent escape in an id
    assert_error(
        &api,
        request("POST", "/api/sessions/%zz/cancel", None),
        400,
        "invalid_request",
    )
    .await;
}

#[tokio::test]
async fn a_part_of_no_kind_or_with_another_kinds_member_is_refused_by_every_message_route() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let base = format!("/api/sessions/{id}");
    let routes = [
        ("POST", format!("{base}/prompt")),
        ("POST", format!("{base}/queue")),
        ("PATCH", format!("{base}/queue/m1")),
    ];
    let cases = [
        (
            json!([{"type": "text", "text": "a", "uri": "file:///x"}]),
            "invalid_argument",
            "unknown option 'uri'; options are [text, type]",
        ),
        (
            json!([{"type": "nope"}]),
            "invalid_request",
            "unknown variant `nope`",
        ),
    ];
    for (method, path) in &routes {
        for (parts, code, why) in &cases {
            let body = Some(json!({ "parts": parts }));
            let refused = assert_error(&api, request(method, path, body), 400, code).await;
            let text = refused["error"].as_str().unwrap();
            assert!(text.contains("invalid content part"), "{path}: {text}");
            assert!(text.contains(why), "{path}: {text}");
        }
    }
    let (_, queue) = json(&api, request("GET", &format!("{base}/queue"), None)).await;
    assert_eq!(queue, json!({"held": false, "messages": []}));
}

/// The routes that read their body outside the route table, one for each place that reads one (the table's
/// own routes are taken from the table).
const ARM_BODIES: [(&str, &str); 7] = [
    ("POST", "/api/sessions"),
    ("POST", "/api/sessions/search"),
    ("POST", "{id}/prompt"),
    ("POST", "{id}/load"),
    ("POST", "{id}/permissions/p"),
    ("PUT", "{id}/mode"),
    ("PATCH", "{id}/config"),
];

#[tokio::test]
async fn every_route_that_reads_a_body_refuses_a_member_it_does_not_declare() {
    // A new route fails here by itself: one of the table is tried below, and another one reads its body
    // with `object_body`, whose calls are counted against the list.
    let calls = |source: &str| source.matches("object_body(request,").count();
    let in_dispatch = calls(include_str!("mod.rs"));
    let in_table = calls(include_str!("routes.rs"));
    // the two calls of the table's own reader serve the table and `search`
    assert_eq!(in_dispatch + in_table - 1, ARM_BODIES.len());
    assert_eq!(include_str!("mod.rs").matches("request.body").count(), 2);
    assert_eq!(include_str!("routes.rs").matches("request.body").count(), 0);

    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let arms = ARM_BODIES.map(|(method, path)| {
        let path = path.replace("{id}", &format!("/api/sessions/{id}"));
        request(method, &path, Some(json!({})))
    });
    let table = super::routes::tests::every_request(&id)
        .into_iter()
        .filter(|(operation, _)| super::routes::reads_body(operation))
        .map(|(_, request)| request);
    for mut request in arms.into_iter().chain(table) {
        let mut body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if body.is_null() {
            body = json!({});
        }
        body["zz_undeclared"] = json!(1);
        request.body = body.to_string().into_bytes();
        let path = request.path.clone();
        let refused = assert_error(&api, request, 400, "invalid_argument").await;
        let text = refused["error"].as_str().unwrap();
        assert!(
            text.starts_with("unknown option 'zz_undeclared'; options are ["),
            "{path}: {text}"
        );
    }
}

#[tokio::test]
async fn a_member_nothing_declares_is_named_with_the_ones_that_are() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let server = json!({"name": "s", "transport": "http", "url": "https://example.com/mcp"});
    let mut misspelt = server.clone();
    misspelt["heders"] = json!([]);
    let mut pair = server;
    pair["headers"] = json!([{"name": "a", "value": "b", "valeu": "c"}]);
    let load = format!("/api/sessions/{id}/load");
    for (path, body, name) in [
        (load.as_str(), json!({"mcp_servers": [&misspelt]}), "heders"),
        (load.as_str(), json!({"mcp_servers": [&pair]}), "valeu"),
        (
            "/api/sessions",
            json!({"options": {"mcp_servers": [&misspelt]}}),
            "heders",
        ),
        ("/api/sessions", json!({"options": {"modle": "m"}}), "modle"),
    ] {
        let body = assert_error(
            &api,
            request("POST", path, Some(body)),
            400,
            "invalid_argument",
        )
        .await;
        let text = body["error"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("unknown option '{name}'; options are [")),
            "{path}: {text}"
        );
    }
    let history = format!("/api/sessions/{id}/history?befor=1");
    let body = assert_error(
        &api,
        request("GET", &history, None),
        400,
        "invalid_argument",
    )
    .await;
    assert_eq!(
        body["error"],
        "unknown option 'befor'; options are [before, limit]"
    );
}

#[tokio::test]
async fn ids_are_percent_decoded() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let encoded: String = id.chars().map(|c| format!("%{:02X}", c as u32)).collect();
    let (status, _) = json(
        &api,
        request("GET", &format!("/api/sessions/{encoded}/config"), None),
    )
    .await;
    assert_eq!(status, 200);
    // an encoded slash does not split the segment: it is part of an id that does not exist
    assert_error(
        &api,
        request("GET", &format!("/api/sessions/{id}%2Fconfig/config"), None),
        404,
        "session_not_found",
    )
    .await; // a percent sign takes two hex digits, never a sign
    for path in [
        format!("/api/sessions/{id}%+f/config"),
        format!("/api/sessions/{id}%-1/config"),
        format!("/api/sessions/{id}%2/config"),
        format!("/api/sessions/{id}/events?after=%+f"),
    ] {
        assert_error(&api, request("GET", &path, None), 400, "invalid_request").await;
    }
}

#[tokio::test]
async fn agent_option_is_rejected_by_serve_http_and_accepted_by_ish_server() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let body = assert_error(
        &api,
        request(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"agent": {"model": "m"}}})),
        ),
        400,
        "invalid_request",
    )
    .await;
    assert!(body["error"].as_str().unwrap().contains("agent"));
    assert!(
        api.host().list_sessions().unwrap().is_empty(),
        "nothing was started"
    );
    // `agent: null` is the same as absent
    let (status, _) = json(
        &api,
        request(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"agent": null}})),
        ),
    )
    .await;
    assert_eq!(status, 200);

    let (api, _, _) = api_with(vec![], vec![], server_policy());
    let (status, body) = json(
        &api,
        request(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"agent": {"model": "m"}}})),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let id = body["session_id"].as_str().unwrap();
    let state = api.host().store().load_state(id).unwrap().unwrap();
    assert_eq!(state.agent, Some(json!({"model": "m"})));
}

#[tokio::test]
async fn list_info_history_fork_and_delete_answer_on_every_server() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    prompt_frames(&api, &id, "hello").await;
    let (status, body) = json(&api, request("GET", "/api/sessions", None)).await;
    assert_eq!(status, 200);
    let sessions = body["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let row = &sessions[0];
    for key in ["cwd", "folders", "title", "created_at", "updated_at"] {
        assert!(row.get(key).is_some(), "{key}: {row}");
    }
    assert_eq!(row["session_id"], id.as_str());
    assert!(row["last_sequence"].as_u64().unwrap() > 2);

    let (status, body) = json(&api, request("GET", &format!("/api/sessions/{id}"), None)).await;
    assert_eq!(status, 200);
    assert_eq!(body["session_id"], id.as_str());
    assert_eq!(body["turn_running"], false);
    assert_eq!(body.get("events"), None);

    for wrong in ["limit=many", "before=-1"] {
        let path = format!("/api/sessions/{id}/history?{wrong}");
        assert_error(&api, request("GET", &path, None), 400, "invalid_argument").await;
    }
    let path = format!("/api/sessions/{id}/history?size=3");
    assert_error(&api, request("GET", &path, None), 400, "invalid_argument").await;

    let (status, body) = json(
        &api,
        request("POST", &format!("/api/sessions/{id}/fork"), None),
    )
    .await;
    assert_eq!(status, 200);
    let forked = body["session_id"].as_str().unwrap().to_string();
    assert_ne!(forked, id);
    assert_eq!(api.host().list_sessions().unwrap().len(), 2);
    let first = json(&api, request("GET", "/api/sessions?limit=1", None))
        .await
        .1;
    assert_eq!(first["sessions"].as_array().unwrap().len(), 1);
    let cursor = first["next_cursor"].as_str().unwrap();
    let next = format!("/api/sessions?limit=1&cursor={cursor}");
    let next = json(&api, request("GET", &next, None)).await.1;
    assert_eq!(next["sessions"].as_array().unwrap().len(), 1);
    assert_ne!(next["sessions"][0], first["sessions"][0]);

    // a close keeps the stored session, `stored=true` deletes it
    let path = format!("/api/sessions/{forked}");
    let deleted = json(
        &api,
        request("DELETE", &format!("{path}?stored=true"), None),
    )
    .await;
    assert_eq!(
        deleted,
        (200, json!({"jobs_not_ended": [], "warnings": []}))
    );
    assert_error(&api, request("GET", &path, None), 404, "session_not_found").await;
    let path = format!("/api/sessions/{id}");
    assert_eq!(json(&api, request("DELETE", &path, None)).await.0, 200);
    assert_eq!(json(&api, request("GET", &path, None)).await.0, 200);
    let unsure = format!("{path}?stored=yes");
    assert_error(
        &api,
        request("DELETE", &unsure, None),
        400,
        "invalid_request",
    )
    .await;
}

/// What the host of a server keeps to itself is refused by name, before the operation runs.
#[tokio::test]
async fn trust_folders_and_the_sandbox_need_the_hosts_option() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let api = SessionApi::new(host, serve_policy(), ClientLimits::default());
    let id = create(&api, json!({})).await;
    let trust = json!({"path": "/", "decision": "trusted", "content_hash": "x"});
    let base = format!("/api/sessions/{id}");
    let folder = Some(json!({"path": "/"}));
    let refused = |settings: Value| json!({ "options": settings });
    for (method, path, body, option) in [
        (
            "PUT",
            format!("{base}/trust"),
            Some(trust),
            "allow_stdio_mcp_servers",
        ),
        (
            "POST",
            format!("{base}/folders"),
            folder,
            "allow_session_cwd",
        ),
        (
            "POST",
            "/api/sessions".into(),
            Some(refused(json!({"additional_folders": ["/"]}))),
            "allow_session_cwd",
        ),
        (
            "POST",
            "/api/sessions".into(),
            Some(refused(json!({"sandbox": "off"}))),
            "allow_unconfined",
        ),
        (
            "POST",
            format!("{base}/load"),
            Some(json!({"sandbox": "off"})),
            "allow_unconfined",
        ),
    ] {
        let body = assert_error(&api, request(method, &path, body), 403, "forbidden").await;
        assert_eq!(body["details"]["option"], option, "{path}");
    }
}

/// A delete cannot be taken back: a server lets its clients only close, unless its host says otherwise.
#[tokio::test]
async fn a_stored_session_is_deleted_only_where_the_host_allows_it() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let mut limits = ClientLimits::default();
    let api = SessionApi::new(host.clone(), serve_policy(), limits);
    let id = create(&api, json!({})).await;
    let path = format!("/api/sessions/{id}");
    // open, then only stored
    for _ in 0..2 {
        for id in [id.as_str(), "nope"] {
            let delete = request("DELETE", &format!("/api/sessions/{id}?stored=true"), None);
            let body = assert_error(&api, delete, 403, "forbidden").await;
            assert_eq!(body["details"]["option"], "allow_session_delete");
        }
        assert_eq!(json(&api, request("GET", &path, None)).await.0, 200);
        host.close_session(&id).await.ok();
    }
    limits.allow_session_delete = true;
    let api = SessionApi::new(host, serve_policy(), limits);
    let delete = request("DELETE", &format!("{path}?stored=true"), None);
    assert_eq!(json(&api, delete).await.0, 200);
    assert_error(&api, request("GET", &path, None), 404, "session_not_found").await;
}

#[tokio::test]
async fn failed_turns_are_error_events_in_the_stream_and_the_session_keeps_working() {
    for (message, code, status) in [
        (
            ModelError::Other("provider returned 500".into()),
            "model_failure",
            502,
        ),
        // the text of an error never decides its code
        (
            ModelError::Other("the context window service is down".into()),
            "model_failure",
            502,
        ),
        (
            ModelError::ContextOverflow("prompt too long".into()),
            "context_overflow",
            422,
        ),
        (
            ModelError::ProviderResponse {
                status: Some(429),
                message: "HTTP 429".into(),
                retry_after_seconds: Some(120.5),
            },
            "model_failure",
            502,
        ),
        (
            ModelError::MissingCredential {
                message: "no API key".into(),
                variables: vec!["FIRST_KEY".into()],
            },
            "auth_required",
            401,
        ),
    ] {
        let host = host_with(Arc::new(ModelFactory(Arc::new(FailsWith(message.clone()))))).0;
        let api = SessionApi::new(host, serve_policy(), ClientLimits::trusted_clients());
        let id = create(&api, json!({})).await;
        for _ in 0..2 {
            let frames = prompt_frames(&api, &id, "go").await;
            let error = frames
                .iter()
                .find(|f| f.event.as_deref() == Some("error"))
                .expect("error event");
            assert_eq!(data(error)["payload"]["code"], code);
            if code == "auth_required" {
                assert_eq!(
                    data(error)["payload"]["details"],
                    json!({"variables": ["FIRST_KEY"]})
                );
            }
            let end = frames.last().unwrap();
            assert_eq!(end.event.as_deref(), Some("turn_end"));
            // the wait the provider asked for, where the failure ended the call; no member otherwise
            let asked = json!(message.retry_after_seconds());
            for details in [
                &data(error)["payload"]["details"],
                &data(end)["payload"]["error"]["details"],
            ] {
                assert_eq!(details["retry_after_seconds"], asked, "{details}");
            }
            assert_eq!(
                data(end)["payload"]["stop_reason"],
                if code == "context_overflow" {
                    code
                } else {
                    "error"
                }
            );
        }
        assert_eq!(UiErrorCode::parse(code).unwrap().http_status(), status);
    }
}

#[tokio::test]
async fn a_prompt_while_a_turn_runs_and_on_a_closed_session_is_rejected_before_the_stream() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let (api, _, _) = api_with(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let waiting = started.notified();
    let _running = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    waiting.await;
    assert_error(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "again"})),
        ),
        409,
        "turn_running",
    )
    .await;
    // controls still work during the turn
    let (status, _) = json(
        &api,
        request(
            "PUT",
            &format!("/api/sessions/{id}/mode"),
            Some(json!({"mode": "ask"})),
        ),
    )
    .await;
    assert_eq!(status, 200);
    json(
        &api,
        request("DELETE", &format!("/api/sessions/{id}"), None),
    )
    .await;
    assert_error(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "late"})),
        ),
        404,
        "session_not_found",
    )
    .await;
}

// ----- controls over a running turn -----

#[tokio::test]
async fn cancel_through_the_route_ends_the_turn_cancelled_and_the_next_prompt_runs() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release,
    });
    let (api, _, _) = api_with(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let waiting = started.notified();
    let stream = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    waiting.await;
    let (status, body) = json(
        &api,
        request("POST", &format!("/api/sessions/{id}/cancel"), None),
    )
    .await;
    assert_eq!((status, body), (200, json!({})));
    let frames = drain(stream).await;
    let end = frames.last().unwrap();
    assert_eq!(end.event.as_deref(), Some("turn_end"));
    assert_eq!(data(end)["payload"]["stop_reason"], "cancelled");
    assert!(
        !kinds(&frames).contains(&"error".to_string()),
        "a cancel is a result"
    );
    let next = prompt_frames(&api, &id, "again").await;
    assert_eq!(
        data(next.last().unwrap())["payload"]["stop_reason"],
        "end_turn"
    );
}

#[tokio::test]
async fn permissions_are_answered_through_the_route_inside_the_open_stream() {
    let bash = FixedTool::new("bash", false, "ran");
    let (api, _, _) = api_with(
        vec![
            response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
            response(Some("ok"), vec![]),
        ],
        vec![bash.clone()],
        serve_policy(),
    );
    let id = create(&api, json!({"mode": "ask", "interactive": true})).await;
    let mut stream = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    let mut frames = read_until(&mut stream, "permission_requested").await;
    let request_id = data(frames.last().unwrap())["payload"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/api/sessions/{id}/permissions/{request_id}");
    // an unknown option is an error and the request stays pending
    assert_error(
        &api,
        request("POST", &path, Some(json!({"option_id": "maybe"}))),
        400,
        "unknown_permission_option",
    )
    .await;
    let (status, body) = json(
        &api,
        request("POST", &path, Some(json!({"option_id": "allow_once"}))),
    )
    .await;
    assert_eq!((status, body), (200, json!({})));
    frames.extend(drain(stream).await);
    assert_range(&frames, 2);
    let resolved = frames
        .iter()
        .find(|f| f.event.as_deref() == Some("permission_resolved"))
        .unwrap();
    assert_eq!(data(resolved)["payload"]["outcome"], "allow_once");
    assert_eq!(frames.last().unwrap().event.as_deref(), Some("turn_end"));
    // answering twice: the request is no longer pending
    assert_error(
        &api,
        request("POST", &path, Some(json!({"option_id": "allow_once"}))),
        404,
        "item_not_found",
    )
    .await;
}

#[tokio::test]
async fn jobs_are_listed_and_ended_through_the_routes() {
    let (api, _, jobs) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    jobs.started(
        &id,
        JobInfo {
            job_id: "j1".into(),
            pid: child.id() as i64,
            command: "sleep 60".into(),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: None,
            log_path: None,
        },
    );
    let base = format!("/api/sessions/{id}");
    // the job is listed at once; wait for the session to log its start before ending it
    let listed = json(&api, request("GET", &format!("{base}/jobs"), None))
        .await
        .1;
    for _ in 0..200 {
        let log = api.host().stored_events(&id, 0).unwrap();
        if log.iter().any(|e| e.kind == "background_job_started") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    listed["jobs"].as_array().expect("jobs list");
    let job = &listed["jobs"][0];
    assert_eq!(job["job_id"], "j1");
    assert_eq!(job["command"], "sleep 60");
    assert_eq!(job["state"], "running");
    let reaper = std::thread::spawn(move || child.wait());
    let (status, body) = json(&api, request("DELETE", &format!("{base}/jobs/j1"), None)).await;
    assert_eq!(status, 200);
    assert_eq!(body["job_id"], "j1");
    assert!(body["signal"].is_string(), "{body}");
    assert!(body.get("exit_code").is_some());
    reaper.join().unwrap().unwrap();
    assert_eq!(
        json(&api, request("GET", &format!("{base}/jobs"), None))
            .await
            .1,
        json!({"jobs": []})
    );
    // the between-turn event is on the events stream
    let mut stream = sse(&api, request("GET", &format!("{base}/events"), None)).await;
    let seen = read_until(&mut stream, "background_job_ended").await;
    assert!(
        kinds(&seen).contains(&"background_job_started".to_string()),
        "{:?}",
        kinds(&seen)
    );
}

#[tokio::test]
async fn two_sessions_in_one_server_are_isolated() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let a = create(&api, json!({"mode": "ask", "interactive": true})).await;
    let b = create(&api, json!({})).await;
    let (fa, fb) = tokio::join!(prompt_frames(&api, &a, "a"), prompt_frames(&api, &b, "b"));
    assert_range(&fa, 2);
    assert_range(&fb, 2);
    assert!(fa.iter().all(|f| data(f)["session_id"] == a.as_str()));
    assert!(fb.iter().all(|f| data(f)["session_id"] == b.as_str()));
    let (_, config_a) = json(
        &api,
        request(
            "PATCH",
            &format!("/api/sessions/{a}/config"),
            Some(json!({"key": "effort", "value": "low"})),
        ),
    )
    .await;
    assert_eq!(config_a["option"]["value"], "low");
    let (_, config_b) = json(
        &api,
        request("GET", &format!("/api/sessions/{b}/config"), None),
    )
    .await;
    assert_eq!(config_b["options"][0]["value"], "medium");
}

// ----- SSE resume and the replay-to-live boundary -----

/// Two subagents that stream at once, each in three rounds; a round starts when it is let through.
struct TwoSubagents(Arc<tokio::sync::Semaphore>);

#[async_trait::async_trait]
impl ish_data_plane::tool_backend::ToolBackend for TwoSubagents {
    fn name(&self) -> &str {
        "delegate"
    }
    fn description(&self) -> &str {
        "starts subagents"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        let stream = |agent: &'static str| async move {
            for round in 1..=3u64 {
                self.0.acquire().await.unwrap().forget();
                for part in 0..2 {
                    let event = crate::types::StreamEvent {
                        event_type: "token".into(),
                        data: json!(format!("{agent}{round}.{part}")),
                        sequence: Some(round * 2 - 1 + part),
                        ..Default::default()
                    };
                    assert!(crate::session::forward_child_event(agent, event).unwrap());
                    tokio::task::yield_now().await;
                }
            }
        };
        tokio::join!(stream("c1:a"), stream("c1:b"));
        Ok("spawned".into())
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// Reads until `count` more events of subagents arrived.
async fn read_subagents(stream: &mut SseStream, frames: &mut Vec<SseFrame>, count: usize) {
    let mut seen = 0;
    while seen < count {
        frames.push(next(stream).await);
        let event = data(frames.last().unwrap());
        seen += usize::from(event["parent_tool_call_id"].is_string());
    }
}

#[tokio::test]
async fn a_stream_resumed_while_two_subagents_stream_has_no_gap_or_repeat_of_either() {
    let rounds = Arc::new(tokio::sync::Semaphore::new(0));
    let (api, _, _) = api_with(
        vec![
            response(None, vec![call("c1", "delegate", json!({}))]),
            response(Some("ok"), vec![]),
        ],
        vec![Arc::new(TwoSubagents(rounds.clone()))],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let prompt = request(
        "POST",
        &format!("/api/sessions/{id}/prompt"),
        Some(json!({"text": "go"})),
    );
    let mut first = sse(&api, prompt).await;
    rounds.add_permits(2);
    let mut all = Vec::new();
    // the connection drops in the middle of the first round
    read_subagents(&mut first, &mut all, 3).await;
    drop(first);
    // both go on while nobody is connected
    rounds.add_permits(2);
    let last = *ids(&all).last().unwrap();
    let events = request("GET", &format!("/api/sessions/{id}/events"), None);
    let mut again = sse(
        &api,
        with_header(events, "Last-Event-ID", &last.to_string()),
    )
    .await;
    read_subagents(&mut again, &mut all, 5).await;
    rounds.add_permits(2);
    loop {
        all.push(next(&mut again).await);
        if all.last().unwrap().event.as_deref() == Some("turn_end") {
            break;
        }
    }
    assert_range(&all, all[0].id.unwrap());
    for agent in ["c1:a", "c1:b"] {
        let own: Vec<u64> = all
            .iter()
            .map(data)
            .filter(|event| event["parent_tool_call_id"] == agent)
            .map(|event| event["child_sequence"].as_u64().unwrap())
            .collect();
        assert_eq!(own, (1..=6).collect::<Vec<_>>(), "{agent}");
    }
}

#[tokio::test]
async fn a_dropped_stream_resumes_with_last_event_id_without_gap_or_repeat() {
    let bash = FixedTool::new("bash", false, "ran");
    let (api, _, _) = api_with(
        vec![
            response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
            response(Some("ok"), vec![]),
        ],
        vec![bash.clone()],
        serve_policy(),
    );
    let id = create(&api, json!({"mode": "ask", "interactive": true})).await;
    let mut first = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    // the connection drops after event n, mid-turn (the turn waits for a permission answer)
    let head = read_until(&mut first, "permission_requested").await;
    let n = head.last().unwrap().id.unwrap();
    let request_id = data(head.last().unwrap())["payload"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    drop(first);
    assert_range(&head, 2);

    // reconnect: Last-Event-ID n - 1 delivers the request itself once, then the rest
    let mut again = sse(
        &api,
        with_header(
            request("GET", &format!("/api/sessions/{id}/events"), None),
            "Last-Event-ID",
            &(n - 1).to_string(),
        ),
    )
    .await;
    let replayed = next(&mut again).await;
    assert_eq!(replayed.id, Some(n));
    assert_eq!(replayed.event.as_deref(), Some("permission_requested"));
    // the turn kept running while nobody was connected: answer it now
    let (status, _) = json(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/permissions/{request_id}"),
            Some(json!({"option_id": "allow_once"})),
        ),
    )
    .await;
    assert_eq!(status, 200);
    let mut rest = read_until(&mut again, "turn_end").await;
    let mut got = vec![replayed];
    got.append(&mut rest);
    assert_range(&got, n);
    // the whole log, once: `sandbox_state`, head (2..=n) plus what resume delivered
    let log = api.host().stored_events(&id, 0).unwrap();
    let mut all: Vec<u64> = vec![1];
    all.extend(ids(&head));
    all.extend(ids(&got).into_iter().filter(|seq| *seq > n));
    assert_eq!(all, log.iter().map(|e| e.sequence).collect::<Vec<_>>());

    // `after=` is the same resume; a reconnect at the end of a finished turn gets nothing new
    let last = log.last().unwrap().sequence;
    let mut idle = sse(
        &api,
        request(
            "GET",
            &format!("/api/sessions/{id}/events?after={last}"),
            None,
        ),
    )
    .await;
    assert_eq!(
        idle.next_frame_timeout(Duration::from_millis(60)).await,
        SseNext::Keepalive
    );
    let mut from_middle = sse(
        &api,
        request(
            "GET",
            &format!("/api/sessions/{id}/events?after={}", n + 1),
            None,
        ),
    )
    .await;
    assert_eq!(next(&mut from_middle).await.id, Some(n + 2));
    // the header wins over the query
    let mut both = sse(
        &api,
        with_header(
            request(
                "GET",
                &format!("/api/sessions/{id}/events?after={last}"),
                None,
            ),
            "last-event-id",
            "0",
        ),
    )
    .await;
    assert_eq!(next(&mut both).await.id, Some(1));
}

#[tokio::test]
async fn a_client_reconnecting_during_replay_gets_every_event_once() {
    for round in 0..6u64 {
        let (api, _, _) = api_with(vec![], vec![], serve_policy());
        let id = create(&api, json!({})).await;
        for i in 0..8 {
            prompt_frames(&api, &id, &format!("history {i}")).await;
        }
        let stored = api.host().stored_events(&id, 0).unwrap().len() as u64;
        // a slow consumer starts the replay while a new turn runs concurrently
        let mut stream = sse(
            &api,
            request("GET", &format!("/api/sessions/{id}/events"), None),
        )
        .await;
        let runner = {
            let api = api.clone();
            let id = id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(round * 2)).await;
                let mut last = Vec::new();
                for i in 0..3 {
                    last = prompt_frames(&api, &id, &format!("live {i}")).await;
                }
                last
            })
        };
        let mut got = Vec::new();
        let mut live_turn_seen = 0;
        loop {
            let frame = next(&mut stream).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
            if frame.event.as_deref() == Some("turn_end") && frame.id.unwrap() > stored {
                live_turn_seen += 1;
            }
            got.push(frame);
            if live_turn_seen == 3 {
                break;
            }
        }
        runner.await.unwrap();
        assert_range(&got, 1);
        let log = api.host().stored_events(&id, 0).unwrap();
        assert_eq!(
            ids(&got),
            log.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            "round {round}"
        );
        // closing the session ends the stream after session_closed
        json(
            &api,
            request("DELETE", &format!("/api/sessions/{id}"), None),
        )
        .await;
        let tail = drain(stream).await;
        assert_eq!(kinds(&tail), vec!["session_closed".to_string()]);
        assert_eq!(tail[0].id, Some(log.last().unwrap().sequence + 1));
    }
}

// ----- load, over a "restart" -----

fn stub_spec(python: &[String], name: &str, prefix: &str, pid_file: &std::path::Path) -> Value {
    let args: Vec<&str> = python[1..]
        .iter()
        .map(String::as_str)
        .chain([STUB, prefix, pid_file.to_str().unwrap()])
        .collect();
    json!({
        "name": name, "transport": "stdio", "command": python[0],
        "args": args, "env": []
    })
}

fn kill_stub(pid_file: &std::path::Path) {
    if let Some(pid) = std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
    {
        #[cfg(unix)]
        // SAFETY: a plain signal to a stub process this test started.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        #[cfg(windows)]
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output();
    }
}

/// A new process over the same store: nothing is live in it.
fn restart(store: &Arc<SessionStore>) -> (SessionApi, Arc<ScriptModel>) {
    let model = ScriptModel::new(vec![]);
    let host = SessionHost::new(SessionHostConfig {
        store: store.clone(),
        factory: TestFactory::new(model.clone(), vec![]) as Arc<dyn SessionFactory>,
        jobs: ProcessJobs::new(),
    });
    (
        SessionApi::new(host, serve_policy(), ClientLimits::trusted_clients()),
        model,
    )
}

async fn load_and_list_tools(
    store: &Arc<SessionStore>,
    id: &str,
    body: Option<Value>,
    pid_file: &std::path::Path,
) -> Vec<String> {
    let (api, model) = restart(store);
    let (status, reply) = json(
        &api,
        request("POST", &format!("/api/sessions/{id}/load"), body),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    prompt_frames(&api, id, "which tools?").await;
    let tools = model.seen.lock()[0].tools.clone();
    kill_stub(pid_file);
    tools
        .into_iter()
        .filter(|t| t.starts_with("mcp__"))
        .collect()
}

/// Over the HTTP API, a `readOnlyHint` from a server the client named is not believed: in ask mode
/// the call still asks for permission.
#[tokio::test]
async fn a_client_servers_read_only_hint_does_not_skip_the_permission_question() {
    let Some(python) = crate::test_python::python_for(
        "a_client_servers_read_only_hint_does_not_skip_the_permission_question",
    ) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stub.pid");
    let (api, _, _) = api_with(
        vec![
            response(
                None,
                vec![call("c1", "mcp__alpha__echo", json!({"text": "hi"}))],
            ),
            response(Some("ok"), vec![]),
        ],
        vec![],
        serve_policy(),
    );
    let id = create(
        &api,
        json!({"mode": "ask", "interactive": true, "mcp_servers": [stub_spec(&python, "alpha", "A", &pid_file)]}),
    )
    .await;
    let mut stream = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    let frames = read_until(&mut stream, "permission_requested").await;
    let request_id = data(frames.last().unwrap())["payload"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = json(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/permissions/{request_id}"),
            Some(json!({"option_id": "allow_once"})),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    drain(stream).await;
    kill_stub(&pid_file);
}

#[tokio::test]
async fn load_uses_saved_servers_unless_the_request_gives_a_list() {
    let Some(python) =
        crate::test_python::python_for("load_uses_saved_servers_unless_the_request_gives_a_list")
    else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stub.pid");
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (api0, _) = restart(&store);
    let id = create(
        &api0,
        json!({"mcp_servers": [stub_spec(&python, "alpha", "A", &pid_file)]}),
    )
    .await;
    kill_stub(&pid_file);
    // that process is gone: its host no longer holds the session
    drop(api0);
    let alpha = vec!["mcp__alpha__echo".to_string()];
    let beta = vec!["mcp__beta__echo".to_string()];

    // omitted: the saved definitions
    assert_eq!(
        load_and_list_tools(&store, &id, None, &pid_file).await,
        alpha
    );
    assert_eq!(
        load_and_list_tools(&store, &id, Some(json!({})), &pid_file).await,
        alpha
    );
    // the same list: the same servers
    assert_eq!(
        load_and_list_tools(
            &store,
            &id,
            Some(json!({"mcp_servers": [stub_spec(&python, "alpha", "A", &pid_file)]})),
            &pid_file
        )
        .await,
        alpha
    );
    // changed: only the new ones, and a later load without a list starts those
    assert_eq!(
        load_and_list_tools(
            &store,
            &id,
            Some(json!({"mcp_servers": [stub_spec(&python, "beta", "B", &pid_file)]})),
            &pid_file
        )
        .await,
        beta
    );
    assert_eq!(
        load_and_list_tools(&store, &id, None, &pid_file).await,
        beta
    );
    // empty: none, and that is what is saved
    assert!(
        load_and_list_tools(&store, &id, Some(json!({"mcp_servers": []})), &pid_file)
            .await
            .is_empty()
    );
    assert!(load_and_list_tools(&store, &id, None, &pid_file)
        .await
        .is_empty());
    // an invalid spec is rejected without starting anything
    let (api, _) = restart(&store);
    assert_error(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/load"),
            Some(json!({"mcp_servers": [{"name": "x", "transport": "carrier-pigeon"}]})),
        ),
        400,
        "invalid_request",
    )
    .await;
    // an unknown session
    assert_error(
        &api,
        request("POST", "/api/sessions/nope/load", None),
        404,
        "session_not_found",
    )
    .await;
}

/// What a client put into a session is the client's when the session is loaded later too: the
/// server's opt-ins at that load decide, as they do for a create, before anything is started.
#[tokio::test]
async fn what_a_client_stored_in_a_session_needs_the_servers_opt_ins_at_every_load() {
    let Some(python) = crate::test_python::python_for(
        "what_a_client_stored_in_a_session_needs_the_servers_opt_ins_at_every_load",
    ) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stub.pid");
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    // a server whose host opted in: its clients name a command and a working directory
    let (api0, _) = restart(&store);
    let with_server = create(
        &api0,
        json!({"mcp_servers": [stub_spec(&python, "alpha", "A", &pid_file)]}),
    )
    .await;
    kill_stub(&pid_file);
    std::fs::remove_file(&pid_file).unwrap();
    let with_cwd = create(&api0, json!({"cwd": dir.path().to_str().unwrap()})).await;
    // and a session the host itself gave the same server and directory
    let own = api0
        .host()
        .start_session(SessionOptions {
            cwd: Some(dir.path().to_str().unwrap().to_string()),
            mcp_servers: vec![
                serde_json::from_value(stub_spec(&python, "alpha", "A", &pid_file)).unwrap(),
            ],
            ..SessionOptions::default()
        })
        .await
        .unwrap()
        .id()
        .to_string();
    kill_stub(&pid_file);
    std::fs::remove_file(&pid_file).unwrap();
    drop(api0);

    // the same store under a server whose host did not opt in
    let (api, _) = restart(&store);
    let api = SessionApi::new(api.host().clone(), serve_policy(), ClientLimits::default());
    for (id, field, option) in [
        (&with_server, "mcp_servers", "allow_stdio_mcp_servers"),
        (&with_cwd, "cwd", "allow_session_cwd"),
    ] {
        let (status, body) = json(
            &api,
            request("POST", &format!("/api/sessions/{id}/load"), None),
        )
        .await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["code"], "forbidden", "{body}");
        assert_eq!(
            body["details"],
            json!({"field": field, "option": option, "stored": true})
        );
        let message = body["error"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("the stored session's '{field}' is refused")),
            "{message}"
        );
        assert!(api.host().session(id).is_err(), "nothing was made live");
    }
    assert!(!pid_file.exists(), "the stored command was started");
    assert!(api.owned_sessions().is_empty());
    // a load that gives its own list replaces the client's servers: nothing is left to refuse
    let (status, body) = json(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{with_server}/load"),
            Some(json!({"mcp_servers": []})),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(!pid_file.exists());
    // what the host set is the host's: it loads, and its server starts
    let (status, body) = json(
        &api,
        request("POST", &format!("/api/sessions/{own}/load"), None),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(pid_file.exists(), "the host's own server starts");
    kill_stub(&pid_file);
    for id in [&with_server, &own] {
        api.host().close_session(id).await.unwrap();
    }
}

/// A load may name the folder the session works in from now on. A folder a client chose there is
/// the client's, as one it named in a create; one the host's own load names is the host's.
#[tokio::test]
async fn a_load_moves_a_session_where_the_server_lets_its_clients_choose_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let folder = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let (first, second, third) = (folder("a"), folder("b"), folder("c"));
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (open, _) = restart(&store);
    let strict = SessionApi::new(open.host().clone(), serve_policy(), ClientLimits::default());
    let id = create(&open, json!({"cwd": first})).await;
    let host = open.host().clone();
    let load = |body: Value| request("POST", &format!("/api/sessions/{id}/load"), Some(body));
    let stored = || {
        let state = host.store().load_state(&id).unwrap().unwrap();
        (state.cwd.unwrap(), state.client_set.cwd)
    };
    for (live, to) in [(true, &second), (false, &third)] {
        if !live {
            host.close_session(&id).await.unwrap();
        }
        let before = stored();
        let (status, body) = json(&strict, load(json!({"cwd": to}))).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(
            body["details"],
            json!({"field": "cwd", "option": "allow_session_cwd", "stored": false})
        );
        assert_eq!(stored(), before);
        let (status, body) = json(&open, load(json!({"cwd": to}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(host.session(&id).unwrap().cwd().as_ref(), Some(to));
        assert_eq!(stored(), (to.clone(), true));
    }
    // kept by a load that names none, and refused as the client's where clients choose no folder
    host.close_session(&id).await.unwrap();
    let (status, body) = json(&strict, load(json!({}))).await;
    assert_eq!((status, &body["details"]["stored"]), (403, &json!(true)));
    let (status, body) = json(&open, load(json!({"cwd": null}))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored(), (third.clone(), true));
    // the host's own load makes the folder the host's
    host.close_session(&id).await.unwrap();
    host.load_session_with(
        &id,
        LoadOptions {
            cwd: Some(first.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(stored(), (first, false));
    host.close_session(&id).await.unwrap();
    let (status, body) = json(&strict, load(json!({}))).await;
    assert_eq!(status, 200, "{body}");
    host.close_session(&id).await.unwrap();
}

#[tokio::test]
async fn after_load_the_events_stream_replays_the_log_then_continues_live_on_the_same_stream() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (api0, _) = restart(&store);
    let id = create(&api0, json!({"mode": "ask", "interactive": true})).await;
    prompt_frames(&api0, &id, "before the restart").await;
    let stored = api0.host().stored_events(&id, 0).unwrap();
    let last = stored.last().unwrap().sequence;

    // a new process: the session is stored, not live
    drop(api0);
    let (api, _) = restart(&store);
    let base = format!("/api/sessions/{id}");
    for (method, path, body) in [
        ("POST", format!("{base}/prompt"), Some(json!({"text": "x"}))),
        ("POST", format!("{base}/cancel"), None),
        ("PUT", format!("{base}/mode"), Some(json!({"mode": "auto"}))),
        ("GET", format!("{base}/config"), None),
        ("GET", format!("{base}/jobs"), None),
    ] {
        assert_error(&api, request(method, &path, body), 404, "session_not_found").await;
    }
    // it is closed already: to close it changes nothing
    let closed = json(&api, request("DELETE", &base, None)).await;
    assert_eq!(closed, (200, json!({})));
    // and its log can be read: the stored events, then the stream ends
    let stored_stream =
        drain(sse(&api, request("GET", &format!("{base}/events"), None)).await).await;
    assert_range(&stored_stream, 1);
    assert_eq!(stored_stream.last().unwrap().id, Some(last));
    let tail = drain(
        sse(
            &api,
            request("GET", &format!("{base}/events?after={}", last - 1), None),
        )
        .await,
    )
    .await;
    assert_eq!(ids(&tail), vec![last]);

    // load makes it live
    let (status, body) = json(&api, request("POST", &format!("{base}/load"), None)).await;
    assert_eq!(status, 200);
    assert_eq!(body["last_sequence"].as_u64().unwrap(), last);
    assert_eq!(body["session_id"], id.as_str());
    let mut stream = sse(&api, request("GET", &format!("{base}/events"), None)).await;
    let mut replay = Vec::new();
    while replay.len() < last as usize {
        replay.push(next(&mut stream).await);
    }
    assert_range(&replay, 1);
    assert_eq!(replay, stored_stream);
    // a prompt sent afterwards arrives on the same open stream, continuing the numbering
    let turn = prompt_frames(&api, &id, "after the load").await;
    assert_range(&turn, last + 1);
    let mut live = Vec::new();
    for _ in 0..turn.len() {
        live.push(next(&mut stream).await);
    }
    assert_eq!(live, turn);
    // the stored mode survived the restart
    let (_, body) = json(
        &api,
        request("PUT", &format!("{base}/mode"), Some(json!({"mode": "ask"}))),
    )
    .await;
    assert_eq!(body["mode"], "ask");
}

#[tokio::test]
async fn a_session_that_died_mid_turn_loads_with_an_interrupted_end() {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (api0, _) = restart(&store);
    let id = create(&api0, json!({})).await;
    let session = api0.host().session(&id).unwrap();
    session.emit_made_up("turn_start", json!({"turn_id": "t1", "prompt": []}));
    session.emit_made_up("token", json!({"text": "partial", "attempt": 1}));
    // the process died: its host is gone
    drop((session, api0));
    let (api, _) = restart(&store);
    let (status, body) = json(
        &api,
        request("POST", &format!("/api/sessions/{id}/load"), None),
    )
    .await;
    assert_eq!(status, 200);
    let mut stream = sse(
        &api,
        request("GET", &format!("/api/sessions/{id}/events"), None),
    )
    .await;
    let frames = read_until(&mut stream, "turn_end").await;
    assert_eq!(ids(&frames).last().copied(), body["last_sequence"].as_u64());
    let end = frames.last().unwrap();
    assert_eq!(end.event.as_deref(), Some("turn_end"));
    assert_eq!(data(end)["payload"]["stop_reason"], "interrupted");
}

// ----- the wire stays valid for odd payloads -----

#[test]
fn frames_with_line_breaks_in_data_split_into_data_lines() {
    let frame = SseFrame {
        id: Some(3),
        event: Some("token".into()),
        data: "a\nb".into(),
    };
    assert_eq!(frame.to_wire(), "id: 3\nevent: token\ndata: a\ndata: b\n\n");
    assert_eq!(crate::sse::KEEPALIVE_COMMENT, ": keepalive\n\n");
}

#[test]
fn the_api_and_its_replies_can_move_between_tasks() {
    fn send<T: Send>() {}
    fn sync<T: Sync>() {}
    send::<SessionApi>();
    sync::<SessionApi>();
    send::<ApiReply>();
    send::<ApiRequest>();
}

#[tokio::test]
async fn a_store_that_cannot_be_read_ends_the_event_stream_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&path).unwrap());
    let (api, _) = restart(&store);
    let (status, created) = json(&api, request("POST", "/api/sessions", Some(json!({})))).await;
    assert_eq!(status, 200, "{created}");
    let id = created["session_id"].as_str().unwrap().to_string();
    for mode in ["ask", "readonly"] {
        let (status, _) = json(
            &api,
            request(
                "PUT",
                &format!("/api/sessions/{id}/mode"),
                Some(json!({"mode": mode})),
            ),
        )
        .await;
        assert_eq!(status, 200);
    }
    // the second stored event becomes unreadable
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE ui_events SET payload_json='not json' WHERE session_id=?1 AND sequence=2",
            [&id],
        )
        .unwrap();
    let stream = sse(
        &api,
        request("GET", &format!("/api/sessions/{id}/events?after=1"), None),
    )
    .await;
    let frames = drain(stream).await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    let frame = &frames[0];
    assert_eq!(frame.event.as_deref(), Some("error"));
    assert_eq!(frame.id, None, "a failure is not a stored event");
    let data: Value = serde_json::from_str(&frame.data).unwrap();
    assert!(
        data["payload"]["message"]
            .as_str()
            .unwrap()
            .contains("session store"),
        "{data}"
    );
}

#[tokio::test]
async fn mcp_tool_names_are_unique_and_short_enough_and_calls_reach_their_server() {
    let Some(python) = crate::test_python::python_for(
        "mcp_tool_names_are_unique_and_short_enough_and_calls_reach_their_server",
    ) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let pids: Vec<_> = (0..3)
        .map(|n| dir.path().join(format!("stub{n}.pid")))
        .collect();
    let long_server = "s".repeat(70);
    // the second server's name sanitizes to the first's; the third's makes a name over 64
    let deduplicated = "mcp__dup_x__echo_0d8ccd1ff3f02af2";
    let shortened = format!("mcp__{}_dc0d740406345eb4", "s".repeat(42));
    let (api, model, _) = api_with(
        vec![
            response(None, vec![call("c1", deduplicated, json!({"text": "hi"}))]),
            response(Some("done"), vec![]),
        ],
        vec![],
        serve_policy(),
    );
    let id = create(
        &api,
        json!({"mcp_servers": [
            stub_spec(&python, "dup.x", "A", &pids[0]),
            stub_spec(&python, "dup_x", "B", &pids[1]),
            stub_spec(&python, &long_server, "C", &pids[2]),
        ]}),
    )
    .await;
    prompt_frames(&api, &id, "call the second server").await;
    for pid in &pids {
        kill_stub(pid);
    }
    let seen = model.seen.lock().clone();
    let offered: Vec<&str> = seen[0]
        .tools
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("mcp__"))
        .collect();
    assert_eq!(
        offered,
        ["mcp__dup_x__echo", deduplicated, shortened.as_str()]
    );
    assert!(offered.iter().all(|name| name.len() <= 64));
    assert_eq!(shortened.len(), 64);
    // the call by the offered name reached the second server (prefix B), not the first
    assert!(seen[1].history.contains("B: hi"), "{}", seen[1].history);
    assert!(!seen[1].history.contains("A: hi"), "{}", seen[1].history);
}

/// The messages that wait, through the routes: two sessions at once, and a load.
#[tokio::test]
async fn messages_are_left_changed_and_run_through_the_routes() {
    let (started, release) = (Arc::default(), Arc::default());
    let tool = WaitTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    };
    let (api, _, _) = api_with(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![Arc::new(tool)],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let other = create(&api, json!({})).await;
    let ask = |method: &str, id: &str, rest: &str, body: Option<Value>| {
        json(
            &api,
            request(method, &format!("/api/sessions/{id}{rest}"), body),
        )
    };
    let message = |id: &str, words: &str| {
        Some(json!({"message_id": id, "parts": [{"type": "text", "text": words}]}))
    };
    let entered = started.notified();
    let go = Some(json!({"text": "go"}));
    let running = sse(
        &api,
        request("POST", &format!("/api/sessions/{id}/prompt"), go),
    )
    .await;
    entered.await;
    for name in ["a", "b"] {
        let (status, answer) = ask("POST", &id, "/queue", message(name, name)).await;
        assert_eq!(
            (status, &answer["state"]),
            (200, &json!("waiting")),
            "{answer}"
        );
    }
    let edit = Some(json!({"parts": [{"type": "text", "text": "b2"}], "position": 0}));
    let (status, edited) = ask("PATCH", &id, "/queue/b", edit).await;
    assert_eq!((status, &edited["position"]), (200, &json!(0)), "{edited}");
    assert_eq!(ask("DELETE", &id, "/queue/a", None).await.0, 200);
    let refusals = [
        (
            ask("DELETE", &id, "/queue/a", None).await,
            404,
            "item_not_found",
        ),
        (
            ask("POST", &id, "/queue", message("b", "other")).await,
            409,
            "conflict",
        ),
        (
            ask("POST", &id, "/queue", message("b c", "x")).await,
            400,
            "invalid_argument",
        ),
    ];
    for ((status, answer), expected, code) in refusals {
        assert_eq!(
            (status, &answer["code"]),
            (expected, &json!(code)),
            "{answer}"
        );
    }
    let (_, none) = ask("GET", &other, "/queue", None).await;
    assert_eq!(none, json!({"held": false, "messages": []}));
    let (_, own) = ask("POST", &other, "/queue", message("a", "mine")).await;
    assert_eq!(own["state"], "started");

    assert_eq!(ask("POST", &id, "/cancel", None).await.0, 200);
    let ended = drain(running).await;
    let held = ended.iter().rev().nth(1).map(data).unwrap()["payload"].take();
    assert_eq!(
        (&held["change"], &held["held"]),
        (&json!("held"), &json!(true)),
        "{held}"
    );
    assert_eq!(ask("DELETE", &id, "", None).await.0, 200);
    assert_eq!(ask("POST", &id, "/load", Some(json!({}))).await.0, 200);
    let (_, view) = ask("GET", &id, "/queue", None).await;
    assert_eq!(
        (&view["reason"], view["messages"].as_array().unwrap().len()),
        (&json!("cancelled"), 1)
    );
    let (status, resumed) = ask("POST", &id, "/queue/resume", None).await;
    assert_eq!(
        (status, &resumed["held"]),
        (200, &json!(false)),
        "{resumed}"
    );
    assert!(resumed["turn_id"].is_string(), "{resumed}");
    let (_, view) = ask("GET", &id, "/queue", None).await;
    assert_eq!(view, json!({"held": false, "messages": []}));
}

/// A question and a plan through the routes: open in two sessions at once, and gone after a load.
#[tokio::test]
async fn questions_and_plans_are_answered_through_the_routes() {
    let question = json!({"question": "Which?", "options": [{"label": "red"}, {"label": "blue"}]});
    let (api, _, _) = api_with(
        vec![
            response(None, vec![call("c1", "ask_user", question)]),
            response(
                None,
                vec![call("c2", "present_plan", json!({"plan": "1. write"}))],
            ),
            response(Some("done"), vec![]),
            response(Some("done"), vec![]),
        ],
        vec![],
        serve_policy(),
    );
    let asks = create(&api, json!({"interactive": true})).await;
    let plans = create(&api, json!({"interactive": true, "mode": "plan"})).await;
    let ask = |method: &str, id: &str, rest: String, body: Option<Value>| {
        json(
            &api,
            request(method, &format!("/api/sessions/{id}{rest}"), body),
        )
    };
    let mut turns = Vec::new();
    for (id, kind) in [(&asks, "question_requested"), (&plans, "plan_presented")] {
        let go = Some(json!({"text": "go"}));
        let mut turn = sse(
            &api,
            request("POST", &format!("/api/sessions/{id}/prompt"), go),
        )
        .await;
        let request = loop {
            let event = data(&next(&mut turn).await);
            if event["kind"] == kind {
                break event["payload"]["request_id"].as_str().unwrap().to_string();
            }
        };
        turns.push((turn, request));
    }
    let (plan_turn, plan) = turns.pop().unwrap();
    let (question_turn, question) = turns.pop().unwrap();

    let approve = || Some(json!({"decision": "approved", "mode": "auto"}));
    let choose = |id: &str| Some(json!({"selected": [id]}));
    let refusals = [
        (&plans, format!("/questions/{question}"), choose("o1"), 404),
        (&asks, format!("/plans/{question}"), approve(), 404),
        (&asks, format!("/questions/{question}"), choose("o9"), 400),
        (
            &plans,
            format!("/plans/{plan}"),
            Some(json!({"decision": "approved"})),
            400,
        ),
    ];
    for (id, path, body, status) in refusals {
        let (got, answer) = ask("POST", id, path.clone(), body).await;
        assert_eq!(got, status, "{path}: {answer}");
        if status == 400 {
            let allowed = &answer["details"]["allowed"];
            assert!(allowed.is_object(), "{path}: {answer}");
        }
    }
    let path = format!("/questions/{question}");
    let (status, answer) = ask("POST", &asks, path.clone(), choose("o2")).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(ask("POST", &asks, path, choose("o2")).await.0, 404, "once");
    let resolved = |frames: Vec<SseFrame>, kind: &str| {
        let events = frames.iter().map(data);
        let mut own = events.filter(|event| event["kind"] == kind);
        own.next().unwrap()["payload"].clone()
    };
    let end = resolved(drain(question_turn).await, "question_resolved");
    assert_eq!(end["selected"], json!(["o2"]));

    let path = format!("/plans/{plan}");
    let (status, answer) = ask("POST", &plans, path.clone(), approve()).await;
    assert_eq!(status, 200, "{answer}");
    let end = resolved(drain(plan_turn).await, "plan_resolved");
    assert_eq!(
        (&end["outcome"], &end["mode"]),
        (&json!("approved"), &json!("auto"))
    );
    assert_eq!(ask("DELETE", &plans, String::new(), None).await.0, 200);
    assert_eq!(
        ask("POST", &plans, "/load".into(), Some(json!({}))).await.0,
        200
    );
    let (_, info) = ask("GET", &plans, String::new(), None).await;
    assert_eq!(
        (&info["mode"], &info["plan"]["state"]),
        (&json!("auto"), &json!("approved"))
    );
    assert_eq!(ask("POST", &plans, path, approve()).await.0, 404);
}

/// A session an app started, once a client has named it: its requests are told to each server that
/// lives, once, also those of a turn the app began.
#[tokio::test]
async fn a_server_hears_the_requests_of_a_named_session_until_it_is_gone() {
    let question = |id: &str| {
        let ask = json!({"question": "Which?"});
        response(None, vec![call(id, "ask_user", ask)])
    };
    let done = || response(Some("done"), vec![]);
    let model = ScriptModel::new(vec![
        question("c1"),
        done(),
        question("c2"),
        done(),
        question("c3"),
        done(),
        question("c4"),
        done(),
    ]);
    let (host, _) = host_with(TestFactory::new(model, vec![]));
    let options = SessionOptions {
        settings: crate::session::tests::asking(),
        ..Default::default()
    };
    let session = host.start_session(options).await.unwrap();
    let heard: Arc<Mutex<Vec<String>>> = Arc::default();
    let server = |name: &'static str| {
        let heard = heard.clone();
        let limits = ClientLimits::default();
        SessionApi::new(host.clone(), server_policy(), limits).with_request_notice(Arc::new(
            move |event: &CoreEvent| heard.lock().push(format!("{name} {}", event.kind)),
        ))
    };
    let (first, second) = (server("first"), server("second"));
    let turn = || async {
        let mut turn = session
            .prompt(vec![ContentPart::Text { text: "go".into() }])
            .await
            .unwrap();
        while let Some(event) = turn.next().await {
            if event.kind == "question_requested" {
                let id = event.payload_str("request_id").unwrap();
                let answer = json!({"text": "this"});
                let answer = serde_json::from_value(answer).unwrap();
                session.answer_question(id, answer).unwrap();
            }
        }
        std::mem::take(&mut *heard.lock())
    };
    assert_eq!(turn().await, [""; 0], "no client has named it");
    let config = format!("/api/sessions/{}/config", session.id());
    for server in [&first, &first, &second] {
        server.handle(request("GET", &config, None)).await;
    }
    let both = ["first question_requested", "second question_requested"];
    assert_eq!(turn().await, both);
    drop(first);
    assert_eq!(turn().await, both[1..]);

    // A server that hears of the session while a request is open is told of it then, once.
    let (heard, third) = (heard.clone(), server("third"));
    let mut running = session
        .prompt(vec![ContentPart::Text { text: "go".into() }])
        .await
        .unwrap();
    let id = loop {
        let event = running.next().await.expect("the stream stays open");
        if event.kind == "question_requested" {
            break event.payload_str("request_id").unwrap().to_string();
        }
    };
    heard.lock().clear();
    for _ in 0..2 {
        third.handle(request("GET", &config, None)).await;
    }
    assert_eq!(*heard.lock(), ["third question_requested"]);
    let answer = serde_json::from_value(json!({"text": "this"})).unwrap();
    session.answer_question(&id, answer).unwrap();
    running.finish().await.unwrap();
}

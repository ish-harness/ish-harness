//! A server's hold on the sessions its clients start: the cap, idle expiry, closing them with the
//! server, and what session options its clients may use.

use super::tests::{api_with, create, json, request, serve_policy, sse};
use super::*;
use crate::session::lifecycle_tests::{gated_host, hold_load_lock, load_waits_or, quiet_factory};
use crate::session::tests::{call, response, ScriptModel, TestFactory, WaitTool};
use crate::session::SessionStore;
use crate::sse::SseFrame;
use futures::FutureExt;

fn limited(api: SessionApi, limits: ClientLimits) -> SessionApi {
    SessionApi::new(api.host().clone(), api.policy(), limits)
}

fn closed_reason(api: &SessionApi, id: &str) -> Option<String> {
    api.host()
        .store()
        .load_state(id)
        .unwrap()
        .unwrap()
        .closed_reason
}

#[tokio::test]
async fn creates_and_loads_over_the_cap_are_refused_with_503_until_a_session_closes() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(
        api,
        ClientLimits {
            max_sessions: 2,
            ..ClientLimits::trusted_clients()
        },
    );
    let first = create(&api, json!({})).await;
    let second = create(&api, json!({})).await;
    let (status, body) = json(&api, request("POST", "/api/sessions", None)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["code"], "invalid_request");
    assert_eq!(body["details"]["max_sessions"], 2);
    assert!(body["error"].as_str().unwrap().contains("limit of 2"));
    // a load of a live session takes no slot
    let (status, _) = json(
        &api,
        request("POST", &format!("/api/sessions/{first}/load"), None),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = json(
        &api,
        request("DELETE", &format!("/api/sessions/{second}"), None),
    )
    .await;
    assert_eq!(status, 200);
    let third = create(&api, json!({})).await;
    // loading the closed one would make a third live session
    let (status, body) = json(
        &api,
        request("POST", &format!("/api/sessions/{second}/load"), None),
    )
    .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(api.owned_sessions().len(), 2);
    for id in [first, third] {
        api.host().close_session(&id).await.unwrap();
    }
    let (status, _) = json(
        &api,
        request("POST", &format!("/api/sessions/{second}/load"), None),
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn an_idle_session_is_closed_and_stays_loadable() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(
        api,
        ClientLimits {
            idle_timeout: Some(Duration::from_millis(50)),
            ..ClientLimits::trusted_clients()
        },
    );
    let id = create(&api, json!({})).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while api.host().session(&id).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the idle session was never closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(closed_reason(&api, &id).as_deref(), Some("idle"));
    let log = api.host().stored_events(&id, 0).unwrap();
    assert_eq!(log.last().unwrap().payload["reason"], "idle");
    let (status, body) = json(
        &api,
        request("POST", &format!("/api/sessions/{id}/load"), None),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    api.host().close_session(&id).await.unwrap();
}

#[tokio::test]
async fn a_session_is_idle_only_with_no_turn_no_reader_no_holder_and_no_activity() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: release.clone(),
    });
    let (api, _, _) = api_with(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let session = api.host().session(&id).unwrap();
    assert!(session.is_idle_for(Duration::ZERO));
    assert!(!session.is_idle_for(Duration::from_secs(3600)));
    {
        let _reader = session.events(None);
        assert!(!session.is_idle_for(Duration::ZERO), "a reader is attached");
    }
    assert!(session.is_idle_for(Duration::ZERO), "the reader left");
    {
        let _hold = session.hold();
        assert!(
            !session.is_idle_for(Duration::ZERO),
            "an SDK handle holds it"
        );
    }
    assert!(session.is_idle_for(Duration::ZERO), "the handle was let go");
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
    drop(stream);
    assert!(!session.is_idle_for(Duration::ZERO), "a turn is running");
    session.cancel();
    release.notify_waiters();
    let idle = async {
        while !session.is_idle_for(Duration::ZERO) {
            tokio::task::yield_now().await;
        }
    };
    let idle = tokio::time::timeout(Duration::from_secs(20), idle).await;
    idle.expect("idle again once the turn has ended");
    api.host().close_session(&id).await.unwrap();
}

#[tokio::test]
async fn closing_the_server_closes_its_sessions_but_not_one_an_sdk_handle_holds() {
    let started = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let (api, _, _) = api_with(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        serve_policy(),
    );
    let busy = create(&api, json!({})).await;
    let held = create(&api, json!({})).await;
    let hold = api.host().session(&held).unwrap().hold();
    // the application's own session on the same host is not the server's
    let own = api
        .host()
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let waiting = started.notified();
    let mut stream = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{busy}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    waiting.await;
    api.close_sessions(SESSION_CLOSE_DEADLINE).await;
    assert_eq!(closed_reason(&api, &busy).as_deref(), Some("server_closed"));
    assert!(api.host().session(&busy).is_err());
    let mut last = None;
    while let Some(frame) = stream.next_frame().await {
        last = Some(frame);
    }
    let last = last.unwrap();
    assert_eq!(last.event.as_deref(), Some("turn_end"));
    assert_eq!(
        serde_json::from_str::<Value>(&last.data).unwrap()["payload"]["stop_reason"],
        "cancelled"
    );
    assert!(!api.host().session(&held).unwrap().is_closed());
    assert!(!own.is_closed());
    let (status, _) = json(&api, request("POST", "/api/sessions", None)).await;
    assert_eq!(status, 503, "a closed server starts no session");
    drop(hold);
    api.host().close_session(&held).await.unwrap();
    own.close().await;
}

#[tokio::test]
async fn untrusted_clients_cannot_name_stdio_or_private_mcp_servers_or_a_cwd() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(api, ClientLimits::default());
    let refused = [
        (
            json!({"mcp_servers": [{"name": "s", "transport": "stdio", "command": "true"}]}),
            "options.mcp_servers",
            "allow_stdio_mcp_servers",
        ),
        (
            json!({"mcp_servers": [{"name": "h", "transport": "http", "url": "http://[::1]:9/mcp"}]}),
            "options.mcp_servers",
            "allow_private_mcp_servers",
        ),
        (
            json!({"mcp_servers": [{"name": "h", "transport": "http", "url": "http://10.0.0.1/mcp"}]}),
            "options.mcp_servers",
            "allow_private_mcp_servers",
        ),
        (json!({"cwd": "/"}), "options.cwd", "allow_session_cwd"),
    ];
    for (options, field, option) in refused {
        let (status, body) = json(
            &api,
            request("POST", "/api/sessions", Some(json!({ "options": options }))),
        )
        .await;
        assert_eq!(status, 403, "{options}: {body}");
        assert_eq!(body["code"], "forbidden", "{body}");
        assert_eq!(body["details"]["field"], field, "{body}");
        assert_eq!(body["details"]["option"], option, "{body}");
        let message = body["error"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("'{field}' is refused")) && message.contains(option),
            "{message}"
        );
    }
    assert!(api.owned_sessions().is_empty());
    assert!(api.host().list_sessions().unwrap().is_empty());
    // a load names its servers in 'mcp_servers'
    let trusting = limited(api.clone(), ClientLimits::trusted_clients());
    let id = create(&trusting, json!({})).await;
    let (status, body) = json(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/load"),
            Some(json!({"mcp_servers": [{"name": "s", "transport": "stdio", "command": "true"}]})),
        ),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["details"]["field"], "mcp_servers", "{body}");
    api.host().close_session(&id).await.unwrap();
}

/// An API over a host whose session close stops at its job step until the test lets it go.
fn gated_api(
    factory: Arc<dyn crate::session::SessionFactory>,
) -> (SessionApi, crate::session::lifecycle_tests::Gate) {
    let store = Arc::new(SessionStore::open_in_memory().unwrap());
    let (host, gate) = gated_host(store, factory);
    (
        SessionApi::new(host, serve_policy(), ClientLimits::trusted_clients()),
        gate,
    )
}

/// The frames the stream has without waiting; panics when it ends instead of waiting.
async fn frames_ready(stream: &mut SseStream, seen: &mut Vec<SseFrame>) {
    loop {
        match stream.next_frame().now_or_never() {
            Some(Some(frame)) => seen.push(frame),
            Some(None) => panic!(
                "the stream ended early, after {:?}",
                seen.iter().map(|f| f.event.clone()).collect::<Vec<_>>()
            ),
            None => return,
        }
    }
}

fn frame_kinds(frames: &[SseFrame]) -> Vec<&str> {
    frames.iter().filter_map(|f| f.event.as_deref()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_that_waited_for_the_close_of_its_session_is_the_servers_session() {
    let (api, gate) = gated_api(quiet_factory());
    let api = limited(
        api,
        ClientLimits {
            max_sessions: 1,
            ..ClientLimits::trusted_clients()
        },
    );
    let id = create(&api, json!({})).await;
    let closing = tokio::spawn({
        let (api, id) = (api.clone(), id.clone());
        async move {
            json(
                &api,
                request("DELETE", &format!("/api/sessions/{id}"), None),
            )
            .await
        }
    });
    // The close is at its job step: the session is closed, and still the live entry of its id.
    gate.entered.await.unwrap();
    assert!(api.host().session(&id).unwrap().is_closed());
    let loading = tokio::spawn({
        let (api, id) = (api.clone(), id.clone());
        async move {
            json(
                &api,
                request("POST", &format!("/api/sessions/{id}/load"), None),
            )
            .await
        }
    });
    // the load has taken its slot and waits behind the close
    load_waits_or(api.host(), &id, || false).await;
    gate.release.send(()).unwrap();
    assert_eq!(closing.await.unwrap().0, 200);
    let (status, body) = loading.await.unwrap();
    assert_eq!(status, 200, "{body}");
    let loaded = api.host().session(&id).unwrap();
    assert!(!loaded.is_closed());
    // the loaded session is the server's: it holds the one slot, and closes with the server
    assert_eq!(api.owned_sessions(), [id.as_str()]);
    let (status, _) = json(&api, request("POST", "/api/sessions", None)).await;
    assert_eq!(status, 503);
    api.close_sessions(SESSION_CLOSE_DEADLINE).await;
    assert!(loaded.is_closed());
    assert_eq!(closed_reason(&api, &id).as_deref(), Some("server_closed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_stream_open_during_a_close_ends_with_session_closed() {
    let (api, gate) = gated_api(quiet_factory());
    let id = create(&api, json!({})).await;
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
    let mut stream = sse(
        &api,
        request("GET", &format!("/api/sessions/{id}/events"), None),
    )
    .await;
    let mut seen = Vec::new();
    frames_ready(&mut stream, &mut seen).await;
    assert_eq!(frame_kinds(&seen), ["sandbox_state", "mode_changed"]);
    let closing = tokio::spawn({
        let (api, id) = (api.clone(), id.clone());
        async move {
            json(
                &api,
                request("DELETE", &format!("/api/sessions/{id}"), None),
            )
            .await
        }
    });
    gate.entered.await.unwrap();
    // the session is closed and the reader caught up: the stream waits for the rest of the close
    frames_ready(&mut stream, &mut seen).await;
    gate.release.send(()).unwrap();
    while let Some(frame) = stream.next_frame().await {
        seen.push(frame);
    }
    assert_eq!(closing.await.unwrap().0, 200);
    assert_eq!(
        frame_kinds(&seen),
        [
            "sandbox_state",
            "mode_changed",
            "background_job_started",
            "background_job_ended",
            "session_closed"
        ]
    );
}

/// A tool whose call does not stop when its run is cancelled: it returns when the test says so.
struct HeldTool {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl ish_data_plane::tool_backend::ToolBackend for HeldTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "held"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.started.notify_one();
        self.release.notified().await;
        Ok("released".into())
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        false
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// The prompt stream is read while the close waits for the turn: the session is marked closed,
/// the reader has everything logged so far, and the turn's end is still to come.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_stream_read_while_the_close_waits_for_its_turn_ends_with_the_cancelled_turn_end()
{
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "bash", json!({}))])]);
    let tool = Arc::new(HeldTool {
        started: started.clone(),
        release: release.clone(),
    });
    let (api, gate) = gated_api(TestFactory::new(model, vec![tool]));
    let id = create(&api, json!({})).await;
    let mut stream = sse(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/prompt"),
            Some(json!({"text": "go"})),
        ),
    )
    .await;
    started.notified().await;
    let session = api.host().session(&id).unwrap();
    let closing = tokio::spawn({
        let (api, id) = (api.clone(), id.clone());
        async move {
            json(
                &api,
                request("DELETE", &format!("/api/sessions/{id}"), None),
            )
            .await
        }
    });
    // The close has begun: it cancelled the turn and waits for it, and the turn waits for its call.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !session.is_closed() {
        assert!(
            std::time::Instant::now() < deadline,
            "the close never began"
        );
        tokio::task::yield_now().await;
    }
    let mut seen = Vec::new();
    frames_ready(&mut stream, &mut seen).await;
    assert_eq!(frame_kinds(&seen).last(), Some(&"tool_start"));
    assert!(session.turn_running());
    // the call returns: the turn ends cancelled, and the close goes on to its job step
    release.notify_one();
    gate.entered.await.unwrap();
    gate.release.send(()).unwrap();
    while let Some(frame) = stream.next_frame().await {
        seen.push(frame);
    }
    assert_eq!(closing.await.unwrap().0, 200);
    let last = seen.last().unwrap();
    assert_eq!(
        last.event.as_deref(),
        Some("turn_end"),
        "{:?}",
        frame_kinds(&seen)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&last.data).unwrap()["payload"]["stop_reason"],
        "cancelled"
    );
}

#[tokio::test]
async fn the_event_stream_of_a_stored_session_reads_its_log_a_page_at_a_time() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let session = api.host().session(&id).unwrap();
    for n in 0..600 {
        session.emit_made_up(
            ish_data_plane::events::kind::WARNING,
            json!({"code": "test", "message": n.to_string()}),
        );
    }
    api.host().close_session(&id).await.unwrap();
    let stored = api.host().stored_events(&id, 0).unwrap();
    assert_eq!(stored.len(), 602);
    let mut stream = sse(
        &api,
        request("GET", &format!("/api/sessions/{id}/events?after=1"), None),
    )
    .await;
    let mut ids = Vec::new();
    for _ in 0..10 {
        ids.push(stream.next_frame().await.unwrap().id.unwrap());
    }
    // The stream holds one page, not the log: an event stored while it is read (by a later open
    // of the session, in this or another process) is delivered in its place.
    let mut late = stored.last().unwrap().clone();
    late.sequence += 1;
    late.event_id = ish_data_plane::events::CoreEvent::event_id_for(&id, late.sequence);
    late.kind = ish_data_plane::events::kind::WARNING.into();
    // as the later open that writes it: the session's owner
    let later = crate::session::SessionOwner {
        host: "a later open".into(),
        pid: 1,
        start_token: None,
    };
    let store = api.host().store();
    store.claim(&id, &later, |_| false).unwrap();
    store.append_event(&late, &later.host).unwrap();
    while let Some(frame) = stream.next_frame().await {
        ids.push(frame.id.unwrap());
    }
    assert_eq!(ids, (2..=603).collect::<Vec<u64>>());
}

#[tokio::test]
async fn untrusted_clients_cannot_name_an_mcp_server_by_a_name_that_resolves_to_a_private_address()
{
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(api, ClientLimits::default());
    // a name every system resolves by itself, to loopback
    let options = json!({"mcp_servers": [
        {"name": "h", "transport": "http", "url": "http://localhost:9/mcp"}]});
    let (status, body) = json(
        &api,
        request("POST", "/api/sessions", Some(json!({ "options": options }))),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        body["details"],
        json!({"field": "options.mcp_servers", "option": "allow_private_mcp_servers",
               "stored": false})
    );
    let message = body["error"].as_str().unwrap();
    assert!(message.contains("is not public"), "{message}");
    assert!(api.host().list_sessions().unwrap().is_empty());
}

/// The name passes the check when the session is created and resolves elsewhere when the
/// connection is made (DNS rebinding): the connection asks again and is not made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clients_mcp_server_whose_name_changes_address_after_the_check_is_not_connected_to() {
    use crate::session::integrity_tests::{McpStub, OnDelete};
    let stub = McpStub::start(OnDelete::Answer).await;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(api, ClientLimits::default()).with_public_addresses(Arc::new({
        let asked = asked.clone();
        move |host: &str| {
            assert_eq!(host, "localhost");
            // the first answer is the one the create checks
            match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Ok(vec!["203.0.113.7".parse().unwrap()]),
                _ => Err("its address 127.0.0.1 is not public".to_string()),
            }
        }
    }));
    let url = format!("http://localhost:{}/mcp", stub.address.port());
    let id = create(
        &api,
        json!({"mcp_servers": [{"name": "h", "transport": "http", "url": url}]}),
    )
    .await;
    assert!(
        asked.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "the connection asked again"
    );
    assert!(
        stub.requests.lock().is_empty(),
        "connected to {:?}",
        stub.requests.lock()
    );
    let session = api.host().session(&id).unwrap();
    assert!(session.state.lock().client_set.mcp_servers);
    api.host().close_session(&id).await.unwrap();
}

#[tokio::test]
async fn a_session_of_a_server_names_at_most_sixteen_mcp_servers() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let servers = |count: usize| -> Vec<Value> {
        (0..count)
            .map(|n| {
                json!({"name": format!("s{n}"), "transport": "http",
                       "url": "http://127.0.0.1:9/mcp"})
            })
            .collect()
    };
    assert_eq!(MAX_SESSION_MCP_SERVERS, 16);
    let (status, body) = json(
        &api,
        request(
            "POST",
            "/api/sessions",
            Some(json!({"options": {"mcp_servers": servers(17)}})),
        ),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_request");
    assert_eq!(body["details"]["field"], "options.mcp_servers", "{body}");
    assert_eq!(body["details"]["max_mcp_servers"], 16, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("names 17 MCP servers"),
        "{body}"
    );
    assert!(api.host().list_sessions().unwrap().is_empty());
    // the same bound for the list a load gives
    let id = create(&api, json!({})).await;
    let (status, body) = json(
        &api,
        request(
            "POST",
            &format!("/api/sessions/{id}/load"),
            Some(json!({"mcp_servers": servers(17)})),
        ),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["details"]["field"], "mcp_servers", "{body}");
    api.host().close_session(&id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_is_closing_holds_its_slot_until_the_close_has_finished() {
    let (api, gate) = gated_api(quiet_factory());
    let api = limited(
        api,
        ClientLimits {
            max_sessions: 1,
            ..ClientLimits::trusted_clients()
        },
    );
    let id = create(&api, json!({})).await;
    let closing = tokio::spawn({
        let (api, id) = (api.clone(), id.clone());
        async move {
            json(
                &api,
                request("DELETE", &format!("/api/sessions/{id}"), None),
            )
            .await
        }
    });
    // the close is ending the session's jobs: the session is closed to its clients, not yet gone
    gate.entered.await.unwrap();
    assert!(api.host().session(&id).unwrap().is_closed());
    let (status, body) = json(&api, request("POST", "/api/sessions", None)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["details"]["max_sessions"], 1, "{body}");
    gate.release.send(()).unwrap();
    assert_eq!(closing.await.unwrap().0, 200);
    let next = create(&api, json!({})).await;
    api.host().close_session(&next).await.unwrap();
}

/// The reaper found the session idle, then a turn began before the close could: the session is
/// looked at again when the close can begin, and is kept.
#[tokio::test]
async fn a_session_used_after_it_was_found_idle_is_not_closed() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: release.clone(),
    });
    let (api, _, _) = api_with(
        vec![response(None, vec![call("c1", "bash", json!({}))])],
        vec![tool],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let session = api.host().session(&id).unwrap();
    // the test holds the session's load lock, so the reaper's close waits for it
    let lock = hold_load_lock(api.host(), &id).await;
    let api = limited(
        api,
        ClientLimits {
            idle_timeout: Some(Duration::from_millis(20)),
            ..ClientLimits::trusted_clients()
        },
    );
    // the limited server takes the live session on as its own
    let slot = Arc::new(api.reserve().ok().unwrap());
    api.adopt(&slot, &session);
    load_waits_or(api.host(), &id, || session.is_closed()).await;
    assert!(!session.is_closed());
    let mut turn = session
        .prompt(crate::session::tests::text("go"))
        .await
        .unwrap();
    started.notified().await;
    drop(lock);
    // whatever waited for the lock has had it once the test gets it again
    drop(hold_load_lock(api.host(), &id).await);
    assert!(
        !session.is_closed(),
        "a session with a running turn was closed"
    );
    release.notify_one();
    while turn.next().await.is_some() {}
    session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_server_waits_for_a_close_that_is_already_running() {
    let (api, gate) = gated_api(quiet_factory());
    let id = create(&api, json!({})).await;
    let session = api.host().session(&id).unwrap();
    let deleting = tokio::spawn({
        let (api, id) = (api.clone(), id.clone());
        async move {
            json(
                &api,
                request("DELETE", &format!("/api/sessions/{id}"), None),
            )
            .await
        }
    });
    gate.entered.await.unwrap();
    // looking at the server's sessions meanwhile does not let go of the closing one
    api.owned_sessions();
    let stopping = tokio::spawn({
        let api = api.clone();
        async move { api.close_sessions(Duration::from_secs(20)).await }
    });
    load_waits_or(api.host(), &id, || stopping.is_finished()).await;
    assert!(
        !stopping.is_finished(),
        "the server stopped under a running close"
    );
    gate.release.send(()).unwrap();
    stopping.await.unwrap();
    assert!(session.close_finished());
    assert_eq!(deleting.await.unwrap().0, 200);
}

#[tokio::test]
async fn a_server_spec_that_is_not_one_is_a_malformed_request_not_a_refused_one() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(api, ClientLimits::default());
    for (server, lacks) in [
        (json!({"name": "h", "transport": "http"}), "lacks its url"),
        (
            json!({"name": "s", "transport": "stdio"}),
            "lacks its command",
        ),
    ] {
        let (status, body) = json(
            &api,
            request(
                "POST",
                "/api/sessions",
                Some(json!({"options": {"mcp_servers": [server]}})),
            ),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["code"], "invalid_request");
        assert!(body["error"].as_str().unwrap().contains(lacks), "{body}");
        assert!(body["details"]["option"].is_null(), "{body}");
    }
}

/// A create or load whose client went away keeps its slot while the start goes on: hanging up
/// does not buy more sessions than the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_create_or_load_keeps_its_slot_until_its_session_is_closed() {
    use crate::session::integrity_tests::{McpStub, OnDelete};
    use std::time::{Duration, Instant};
    for load in [false, true] {
        let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
        let (api, _, _) = api_with(vec![], vec![], serve_policy());
        let api = limited(
            api,
            ClientLimits {
                max_sessions: 1,
                allow_private_mcp_servers: true,
                ..ClientLimits::trusted_clients()
            },
        );
        let servers = serde_json::to_value([stub.spec("slow", "127.0.0.1")]).unwrap();
        let asked = if load {
            let id = create(&api, json!({})).await;
            api.host().close_session(&id).await.unwrap();
            request(
                "POST",
                &format!("/api/sessions/{id}/load"),
                Some(serde_json::json!({ "mcp_servers": servers })),
            )
        } else {
            request(
                "POST",
                "/api/sessions",
                Some(serde_json::json!({ "options": { "mcp_servers": servers } })),
            )
        };
        let abandoned = tokio::spawn({
            let api = api.clone();
            async move { json(&api, asked).await }
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while stub.seen("POST initialize") == 0 {
            assert!(Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        abandoned.abort();
        assert!(abandoned.await.unwrap_err().is_cancelled());
        let (status, body) = json(&api, request("POST", "/api/sessions", None)).await;
        assert_eq!(status, 503, "load {load}: {body}");
        // the start ends, the session nobody asked for is closed, and its slot is free again
        loop {
            assert!(Instant::now() < deadline, "the slot never came back");
            stub.release.notify_waiters();
            if json(&api, request("POST", "/api/sessions", None)).await.0 == 200 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// The server closes while it still makes a session, for a client that waits or one that went away: when the close
/// returned, another host can open the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_server_waits_for_a_create_or_load_in_progress() {
    use crate::session::integrity_tests::{McpStub, OnDelete};
    use crate::session::{NoJobs, SessionHost, SessionHostConfig};
    use std::time::{Duration, Instant};
    for (load, abandon) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("load {load}, abandon {abandon}");
        let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
        let (api, _, _) = api_with(vec![], vec![], serve_policy());
        let limits = ClientLimits {
            allow_private_mcp_servers: true,
            ..ClientLimits::trusted_clients()
        };
        let api = limited(api, limits);
        let servers = serde_json::to_value([stub.spec("slow", "127.0.0.1")]).unwrap();
        let asked = if load {
            let id = create(&api, json!({})).await;
            api.host().close_session(&id).await.unwrap();
            let body = json!({ "mcp_servers": servers });
            request("POST", &format!("/api/sessions/{id}/load"), Some(body))
        } else {
            let body = json!({ "options": { "mcp_servers": servers } });
            request("POST", "/api/sessions", Some(body))
        };
        let making = tokio::spawn({
            let api = api.clone();
            async move { json(&api, asked).await }
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while stub.seen("POST initialize") == 0 {
            assert!(Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if abandon {
            making.abort();
        }
        let releasing = tokio::spawn(async move {
            loop {
                stub.release.notify_waiters();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        api.close_sessions(Duration::from_secs(20)).await;
        let next = SessionHost::new(SessionHostConfig {
            store: api.host().store().clone(),
            factory: api.host().factory().clone(),
            jobs: Arc::new(NoJobs),
        });
        let stored = next.list_sessions().unwrap();
        assert_eq!(stored.len(), 1, "{case}");
        let opened = next.load_session(&stored[0].session_id, Some(vec![])).await;
        assert!(opened.is_ok(), "{case}: {:?}", opened.err());
        releasing.abort();
    }
}

/// The server closes while a create or load waits for an MCP server that does not answer: the wait ends with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_server_gives_up_the_mcp_servers_a_create_or_load_still_starts() {
    use crate::session::integrity_tests::{McpStub, OnDelete};
    use std::time::{Duration, Instant};
    for load in [false, true] {
        let stub = McpStub::start_with(OnDelete::Answer, true, false).await;
        let (api, _, _) = api_with(vec![], vec![], serve_policy());
        let limits = ClientLimits {
            allow_private_mcp_servers: true,
            ..ClientLimits::default()
        };
        let api = limited(api, limits);
        let servers = serde_json::to_value([stub.spec("silent", "127.0.0.1")]).unwrap();
        let asked = if load {
            let id = create(&api, json!({})).await;
            api.host().close_session(&id).await.unwrap();
            let body = json!({ "mcp_servers": servers });
            request("POST", &format!("/api/sessions/{id}/load"), Some(body))
        } else {
            let body = json!({ "options": { "mcp_servers": servers } });
            request("POST", "/api/sessions", Some(body))
        };
        let making = tokio::spawn({
            let api = api.clone();
            async move { json(&api, asked).await }
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while stub.seen("POST initialize") == 0 {
            assert!(Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // the MCP server never answers
        let closing = Instant::now();
        api.close_sessions(Duration::from_secs(20)).await;
        assert!(closing.elapsed() < Duration::from_secs(10), "load {load}");
        let (_, body) = making.await.unwrap();
        let id = body["session_id"].as_str().unwrap();
        assert!(api.host().session(id).is_err(), "load {load}: {body}");
    }
}

/// A slot no session holds is free when the reply is sent, whenever the load's task ends.
#[tokio::test]
async fn a_slot_nobody_needs_is_free_when_the_reply_is_sent() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let api = limited(
        api,
        ClientLimits {
            max_sessions: 2,
            ..ClientLimits::trusted_clients()
        },
    );
    let id = create(&api, json!({})).await;
    api.owned.state.lock().lingering = Some(Vec::new());
    for (path, expected) in [(id.as_str(), 200), ("no-such-session", 404)] {
        let (status, body) = json(
            &api,
            request("POST", &format!("/api/sessions/{path}/load"), None),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(api.owned.state.lock().reserved, 0, "{path}");
    }
    assert_eq!(
        api.owned.state.lock().lingering.as_ref().map(Vec::len),
        Some(2)
    );
}

/// A resolver that never answers: the create is refused after the lookup limit instead of waiting for it.
#[tokio::test]
async fn a_server_name_that_is_not_looked_up_within_the_limit_is_refused() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let api =
        limited(api, ClientLimits::default()).with_public_addresses(Arc::new(move |_: &str| {
            // blocks until the test drops the sender
            let _ = held.lock().unwrap().recv();
            Err("released".to_string())
        }));
    let options = json!({"mcp_servers": [
        {"name": "h", "transport": "http", "url": "http://slow.invalid/mcp"}]});
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        json(
            &api,
            request("POST", "/api/sessions", Some(json!({ "options": options }))),
        ),
    )
    .await;
    drop(release);
    let (status, body) = reply.expect("the lookup limit answers the create");
    assert!(status >= 400, "{status} {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("its name was not looked up within 5 s"),
        "{body}"
    );
    assert!(api.owned_sessions().is_empty());
}

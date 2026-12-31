//! The operations that manage a session, through the routes: its title, history, copies, compaction, the
//! output of its jobs, and the search over all of them.

use super::tests::{api_with, create, json, request, serve_policy, sse};
use super::*;
use crate::session::commands::tests::{on_any_machine, served, WithWorkspace, ANSWERS};
use crate::session::tests::{call, host_with, response, FixedTool, ScriptModel, TestFactory};
use ish_data_plane::events::JobInfo;
use std::time::Duration;

async fn prompt(api: &SessionApi, id: &str, text: &str) {
    let path = format!("/api/sessions/{id}/prompt");
    let mut stream = sse(api, request("POST", &path, Some(json!({ "text": text })))).await;
    while stream.next_frame().await.is_some() {}
}

/// The answer of a request that must be taken.
async fn ok(api: &SessionApi, method: &str, path: &str, body: Option<Value>) -> Value {
    let (status, answer) = json(api, request(method, path, body)).await;
    assert_eq!(status, 200, "{method} {path}: {answer}");
    answer
}

async fn refused(api: &SessionApi, method: &str, path: &str, body: Option<Value>) -> (u16, String) {
    let (status, answer) = json(api, request(method, path, body)).await;
    (status, answer["code"].as_str().unwrap_or("").to_string())
}

#[tokio::test]
async fn titles_history_copies_and_search_answer_for_open_and_stored_sessions() {
    let (api, _, _) = api_with(
        vec![
            response(Some("the zebra answer"), vec![]),
            response(Some("a horse"), vec![]),
        ],
        vec![],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let other = create(&api, json!({})).await;
    prompt(&api, &id, "Find the zebra").await;
    prompt(&api, &other, "Something else").await;
    let base = format!("/api/sessions/{id}");
    assert_eq!(
        ok(&api, "GET", &base, None).await["title"],
        "Find the zebra"
    );

    for stored in [false, true] {
        if stored {
            for id in [&id, &other] {
                ok(&api, "DELETE", &format!("/api/sessions/{id}"), None).await;
            }
        }
        let name = json!({"title": format!(" My\nzebra {stored} ")});
        let titled = ok(&api, "PUT", &format!("{base}/title"), Some(name)).await;
        assert_eq!(titled, json!({"title": format!("My zebra {stored}")}));
        let info = ok(&api, "GET", &base, None).await;
        assert_eq!(info["title"], titled["title"]);
        let nothing = Some(json!({"title": " "}));
        let refusal = refused(&api, "PUT", &format!("{base}/title"), nothing).await;
        assert_eq!(refusal, (400, "invalid_argument".into()));

        // backwards through the log, page by page, everything once
        let last = info["last_sequence"].as_u64().unwrap();
        let (mut seen, mut before) = (Vec::new(), String::new());
        loop {
            let path = format!("{base}/history?limit=2{before}");
            let page = ok(&api, "GET", &path, None).await;
            let events = page["events"].as_array().unwrap();
            assert!(events.len() <= 2);
            seen.splice(0..0, events.iter().map(|e| e["sequence"].as_u64().unwrap()));
            assert_eq!(page["first_sequence"], seen[0]);
            if page["has_more"] == false {
                break;
            }
            before = format!("&before={}", seen[0]);
        }
        assert_eq!(seen, (1..=last).collect::<Vec<_>>());

        let find = |text: &str| {
            let body = Some(json!({ "query": text }));
            let api = &api;
            async move { ok(api, "POST", "/api/sessions/search", body).await }
        };
        let found = find("zebra").await;
        let results = found["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{found}");
        assert_eq!(results[0]["session_id"], id.as_str());
        let kinds: Vec<&Value> = results[0]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|found| &found["kind"])
            .collect();
        assert_eq!(kinds, ["title", "prompt", "reply"]);
        assert_eq!(
            find("horse").await["results"][0]["session_id"],
            other.as_str()
        );

        let copy = ok(&api, "POST", &format!("{base}/fork"), None).await;
        assert_eq!(copy["title"], format!("My zebra {stored} (fork)"));
        let copied = copy["session_id"].as_str().unwrap();
        let path = format!("/api/sessions/{copied}");
        assert_eq!(
            ok(&api, "GET", &path, None).await["last_sequence"],
            last + 1
        );
        ok(&api, "POST", &format!("{path}/load"), Some(json!({}))).await;
        prompt(&api, copied, "Go on").await;
        assert_eq!(find("zebra").await["results"].as_array().unwrap().len(), 2);
        ok(&api, "DELETE", &format!("{path}?stored=true"), None).await;
        assert_eq!(find("zebra").await["results"].as_array().unwrap().len(), 1);
        let at = Some(json!({"checkpoint_id": "none"}));
        let refusal = refused(&api, "POST", &format!("{base}/fork"), at).await;
        assert_eq!(refusal, (404, "item_not_found".into()));
    }
}

/// A store file can be shared: a session that another agent made is not there for this one's clients.
#[tokio::test]
async fn a_session_of_another_agent_is_not_found_by_any_route() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let theirs = crate::session::SessionState {
        agent_name: Some("other".into()),
        title: Some("zebra".into()),
        ..Default::default()
    };
    let store = api.host().store();
    store.create_session("theirs", &theirs).unwrap();
    for (method, path, body) in [
        ("GET", "", None),
        ("GET", "/history", None),
        ("GET", "/jobs", None),
        ("GET", "/jobs/j1/output", None),
        ("PUT", "/title", Some(json!({"title": "Mine"}))),
        ("POST", "/fork", None),
        ("POST", "/compact", None),
        ("POST", "/load", None),
        ("DELETE", "?stored=true", None),
    ] {
        let path = format!("/api/sessions/theirs{path}");
        let refusal = refused(&api, method, &path, body).await;
        assert_eq!(
            refusal,
            (404, "session_not_found".into()),
            "{method} {path}"
        );
    }
    let before = json!(store.load_state("theirs").unwrap().unwrap());
    let log = json!(store.events_after("theirs", 0, 100).unwrap());
    for (operation, request) in super::routes::tests::every_request("theirs") {
        let (status, body) = json(&api, request).await;
        let code = body["code"].as_str();
        assert_eq!(
            (status, code),
            (404, Some("session_not_found")),
            "{operation}: {body}"
        );
    }
    assert_eq!(json!(store.load_state("theirs").unwrap().unwrap()), before);
    assert_eq!(json!(store.events_after("theirs", 0, 100).unwrap()), log);
    let found = ok(
        &api,
        "POST",
        "/api/sessions/search",
        Some(json!({"query": "zebra"})),
    )
    .await;
    assert_eq!(found["results"], json!([]));
    let listed = ok(&api, "GET", "/api/sessions", None).await;
    assert_eq!(listed["sessions"], json!([]));
    assert!(api.host().list_sessions().unwrap().is_empty());
    let kept = store.load_state("theirs").unwrap().unwrap();
    assert_eq!(kept.title.as_deref(), Some("zebra"));
}

/// A row whose state cannot be read is no session of any agent's, and an error of no other.
#[tokio::test]
async fn a_session_with_a_broken_state_is_not_found() {
    let (api, _, _) = api_with(vec![], vec![], serve_policy());
    let (broken, other) = (create(&api, json!({})).await, create(&api, json!({})).await);
    for id in [&broken, &other] {
        ok(&api, "DELETE", &format!("/api/sessions/{id}"), None).await;
    }
    let sql = format!("UPDATE ui_sessions SET state_json='{{' WHERE id='{broken}'");
    api.host().store().execute_batch(&sql);
    let refusal = refused(&api, "GET", &format!("/api/sessions/{broken}"), None).await;
    assert_eq!(refusal, (404, "session_not_found".into()));
    ok(&api, "GET", &format!("/api/sessions/{other}"), None).await;
}

#[tokio::test]
async fn a_compaction_is_asked_for_through_the_route() {
    let long = "alpha ".repeat(4_000);
    let (api, model, _) = api_with(
        vec![
            response(None, vec![call("c1", "read", json!({}))]),
            response(Some(&long), vec![]),
            response(Some("two"), vec![]),
            response(Some("the summary"), vec![]),
        ],
        vec![FixedTool::new("read", true, "contents")],
        serve_policy(),
    );
    let id = create(&api, json!({})).await;
    let other = create(&api, json!({})).await;
    let path = format!("/api/sessions/{id}/compact");
    for text in ["one", "two"] {
        prompt(&api, &id, text).await;
    }
    let body = Some(json!({"instructions": "Keep every file name."}));
    let done = ok(&api, "POST", &path, body).await;
    assert_eq!(done["status"], "completed");
    assert!(
        done["messages_after"].as_u64() < done["messages_before"].as_u64(),
        "{done}"
    );
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("Keep every file name."));
    let events = api.host().stored_events(&id, 0).unwrap();
    let ended = events.iter().find(|e| e.kind == "compaction").unwrap();
    assert_eq!(ended.payload["compaction_id"], done["compaction_id"]);
    // the other session has nothing to compact, and asked nobody
    let calls = model.seen.lock().len();
    let none = format!("/api/sessions/{other}/compact");
    let (status, none) = json(&api, request("POST", &none, None)).await;
    assert_eq!(status, 409, "{none}");
    assert_eq!(none["code"], "unavailable");
    assert_eq!(none["details"]["reason"], "nothing_to_compact");
    assert_eq!(model.seen.lock().len(), calls);
    let wrong = Some(json!({"instructions": "x".repeat(4_001)}));
    let refusal = refused(&api, "POST", &path, wrong).await;
    assert_eq!(refusal, (400, "invalid_argument".into()));
}

/// The output of a job is read piece by piece while it runs and after a load, and nothing a client gets
/// names the file it is in.
#[tokio::test]
async fn the_output_of_a_job_is_read_through_the_route() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().to_string_lossy().into_owned();
    let (api, _, jobs) = api_with(vec![], vec![], serve_policy());
    let id = create(&api, json!({})).await;
    let other = create(&api, json!({})).await;
    let base = format!("/api/sessions/{id}");
    let log = dir.path().join("job.log");
    // Held open as a job's writer holds it: ish masks a log that nobody writes, and Windows then lets nobody else open it.
    let mut writer = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&log)
        .unwrap();
    writer
        .write_all(b"one\ntwo\nkey sk-abcdefghijklmnopqrstuvwx\n")
        .unwrap();
    let job = JobInfo {
        job_id: "j1".into(),
        pid: i64::from(std::process::id()),
        command: "serve".into(),
        started_at: 1,
        state: "running".into(),
        exit_code: None,
        tracking: None,
        log_path: Some(log.to_string_lossy().into_owned()),
    };
    jobs.started(&id, job);
    let logged = |kind: &'static str| {
        let (api, id) = (&api, &id);
        async move {
            for _ in 0..1_000 {
                let events = api.host().stored_events(id, 0).unwrap();
                if events.iter().any(|event| event.kind == kind) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no {kind}");
        }
    };
    logged("background_job_started").await;
    let output = format!("{base}/jobs/j1/output");
    let all = ok(&api, "GET", &output, None).await;
    let text = all["text"].as_str().unwrap();
    assert!(
        text.starts_with("one\ntwo\nkey ") && !text.contains("sk-abc"),
        "{text}"
    );
    assert_eq!(
        (&all["state"], &all["end"]),
        (&json!("running"), &json!(false))
    );
    let next = format!("{output}?position={}", all["next_position"]);
    assert_eq!(ok(&api, "GET", &next, None).await["text"], "");
    writer.write_all(b"last\n").unwrap();
    assert_eq!(ok(&api, "GET", &next, None).await["text"], "last\n");
    let tail = ok(&api, "GET", &format!("{output}?position=-5"), None).await;
    assert_eq!(tail["text"], "last\n");
    // a job is its session's alone
    let path = format!("/api/sessions/{other}/jobs/j1/output");
    let refusal = refused(&api, "GET", &path, None).await;
    assert_eq!(refusal, (404, "job_not_found".into()));
    let refusal = refused(&api, "GET", &format!("{output}?max_bytes=0"), None).await;
    assert_eq!(refusal, (400, "invalid_argument".into()));

    jobs.ended("j1", Some(3), None);
    logged("background_job_ended").await;
    ok(&api, "DELETE", &base, None).await;
    let refusal = refused(&api, "GET", &output, None).await;
    assert_eq!(
        refusal,
        (404, "session_not_found".into()),
        "a closed one is loaded first"
    );
    ok(&api, "POST", &format!("{base}/load"), Some(json!({}))).await;
    let ended = ok(&api, "GET", &next, None).await;
    assert_eq!(
        (&ended["text"], &ended["end"], &ended["exit_code"]),
        (&json!("last\n"), &json!(true), &json!(3))
    );
    // a folder in the log's place cannot be removed: the answer says that, and not where
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    let mut told = ok(&api, "GET", &format!("{base}/jobs"), None)
        .await
        .to_string();
    told += &ok(&api, "GET", &format!("{base}/history"), None)
        .await
        .to_string();
    let deleted = ok(&api, "DELETE", &format!("{base}?stored=true"), None).await;
    assert_eq!(
        deleted["warnings"].as_array().unwrap().len(),
        1,
        "{deleted}"
    );
    told += &deleted.to_string();
    let named = serde_json::to_string(&folder).unwrap();
    assert!(!told.contains(named.trim_matches('"')), "{told}");
}

#[tokio::test]
async fn every_command_is_run_by_a_prompt() {
    let model = ScriptModel::new(vec![response(Some("reviewed"), vec![])]);
    let agent = TestFactory::new(model.clone(), vec![]);
    let (host, _) = host_with(Arc::new(WithWorkspace(agent, Arc::new(served()))));
    let api = SessionApi::new(host, serve_policy(), ClientLimits::trusted_clients());
    let id = create(&api, json!({"commands": true})).await;
    for (line, answer) in ANSWERS {
        prompt(&api, &id, line).await;
        let page = ok(
            &api,
            "GET",
            &format!("/api/sessions/{id}/history?limit=50"),
            None,
        )
        .await;
        let events = page["events"].as_array().unwrap();
        let start = events.iter().rfind(|e| e["kind"] == "turn_start").unwrap();
        assert_eq!(start["payload"]["source"], "command", "{line}");
        let name = line[1..].split(' ').next().unwrap();
        assert_eq!(start["payload"]["command"], name);
        let end = &events.last().unwrap()["payload"];
        assert_eq!(end["stop_reason"], "end_turn", "{line}");
        let said = end["result"]["content"].as_str().unwrap();
        assert_eq!(on_any_machine(said), answer, "{line}");
    }
    assert!(model.seen.lock().is_empty());
    prompt(&api, &id, "/review it").await;
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("activate_skill"));
    assert!(!asked.contains("/status") && !asked.contains("Restored"));
}

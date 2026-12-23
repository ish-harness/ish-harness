//! The operations that manage a session, as ACP requests: its title, history, copies, compaction, the jobs
//! it started and their output, and the search over all sessions.

use super::test_support::{setup, MockClient, Options};
use crate::session::commands::tests::{on_any_machine, served, ANSWERS};
use crate::session::tests::{call, response, FixedTool};
use ish_data_plane::events::JobInfo;
use serde_json::{json, Value};

fn tmp() -> String {
    std::env::temp_dir().to_string_lossy().into_owned()
}

async fn ask(client: &MockClient, method: &str, id: &str, mut params: Value) -> Value {
    params["sessionId"] = json!(id);
    let answer = client.request(method, params).await;
    answer.unwrap_or_else(|error| panic!("{method}: {error}"))
}

/// The name of the error a request is refused with.
async fn refused(client: &MockClient, method: &str, id: &str, mut params: Value) -> String {
    params["sessionId"] = json!(id);
    let error = client.request(method, params).await.unwrap_err();
    error["data"]["code"].as_str().unwrap().to_string()
}

async fn load(client: &MockClient, id: &str) {
    ask(
        client,
        "session/load",
        id,
        json!({"cwd": tmp(), "mcpServers": []}),
    )
    .await;
}

#[tokio::test]
async fn titles_history_copies_and_search_answer_over_the_wire() {
    let s = setup(
        vec![
            response(Some("the zebra answer"), vec![]),
            response(Some("a horse"), vec![]),
        ],
        vec![],
        Options::default(),
    );
    let client = &s.client;
    client.initialize(json!({})).await;
    let id = client.new_session(json!([])).await;
    let other = client.new_session(json!([])).await;
    client.prompt(&id, "Find the zebra").await.unwrap();
    client.prompt(&other, "Something else").await.unwrap();
    let titles = |id: &str| -> Vec<Value> {
        let updates = client.updates(id).into_iter();
        updates
            .filter(|update| update["sessionUpdate"] == "session_info_update")
            .filter_map(|update| update.get("title").cloned())
            .collect()
    };
    assert_eq!(titles(&id), ["Find the zebra"]);
    let named = ask(
        client,
        "session/set_title",
        &id,
        json!({"title": " My\nzebra "}),
    )
    .await;
    assert_eq!(named, json!({"title": "My zebra"}));
    client
        .wait_until("the new title", |_| {
            titles(&id) == ["Find the zebra", "My zebra"]
        })
        .await;
    assert_eq!(titles(&other), ["Something else"]);
    let code = refused(client, "session/set_title", &id, json!({"title": ""})).await;
    assert_eq!(code, "invalid_argument");

    for stored in [false, true] {
        if stored {
            ask(client, "session/close", &id, json!({})).await;
        }
        let last = s.host.store().last_sequence(&id).unwrap();
        let (mut seen, mut before) = (Vec::new(), json!({"limit": 3}));
        loop {
            let page = ask(client, "_ish/session/history", &id, before.clone()).await;
            let events = page["events"].as_array().unwrap();
            assert!((1..=3).contains(&events.len()), "{page}");
            assert_eq!(page["first_sequence"], events[0]["sequence"]);
            seen.splice(0..0, events.iter().map(|e| e["sequence"].as_u64().unwrap()));
            if page["has_more"] == false {
                break;
            }
            before["before"] = json!(seen[0]);
        }
        assert_eq!(seen, (1..=last).collect::<Vec<_>>());
        let query = json!({"query": "zebra"});
        let found = client.request("_ish/session/search", query).await.unwrap();
        assert_eq!(found["results"].as_array().unwrap().len(), 1, "{found}");
        assert_eq!(found["results"][0]["session_id"], id.as_str());
        assert_eq!(found["results"][0]["matches"].as_array().unwrap().len(), 3);

        let copy = ask(client, "_ish/session/fork", &id, json!({})).await;
        assert_eq!(copy["title"], "My zebra (fork)");
        let copy = copy["session_id"].as_str().unwrap();
        load(client, copy).await;
        client.prompt(copy, "Go on").await.unwrap();
        let found = || async {
            let query = json!({"query": "zebra"});
            let found = client.request("_ish/session/search", query).await.unwrap();
            found["results"].as_array().unwrap().len()
        };
        assert_eq!(found().await, 2);
        ask(client, "session/delete", copy, json!({})).await;
        assert_eq!(found().await, 1);
    }
    let at = json!({"checkpoint_id": "none"});
    let code = refused(client, "_ish/session/fork", &id, at).await;
    assert_eq!(code, "item_not_found");
    // a session that is only stored is named too
    let named = ask(client, "session/set_title", &id, json!({"title": "Stored"})).await;
    assert_eq!(named, json!({"title": "Stored"}));
    load(client, &id).await;
    assert_eq!(titles(&id).last().unwrap(), "Stored");
    client.finish().await;
}

/// A store file can be shared: a session that another agent made is not there for this one's client.
#[tokio::test]
async fn a_session_of_another_agent_is_not_found_over_the_wire() {
    let s = setup(vec![], vec![], Options::default());
    let client = &s.client;
    client.initialize(json!({})).await;
    let theirs = crate::session::SessionState {
        agent_name: Some("other".into()),
        title: Some("zebra".into()),
        ..Default::default()
    };
    s.host.store().create_session("theirs", &theirs).unwrap();
    let open = json!({"cwd": tmp(), "mcpServers": []});
    for (method, params) in [
        ("session/set_title", json!({"title": "Mine"})),
        ("_ish/session/history", json!({})),
        ("_ish/session/fork", json!({})),
        ("_ish/session/compact", json!({})),
        ("_ish/session/jobs/list", json!({})),
        ("_ish/session/jobs/output", json!({"job_id": "j1"})),
        ("session/load", open.clone()),
        ("session/resume", open),
    ] {
        let code = refused(client, method, "theirs", params).await;
        assert_eq!(code, "session_not_found", "{method}");
    }
    // (a delete of what is not there is done)
    ask(client, "session/delete", "theirs", json!({})).await;
    let query = json!({"query": "zebra"});
    let found = client.request("_ish/session/search", query).await.unwrap();
    assert_eq!(found["results"], json!([]));
    let kept = s.host.store().load_state("theirs").unwrap().unwrap();
    assert_eq!(kept.title.as_deref(), Some("zebra"));
    client.finish().await;
}

#[tokio::test]
async fn a_compaction_is_asked_for_over_the_wire() {
    let long = "alpha ".repeat(4_000);
    let s = setup(
        vec![
            response(None, vec![call("c1", "read", json!({}))]),
            response(Some(&long), vec![]),
            response(Some("two"), vec![]),
            response(Some("the summary"), vec![]),
        ],
        vec![FixedTool::new("read", true, "contents")],
        Options::default(),
    );
    let client = &s.client;
    client.initialize(json!({})).await;
    let id = client.new_session(json!([])).await;
    for text in ["one", "two"] {
        client.prompt(&id, text).await.unwrap();
    }
    ask(client, "session/close", &id, json!({})).await;
    load(client, &id).await;
    let request = json!({"instructions": "Keep every file name."});
    let done = ask(client, "_ish/session/compact", &id, request).await;
    assert_eq!(done["status"], "completed");
    assert!(
        done["messages_after"].as_u64() < done["messages_before"].as_u64(),
        "{done}"
    );
    let kinds = || -> Vec<Value> {
        let events = client.session_events(&id).into_iter();
        events
            .filter(|event| event["payload"]["compaction_id"] == done["compaction_id"])
            .map(|event| event["kind"].clone())
            .collect()
    };
    client
        .wait_until("both events", |_| {
            kinds() == ["compaction_started", "compaction"]
        })
        .await;
    let wrong = json!({"instructions": "x".repeat(4_001)});
    let code = refused(client, "_ish/session/compact", &id, wrong).await;
    assert_eq!(code, "invalid_argument");
    client.finish().await;
}

#[tokio::test]
async fn jobs_are_listed_read_and_ended_over_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    std::fs::write(&log, "one\nkey sk-abcdefghijklmnopqrstuvwx\n").unwrap();
    let s = setup(vec![], vec![], Options::default());
    let client = &s.client;
    client.initialize(json!({})).await;
    let id = client.new_session(json!([])).await;
    let other = client.new_session(json!([])).await;
    // something that waits for a minute on either system
    let (program, minute): (&str, &[&str]) = match cfg!(windows) {
        true => ("ping", &["-n", "60", "127.0.0.1"]),
        false => ("sleep", &["60"]),
    };
    let mut child = std::process::Command::new(program)
        .args(minute)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let job = JobInfo {
        job_id: "j1".into(),
        pid: i64::from(child.id()),
        command: "sleep 60".into(),
        started_at: 1,
        state: "running".into(),
        exit_code: None,
        tracking: None,
        log_path: Some(log.to_string_lossy().into_owned()),
    };
    s.jobs.started(&id, job);
    client
        .wait_until("the job", |_| {
            let events = client.session_events(&id);
            events.iter().any(|e| e["kind"] == "background_job_started")
        })
        .await;
    let listed = ask(client, "_ish/session/jobs/list", &id, json!({})).await;
    assert_eq!(listed["jobs"][0]["job_id"], "j1");
    let none = ask(client, "_ish/session/jobs/list", &other, json!({})).await;
    assert_eq!(none, json!({"jobs": []}));
    let output = "_ish/session/jobs/output";
    let all = ask(client, output, &id, json!({"job_id": "j1"})).await;
    let text = all["text"].as_str().unwrap();
    assert!(
        text.starts_with("one\nkey ") && !text.contains("sk-abc"),
        "{text}"
    );
    let code = refused(client, output, &other, json!({"job_id": "j1"})).await;
    assert_eq!(code, "job_not_found");

    let reaper = std::thread::spawn(move || child.wait());
    let asked = std::time::Instant::now();
    let ended = ask(
        client,
        "_ish/session/jobs/end",
        &id,
        json!({"job_id": "j1"}),
    )
    .await;
    assert_eq!(ended["job_id"], "j1");
    let how = reaper.join().unwrap().unwrap();
    // it was ended, long before its minute was over
    assert!(asked.elapsed() < std::time::Duration::from_secs(30));
    assert!(!how.success(), "{how}");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert!(how.signal().is_some(), "{how}");
        assert!(
            ended["signal"].as_str().unwrap().starts_with("SIG"),
            "{ended}"
        );
    }
    ask(client, "session/close", &id, json!({})).await;
    load(client, &id).await;
    let from = json!({"job_id": "j1", "position": 4});
    let rest = ask(client, output, &id, from).await;
    assert!(rest["text"].as_str().unwrap().starts_with("key "), "{rest}");
    assert_eq!(
        (&rest["state"], &rest["end"]),
        (&json!("exited"), &json!(true))
    );
    client.finish().await;
}

#[tokio::test]
async fn every_command_is_offered_with_its_hint_and_run_by_a_prompt() {
    let options = Options {
        workspace: std::sync::Arc::new(served()),
        ..Options::default()
    };
    let s = setup(vec![response(Some("reviewed"), vec![])], vec![], options);
    let client = &s.client;
    client.initialize(json!({})).await;
    let id = client.new_session(json!([])).await;
    let offered = || -> Vec<Value> {
        let updates = client.updates(&id).into_iter();
        updates
            .filter(|update| update["sessionUpdate"] == "available_commands_update")
            .map(|update| update["availableCommands"].clone())
            .collect()
    };
    client
        .wait_until("the commands", |_| !offered().is_empty())
        .await;
    let commands = offered().remove(0);
    let names: Vec<&str> = commands
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    let expected = [
        "undo", "compact", "plan", "context", "status", "skills", "review",
    ];
    assert_eq!(names, expected);
    assert_eq!(commands[1]["input"]["hint"], "what the summary must keep");
    assert!(commands[0].get("input").is_none());

    let said = || -> String {
        let updates = client.updates(&id).into_iter();
        updates
            .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
            .map(|update| update["content"]["text"].as_str().unwrap().to_string())
            .collect()
    };
    for (line, answer) in ANSWERS {
        let before = said().len();
        let result = client.prompt(&id, line).await.unwrap();
        assert_eq!(result["stopReason"], "end_turn", "{line}");
        // (The status starts with the folder, which every session has here.)
        let folder = format!("Workspace: {}\n", tmp());
        let new = said()[before..].replace(&folder, "");
        assert_eq!(on_any_machine(&new), answer, "{line}");
    }
    assert!(s.model.seen.lock().is_empty());
    client.prompt(&id, "/review it").await.unwrap();
    assert!(said().ends_with("reviewed"));
    let asked = s.model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("activate_skill"));
    assert!(!asked.contains("/status") && !asked.contains("Restored"));
    client.finish().await;
}

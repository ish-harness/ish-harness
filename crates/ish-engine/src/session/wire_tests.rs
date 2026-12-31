//! What a client is told over ACP and over HTTP, read from the messages themselves: a command's output while it runs,
//! the context and cost meter, notices, compaction, subagents, and hooks that block a call.
//!
//! The sessions have ish's own tools, a store on the disk and a scripted model. A command that must still run waits
//! for a file that only the test writes.

use super::tests::{asking, call, response, text, ScriptModel};
use super::*;
use crate::acp::test_support::{serve, MockClient};
use crate::http_api::tests::{create, json as reply, request, sse};
use crate::http_api::{ApiPolicy, ClientLimits, SessionApi};
use crate::sse::SseStream;
use crate::turn_loop::usage_test_support::dollar_rates;
use crate::types::{ChatMessage, ModelResponse, ToolCall};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

/// The longest any one step may take, on a machine that builds something else meanwhile.
const WAIT: Duration = Duration::from_secs(120);

struct Coder(Arc<ScriptModel>);

impl SessionFactory for Coder {
    fn default_settings(&self) -> SessionSettings {
        SessionSettings {
            settings_files: true,
            ..SessionSettings::default()
        }
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let model: Arc<dyn ModelBackend> = self.0.clone();
        let sandbox = ish_caps::LocalSandbox::new(build.cwd.unwrap());
        let selection = ish_caps::coding_tools::ToolSelection {
            grep: true,
            ..Default::default()
        };
        let mut tools = sandbox.coding_tools(&selection).tools;
        let config = crate::RunnerConfig {
            context_window_tokens: Some(100_000),
            ..dollar_rates()
        };
        let inner = json!({"name": "inner", "description": "helps", "instructions": "work"});
        let helper = json!([{"name": "helper", "description": "helps", "instructions": "work",
                             "subagents": [inner]}]);
        let helper = crate::subagents::build_dispatch_tool(
            &helper,
            &model,
            &tools,
            &config,
            0,
            Vec::new(),
            3,
            false,
            0,
        );
        tools.extend(helper.unwrap());
        Ok(TurnAgent {
            model,
            tools,
            config,
            system_prompt: None,
            host: None,
        })
    }
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    model: Arc<ScriptModel>,
    host: SessionHost,
}

impl World {
    /// `settings` is the settings file of the user.
    fn new(script: Vec<ModelResponse>, settings: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        for folder in ["work", "other", "data"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::fs::write(root.join("data/settings.json"), settings.to_string()).unwrap();
        let model = ScriptModel::new(script);
        Self {
            host: host(&root, &model),
            _dir: dir,
            root,
            model,
        }
    }

    /// Another process over what the store has now: this one ends without a word, wherever it is.
    fn crash(&mut self) {
        let after = self.root.join("after");
        std::fs::create_dir_all(after.join("data")).unwrap();
        super::lifecycle_tests::copy_as_crashed(
            &self.root.join("data/sessions.db"),
            &after.join("data/sessions.db"),
        );
        self.host = host(&after, &self.model);
    }

    /// The same store in another process.
    fn restart(&mut self) {
        self.host = host(&self.root, &self.model);
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn put(&self, name: &str) {
        std::fs::write(self.path(name), "").unwrap();
    }

    fn api(&self) -> SessionApi {
        let limits = ClientLimits::trusted_clients();
        let policy = ApiPolicy {
            allow_agent_options: true,
        };
        SessionApi::new(self.host.clone(), policy, limits)
    }

    async fn client(&self, capabilities: Value) -> Arc<MockClient> {
        let client = serve(&self.host, HashMap::new());
        client.initialize(capabilities).await;
        client
    }

    /// A session of an ACP client in `folder`, which runs everything without asking.
    async fn acp_session(&self, client: &MockClient, folder: &str) -> String {
        let new = json!({"cwd": self.path(folder), "mcpServers": []});
        let made = client.request("session/new", new).await.unwrap();
        let id = made["sessionId"].as_str().unwrap().to_string();
        let mode = json!({"sessionId": id, "modeId": "auto"});
        client.request("session/set_mode", mode).await.unwrap();
        id
    }
}

fn host(root: &Path, model: &Arc<ScriptModel>) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&root.join("data/sessions.db")).unwrap()),
        factory: Arc::new(Coder(model.clone())),
        jobs: super::process_jobs::ProcessJobs::new(),
    })
}

fn bash(id: &str, command: &str) -> ModelResponse {
    response(None, vec![call(id, "bash", json!({ "command": command }))])
}

/// Prints `ready`, goes on once the file `go` is there, and prints `finished`.
const GATED: &str = "echo ready; while [ ! -f go ]; do sleep 0.02; done; echo finished";

fn of_kind(updates: &[Value], kind: &str) -> Vec<Value> {
    let updates = updates.iter().filter(|u| u["sessionUpdate"] == kind);
    updates.cloned().collect()
}

/// The core events of a session that reached an ACP client without a standard message, whatever carried them.
fn extensions(client: &MockClient, id: &str, answer: &Value) -> Vec<Value> {
    let mut found = client.session_events(id);
    let mut add = |ext: &Value| found.extend(ext.as_array().into_iter().flatten().cloned());
    for update in client.updates(id) {
        add(&update["_meta"]["ish"]["ext"]);
    }
    add(&answer["_meta"]["ish"]["ext"]);
    found
}

/// Every frame up to the end of a turn, as `(kind, event)`; `ready` is called for each.
async fn frames(stream: &mut SseStream, mut ready: impl FnMut(&Value)) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, stream.next_frame()).await;
        let frame = frame.expect("a frame in time").expect("the stream is open");
        let event: Value = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(frame.event.as_deref(), event["kind"].as_str());
        ready(&event);
        let last = event["kind"] == "turn_end";
        events.push(event);
        if last {
            return events;
        }
    }
}

fn payloads<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    let events = events.iter().filter(|event| event["kind"] == kind);
    events.map(|event| &event["payload"]).collect()
}

fn everything() -> Value {
    json!({
        "elicitation": {"form": {}},
        "subagents": {},
        "session": {"compaction": {}, "notices": {}},
    })
}

/// Feature 8 and 9 over ACP. Two sessions run at once: neither shows the output or the numbers of the other.
#[tokio::test(flavor = "multi_thread")]
async fn an_acp_client_sees_the_output_of_a_running_command_and_the_meter() {
    let world = World::new(vec![bash("c1", GATED), bash("c2", GATED)], json!({}));
    let client = world.client(json!({})).await;
    let first = world.acp_session(&client, "work").await;
    let second = world.acp_session(&client, "other").await;
    let turns = [
        client.start_prompt(&first, "go"),
        client.start_prompt(&second, "go"),
    ];
    let running = |id: &str| {
        let shown = of_kind(&client.updates(id), "tool_call_update");
        let ready = shown
            .iter()
            .any(|u| u["content"].to_string().contains("ready"));
        assert!(
            shown.iter().all(|u| u["status"] != "completed"),
            "{shown:?}"
        );
        ready
    };
    client
        .wait_until("the output of both commands", |_| {
            running(&first) && running(&second)
        })
        .await;
    world.put("work/go");
    let [one, two] = turns;
    assert_eq!(one.wait().await.unwrap()["stopReason"], "end_turn");
    assert!(running(&second), "the other command still runs");
    let shown = of_kind(&client.updates(&first), "tool_call_update");
    let last = shown.iter().rfind(|u| u["status"] == "completed").unwrap();
    assert!(
        last["content"].to_string().contains("ready\\nfinished"),
        "{last}"
    );
    let live = shown
        .iter()
        .find(|u| u["content"].to_string().contains("ready"));
    let event = &live.unwrap()["_meta"]["ish"]["event"];
    assert_eq!(event["kind"], "tool_update");
    // 10 tokens in and 5 out for each of the two requests
    let meters = of_kind(&client.updates(&first), "usage_update");
    let numbers: Vec<_> = meters
        .iter()
        .map(|u| (u["used"].clone(), u["size"].clone(), u["cost"].clone()))
        .collect();
    let cost = |amount: f64| json!({"amount": amount, "currency": "USD"});
    let expected = [20.0, 40.0].map(|spent| (json!(15), json!(100_000), cost(spent)));
    assert_eq!(numbers, expected);
    let other = of_kind(&client.updates(&second), "usage_update");
    assert_eq!(other.len(), 1, "one request so far: {other:?}");
    world.put("other/go");
    two.wait().await.unwrap();
    let meters = of_kind(&client.updates(&second), "usage_update");
    let spent: Vec<_> = meters.iter().map(|u| u["cost"].clone()).collect();
    assert_eq!(spent, [cost(20.0), cost(40.0)], "what it used itself");
    client.finish().await;
}

/// The same over HTTP, in the stream of the prompt and in the log read afterwards, also by another process.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_client_sees_the_output_of_a_running_command_and_the_meter() {
    let mut world = World::new(vec![bash("c1", GATED)], json!({}));
    let api = world.api();
    let id = create(&api, json!({"mode": "auto", "cwd": world.path("work")})).await;
    let base = format!("/api/sessions/{id}");
    let go = json!({"parts": [{"type": "text", "text": "go"}]});
    let mut turn = sse(&api, request("POST", &format!("{base}/prompt"), Some(go))).await;
    let mut open = false;
    let events = frames(&mut turn, |event| {
        let output = &event["payload"]["output"]["text"];
        if event["kind"] == "tool_update" && output.as_str().unwrap().contains("ready") {
            open = true;
            world.put("work/go");
        }
    })
    .await;
    assert!(open, "the command ended without a word: {events:?}");
    let shown: String = payloads(&events, "tool_update")
        .iter()
        .map(|update| update["output"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(shown, "ready\nfinished\n");
    let meters: Vec<_> = payloads(&events, "usage")
        .iter()
        .map(|u| {
            let of = |key: &str| u[key].clone();
            (
                of("context_used"),
                of("context_window"),
                of("session_cost_usd"),
            )
        })
        .collect();
    let expected = [20.0, 40.0].map(|spent| (json!(15), json!(100_000), json!(spent)));
    assert_eq!(meters, expected);
    drop(turn);
    let closed = request("DELETE", &base, None);
    assert_eq!(reply(&api, closed).await.0, 200);

    world.restart();
    let api = world.api();
    let mut log = sse(&api, request("GET", &format!("{base}/events"), None)).await;
    let stored = frames(&mut log, |_| {}).await;
    for kind in ["tool_update", "usage", "tool_end"] {
        assert_eq!(payloads(&stored, kind), payloads(&events, kind), "{kind}");
    }
    let (_, info) = reply(&api, request("GET", &base, None)).await;
    assert_eq!(info["usage"]["context_used"], 15, "{info}");
    assert_eq!(info["usage"]["session_cost_usd"], 40.0, "{info}");
}

/// Notices, compaction and subagents: standard messages for a client that has them, extension events for one that does not.
#[tokio::test(flavor = "multi_thread")]
async fn notices_compactions_and_subagents_go_to_the_client_that_shows_them() {
    let long = "alpha ".repeat(4_000);
    for capable in [true, false] {
        let helper = json!({"subagent_name": "helper", "prompt": "look"});
        let script = vec![
            response(None, vec![call("c1", "task", helper)]),
            bash("inner", "echo inside"),
            response(Some("the helper is done"), vec![]),
            response(Some(&long), vec![]),
            response(Some("the summary"), vec![]),
        ];
        let world = World::new(script, json!({}));
        let capabilities = if capable { everything() } else { json!({}) };
        let client = world.client(capabilities).await;
        let id = world.acp_session(&client, "work").await;
        let answer = client.prompt(&id, "go").await.unwrap();
        let session = world.host.session(&id).unwrap();
        session.emit_made_up(
            kind::WARNING,
            json!({"code": "test", "message": "look here"}),
        );
        let open_network = json!({"mode": "workspace", "files": "enforced",
            "network": "not_enforced", "reason": "no_backend", "limits": []});
        session.emit_made_up(kind::SANDBOX_STATE, open_network);
        let ask = json!({"sessionId": id, "instructions": "short"});
        client.request("_ish/session/compact", ask).await.unwrap();
        let told = |client: &MockClient| {
            let own = client.updates(&id);
            let kinds = |events: &[Value]| -> Vec<String> {
                let kinds = events.iter().map(|e| e["kind"].as_str().unwrap().into());
                kinds.collect()
            };
            (own, kinds(&extensions(client, &id, &answer)))
        };
        client
            .wait_until("the end of the compaction", |_| {
                let (own, others) = told(&client);
                of_kind(&own, "compaction_update").len() == 2
                    || others.iter().any(|kind| kind == "compaction")
            })
            .await;
        let (own, others) = told(&client);
        let notices = of_kind(&own, "notice");
        let children = of_kind(&own, "subagent_update");
        let standard = [
            notices.iter().any(|n| n.to_string().contains("look here")),
            of_kind(&own, "compaction_update").len() == 2,
            !children.is_empty(),
            notices
                .iter()
                .any(|n| n.to_string().contains("Commands can use the network")),
        ];
        assert_eq!(standard, [capable; 4], "{own:?}");
        // without the capability the state itself still arrives
        let states = extensions(&client, &id, &answer);
        let told_open = states.iter().any(|event| {
            event["kind"] == "sandbox_state" && event["payload"]["network"] == "not_enforced"
        });
        assert_eq!(told_open, !capable, "{states:?}");
        for kind in ["warning", "compaction_started", "compaction"] {
            assert_eq!(
                others.iter().any(|k| k == kind),
                !capable,
                "{kind}: {others:?}"
            );
        }
        if capable {
            let states: Vec<_> = children.iter().map(|c| c["state"].clone()).collect();
            let expected =
                json!([{"state": "running"}, {"state": "idle", "stopReason": "end_turn"}]);
            assert_eq!(json!(states), expected);
            // what it did is told in its own session
            let child = children[0]["sessionId"].as_str().unwrap();
            assert_ne!(child, id);
            let its = json!(client.updates(child)).to_string();
            assert!(
                its.contains("inside") && its.contains("the helper is done"),
                "{its}"
            );
        } else {
            let calls = of_kind(&own, "tool_call_update");
            let of_call = |u: &&Value| u["toolCallId"] == "c1";
            let said = calls.iter().filter(of_call).map(Value::to_string);
            assert!(said.collect::<String>().contains("the helper is done"));
        }
        client.finish().await;
    }
}

/// A hook of the user's file that refuses every command with `secret` in it, and one that writes down each session start.
fn hooks(world: &Path) -> Value {
    let gate = "if grep -q secret; then echo 'use the other file' >&2; exit 2; fi";
    let starts = format!("echo start >> '{}'", world.join("data/starts").display());
    json!({"hooks": [
        {"id": "gate", "event": "before_tool", "tools": ["bash"], "command": ["sh", "-c", gate]},
        {"id": "starts", "event": "session_start", "command": ["sh", "-c", starts]},
    ]})
}

fn hooked(script: Vec<ModelResponse>) -> World {
    let world = World::new(script, json!({}));
    let settings = hooks(&world.root).to_string();
    std::fs::write(world.path("data/settings.json"), settings).unwrap();
    world
}

/// The finished runs of the gate, as a client reads them.
fn gate_runs(events: &[Value]) -> Vec<(Value, Value, Value)> {
    let runs = payloads(events, "hook_run").into_iter();
    runs.filter(|run| run["hook_id"] == "gate" && run["state"] == "finished")
        .map(|run| {
            let of = |key: &str| run[key].clone();
            (of("tool_call_id"), of("outcome"), of("source"))
        })
        .collect()
}

/// Feature 21 over ACP: the call does not run, the client and the model are told why, and that holds in two sessions
/// at once and after a load in another process.
#[tokio::test(flavor = "multi_thread")]
async fn an_acp_client_is_told_which_hook_blocked_a_call_also_after_a_load() {
    let blocked = |id: &str| bash(id, "echo secret > made");
    let mut world = hooked(vec![
        blocked("c1"),
        response(Some("one"), vec![]),
        bash("c2", "echo fine > other-made"),
        response(Some("two"), vec![]),
        blocked("c3"),
    ]);
    let client = world.client(json!({})).await;
    let first = world.acp_session(&client, "work").await;
    let second = world.acp_session(&client, "other").await;
    let answer = client.prompt(&first, "go").await.unwrap();
    let ends = of_kind(&client.updates(&first), "tool_call_update");
    let end = ends.iter().find(|u| u["status"] == "failed").unwrap();
    assert!(
        end["content"].to_string().contains("use the other file"),
        "{end}"
    );
    let runs = gate_runs(&extensions(&client, &first, &answer));
    assert_eq!(runs, [(json!("c1"), json!("blocked"), json!("user"))]);
    assert!(!world.path("work/made").exists());
    let heard = world.model.seen.lock().last().unwrap().history.clone();
    assert!(heard.contains("use the other file"), "{heard}");

    let answer = client.prompt(&second, "go").await.unwrap();
    let runs = gate_runs(&extensions(&client, &second, &answer));
    assert_eq!(runs, [(json!("c2"), json!("ok"), json!("user"))]);
    assert!(world.path("other/other-made").exists());
    client.finish().await;

    world.restart();
    let client = world.client(json!({})).await;
    let load = json!({"sessionId": first, "cwd": world.path("work"), "mcpServers": []});
    client.request("session/load", load).await.unwrap();
    let replayed = gate_runs(&client.session_events(&first));
    assert_eq!(replayed, [(json!("c1"), json!("blocked"), json!("user"))]);
    client.prompt(&first, "again").await.unwrap();
    assert!(!world.path("work/made").exists());
    let ends = of_kind(&client.updates(&first), "tool_call_update");
    let end = ends
        .iter()
        .rfind(|u| u["toolCallId"] == "c3" && u["status"] == "failed");
    assert!(end.unwrap()["content"]
        .to_string()
        .contains("use the other file"));
    client.finish().await;
}

/// The same over HTTP.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_client_is_told_which_hook_blocked_a_call_also_after_a_load() {
    let blocked = |id: &str| bash(id, "echo secret > made");
    let mut world = hooked(vec![
        blocked("c1"),
        response(Some("one"), vec![]),
        blocked("c2"),
    ]);
    let mut id = None;
    for call in ["c1", "c2"] {
        let api = world.api();
        let id = match &id {
            None => {
                let made = json!({"mode": "auto", "cwd": world.path("work")});
                id.insert(create(&api, made).await).clone()
            }
            Some(id) => {
                let load = request("POST", &format!("/api/sessions/{id}/load"), Some(json!({})));
                assert_eq!(reply(&api, load).await.0, 200);
                id.clone()
            }
        };
        let base = format!("/api/sessions/{id}");
        let go = json!({"parts": [{"type": "text", "text": "go"}]});
        let mut turn = sse(&api, request("POST", &format!("{base}/prompt"), Some(go))).await;
        let events = frames(&mut turn, |_| {}).await;
        let end = payloads(&events, "tool_end")[0];
        assert_eq!(
            (&end["refused"], &end["result"]),
            (&json!("hook"), &json!("use the other file"))
        );
        assert_eq!(
            gate_runs(&events),
            [(json!(call), json!("blocked"), json!("user"))]
        );
        assert!(!world.path("work/made").exists());
        drop(turn);
        assert_eq!(reply(&api, request("DELETE", &base, None)).await.0, 200);
        world.restart();
    }
}

/// Feature 6 and 18 after a restart in the middle of a turn: the folder is still the session's, and the question of the
/// process that ended can no longer be answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_was_open_when_the_process_ended_is_closed_and_the_folders_stay() {
    let question = json!({"question": "Which one?"});
    let mut world = World::new(
        vec![response(None, vec![call("c1", "ask_user", question)])],
        json!({}),
    );
    let options = SessionOptions {
        cwd: Some(world.path("work").to_string_lossy().into_owned()),
        settings: asking(),
        ..SessionOptions::default()
    };
    let session = world.host.start_session(options).await.unwrap();
    let id = session.id().to_string();
    let other = world.path("other").to_string_lossy().into_owned();
    session.add_folder(&other).await.unwrap();
    let beside = world.host.start_session(SessionOptions {
        cwd: Some(world.path("work").to_string_lossy().into_owned()),
        ..SessionOptions::default()
    });
    let beside = beside.await.unwrap().id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let request_id = loop {
        let event = tokio::time::timeout(WAIT, turn.next()).await.unwrap();
        let event = event.expect("the turn goes on");
        if event.kind == "question_requested" {
            break event.payload_str("request_id").unwrap().to_string();
        }
    };
    world.crash();
    let api = world.api();
    let base = format!("/api/sessions/{id}");
    let load = request("POST", &format!("{base}/load"), Some(json!({})));
    let (status, body) = reply(&api, load).await;
    assert_eq!(status, 200, "{body}");
    let (_, info) = reply(&api, request("GET", &base, None)).await;
    assert_eq!(info["folders"][0]["path"], other.as_str(), "{info}");
    let its = request("GET", &format!("/api/sessions/{beside}"), None);
    let (status, its) = reply(&api, its).await;
    assert_eq!((status, &its["folders"]), (200, &json!([])), "{its}");
    assert_eq!(
        (&info["pending"]["questions"], &info["turn_running"]),
        (&json!([]), &json!(false))
    );
    let late = request(
        "POST",
        &format!("{base}/questions/{request_id}"),
        Some(json!({"text": "this one"})),
    );
    let (status, body) = reply(&api, late).await;
    assert_eq!((status, &body["code"]), (404, &json!("item_not_found")));
    let mut log = sse(&api, request("GET", &format!("{base}/events"), None)).await;
    let events = frames(&mut log, |_| {}).await;
    let resolved = payloads(&events, "question_resolved");
    assert_eq!(resolved.len(), 1, "{events:?}");
    assert_eq!(resolved[0]["request_id"], request_id.as_str());
    assert_eq!(
        payloads(&events, "turn_end")[0]["stop_reason"],
        "interrupted"
    );
    // and the next turn works
    let next = json!({"parts": [{"type": "text", "text": "go on"}]});
    let mut turn = sse(&api, request("POST", &format!("{base}/prompt"), Some(next))).await;
    let events = frames(&mut turn, |_| {}).await;
    assert_eq!(payloads(&events, "turn_end")[0]["stop_reason"], "end_turn");
}

/// Another client loads the session while a command writes: it sees what was written so far and the rest. Then the
/// process ends while a command writes: the call and its turn are closed for whoever loads the session, and it goes on.
#[tokio::test(flavor = "multi_thread")]
async fn live_output_reaches_a_client_that_loads_meanwhile_and_is_closed_after_a_crash() {
    let again = GATED.replace("go", "go-again");
    let mut world = World::new(
        vec![
            bash("c1", GATED),
            response(Some("done"), vec![]),
            bash("c2", &again),
            response(Some("went on"), vec![]),
        ],
        json!({}),
    );
    let shown = |client: &MockClient, id: &str, call: &str, words: &str| {
        let updates = client.updates(id).into_iter();
        let mut updates = updates.filter(|u| u["toolCallId"] == call);
        updates.any(|u| u["content"].to_string().contains(words))
    };
    let client = world.client(json!({})).await;
    let id = world.acp_session(&client, "work").await;
    let load = json!({"sessionId": id, "cwd": world.path("work"), "mcpServers": []});
    let turn = client.start_prompt(&id, "go");
    client
        .wait_until("the output", |_| shown(&client, &id, "c1", "ready"))
        .await;
    let second = world.client(json!({})).await;
    second.request("session/load", load.clone()).await.unwrap();
    second
        .wait_until("what was written", |_| shown(&second, &id, "c1", "ready"))
        .await;
    assert!(!shown(&second, &id, "c1", "finished"));
    world.put("work/go");
    assert_eq!(turn.wait().await.unwrap()["stopReason"], "end_turn");
    second
        .wait_until("the rest", |_| shown(&second, &id, "c1", "finished"))
        .await;
    second.finish().await;

    let _lost = client.start_prompt(&id, "again");
    client
        .wait_until("the output", |_| shown(&client, &id, "c2", "ready"))
        .await;
    world.crash();
    let after = world.client(json!({})).await;
    after.request("session/load", load).await.unwrap();
    let calls = of_kind(&after.updates(&id), "tool_call_update");
    let last = calls.iter().rfind(|u| u["toolCallId"] == "c2").unwrap();
    assert_eq!(last["status"], "failed", "{last}");
    let events = after.session_events(&id);
    let ends = payloads(&events, "turn_end");
    let reasons: Vec<_> = ends.iter().map(|end| &end["stop_reason"]).collect();
    assert_eq!(reasons, ["end_turn", "interrupted"]);
    world.put("work/go-again");
    let answer = after.prompt(&id, "go on").await.unwrap();
    assert_eq!(answer["stopReason"], "end_turn");
    after.finish().await;
}

/// A server on stdin and stdout with one tool, `look`.
fn docs_server(world: &World, python: &[String]) -> Value {
    let script = r#"import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    r = {}
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "s", "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "look", "description": "d", "inputSchema": {"type": "object"}}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "seen by the server"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;
    let file = world.path("data/docs.py");
    std::fs::write(&file, script).unwrap();
    let mut args: Vec<Value> = python[1..].iter().map(|arg| json!(arg)).collect();
    args.push(json!(file));
    json!({"name": "docs", "command": python[0], "args": args, "env": []})
}

/// Two sessions of one client. The first has an MCP server, an added folder, a title of the user and is in plan mode; the
/// second has none of it, and what it changed before a cancel is its own.
#[tokio::test(flavor = "multi_thread")]
async fn what_one_session_has_and_changes_is_not_the_others() {
    let Some(python) = crate::test_python::python_for("session wire") else {
        return;
    };
    let world = World::new(vec![], json!({}));
    std::fs::create_dir(world.path("extra")).unwrap();
    let note = world.path("extra/note.txt");
    std::fs::write(&note, "before\n").unwrap();
    let client = world.client(json!({})).await;
    let auto = async |id: &str| {
        let mode = json!({"sessionId": id, "modeId": "auto"});
        client.request("session/set_mode", mode).await.unwrap();
    };
    let new = json!({"cwd": world.path("work"), "mcpServers": [docs_server(&world, &python)],
                     "additionalDirectories": [world.path("extra")]});
    let made = client.request("session/new", new).await.unwrap();
    let first = made["sessionId"].as_str().unwrap().to_string();
    auto(&first).await;
    let second = world.acp_session(&client, "other").await;
    let ask = async |method: &str, id: &str, mut members: Value| {
        members["sessionId"] = json!(id);
        let method = format!("_ish/session/{method}");
        client.request(&method, members).await.unwrap()
    };

    // 18 and the server: only the first session has them
    world.model.push([
        response(
            None,
            vec![call(
                "w1",
                "write",
                json!({"path": note, "content": "after\n"}),
            )],
        ),
        response(None, vec![call("l1", "mcp__docs__look", json!({}))]),
        response(Some("one"), vec![]),
        response(Some("two"), vec![]),
    ]);
    client.prompt(&first, "The first").await.unwrap();
    client.prompt(&second, "The second").await.unwrap();
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "after\n");
    let offered = |n: usize| world.model.seen.lock()[n].tools.clone();
    assert!(world.model.seen.lock()[2]
        .history
        .contains("seen by the server"));
    assert!(
        offered(0).contains(&"mcp__docs__look".into()),
        "{:?}",
        offered(0)
    );
    assert!(
        !offered(3).contains(&"mcp__docs__look".into()),
        "{:?}",
        offered(3)
    );
    let info = ask("info", &second, json!({})).await;
    assert_eq!(info["folders"], json!([]), "{info}");

    // 12: each has the title of its own first prompt, and a new one stays where it was set
    let title = json!({"sessionId": first, "title": "Renamed"});
    client.request("session/set_title", title).await.unwrap();
    let titles = [&first, &second].map(|id| world.host.info(id).unwrap().title);
    assert_eq!(titles, ["Renamed", "The second"].map(|t| Some(t.into())));

    // 17: plan mode of the first
    let plan = json!({"sessionId": first, "modeId": "plan"});
    client.request("session/set_mode", plan).await.unwrap();
    client.prompt(&first, "Plan it").await.unwrap();
    client.prompt(&second, "Do it").await.unwrap();
    let has = |n: usize, tool: &str| offered(n).iter().any(|name| name == tool);
    assert_eq!([has(4, "present_plan"), has(4, "write")], [true, false]);
    assert_eq!([has(5, "present_plan"), has(5, "write")], [false, true]);

    // 11: what a cancelled turn changed is listed, in its own session
    let kept = json!({"path": "kept.txt", "content": "kept"});
    world.model.push([
        response(None, vec![call("w2", "write", kept)]),
        bash("b2", GATED),
    ]);
    let turn = client.start_prompt(&second, "Change it");
    client
        .wait_until("the running command", |_| {
            let updates = of_kind(&client.updates(&second), "tool_call_update");
            updates
                .iter()
                .any(|u| u["toolCallId"] == "b2" && u["content"].to_string().contains("ready"))
        })
        .await;
    client.notify("session/cancel", json!({ "sessionId": second }));
    assert_eq!(turn.wait().await.unwrap()["stopReason"], "cancelled");
    let changed = ask("changes", &second, json!({})).await;
    let files = changed["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{changed}");
    assert!(files[0]["path"].as_str().unwrap().ends_with("kept.txt"));
    assert_eq!(files[0]["status"], "added");
    let changed = ask("changes", &first, json!({})).await;
    let files = changed["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{changed}");
    assert!(files[0]["path"].as_str().unwrap().ends_with("note.txt"));
    assert_eq!(files[0]["attribution"], "tool", "{changed}");

    // 10 in an added folder: its file goes back, and the other session's stays
    let points = ask("checkpoints/list", &first, json!({})).await;
    let points = points["checkpoints"].as_array().unwrap();
    let oldest = points.iter().min_by_key(|point| point["number"].as_u64());
    let point = &oldest.unwrap()["checkpoint_id"];
    let back = json!({"checkpoint_id": point, "restore": "files"});
    let done = ask("checkpoints/restore", &first, back).await;
    assert_eq!(
        std::fs::read_to_string(&note).unwrap(),
        "before\n",
        "{done}"
    );
    assert!(world.path("other/kept.txt").exists());
    client.finish().await;
}

/// Feature 13 over HTTP: a copy up to a checkpoint has the conversation before it and none after.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_made_at_a_checkpoint_over_http_goes_on_from_there() {
    let world = World::new(vec![], json!({}));
    let api = world.api();
    let options = json!({"cwd": world.path("work"), "mode": "auto"});
    let id = create(&api, options).await;
    let base = format!("/api/sessions/{id}");
    for words in ["the first words", "the second words"] {
        let body = json!({"parts": [{"type": "text", "text": words}]});
        let mut turn = sse(&api, request("POST", &format!("{base}/prompt"), Some(body))).await;
        frames(&mut turn, |_| {}).await;
    }
    let (_, points) = reply(&api, request("GET", &format!("{base}/checkpoints"), None)).await;
    let points = points["checkpoints"].as_array().unwrap();
    let last = points.iter().max_by_key(|point| point["number"].as_u64());
    let at = json!({"checkpoint_id": last.unwrap()["checkpoint_id"]});
    let (status, copy) = reply(&api, request("POST", &format!("{base}/fork"), Some(at))).await;
    assert_eq!(status, 200, "{copy}");
    let base = format!("/api/sessions/{}", copy["session_id"].as_str().unwrap());
    let load = request("POST", &format!("{base}/load"), Some(json!({})));
    assert_eq!(reply(&api, load).await.0, 200);
    let body = json!({"parts": [{"type": "text", "text": "in the copy"}]});
    let mut turn = sse(&api, request("POST", &format!("{base}/prompt"), Some(body))).await;
    frames(&mut turn, |_| {}).await;
    let heard = world.model.seen.lock().last().unwrap().history.clone();
    assert!(heard.contains("the first words") && heard.contains("in the copy"));
    assert!(!heard.contains("the second words"), "{heard}");
}

/// The calls of the model's one reply, with the files `x` and `z` in the workspace, run by ish's own tools in `mode`. As
/// soon as the `n`th question is asked `asked(n)` runs, and what it returns is the answer; `None`: the test answers when
/// all are asked. Returns the history the model reads afterwards, and the calls' starts and ends, the questions and the
/// answers in the log's order.
async fn one_reply(
    world: &World,
    mode: &str,
    mut asked: impl FnMut(usize) -> Option<&'static str>,
) -> (String, Vec<String>) {
    for name in ["x", "z"] {
        std::fs::write(world.path("work").join(name), "before\n").unwrap();
    }
    let options = SessionOptions {
        cwd: Some(world.path("work").to_string_lossy().into_owned()),
        mode: Some(mode.into()),
        settings: asking(),
        ..SessionOptions::default()
    };
    let session = world.host.start_session(options).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let (mut count, mut open, mut told) = (0, Vec::new(), Vec::new());
    loop {
        let event = tokio::time::timeout(WAIT, turn.next()).await;
        let Some(event) = event.expect("an event in time") else {
            break;
        };
        let id = event.payload_str("id").unwrap_or_default();
        match event.kind.as_str() {
            "tool_start" => told.push(format!("start {id}")),
            "tool_end" => told.push(format!("end {id}")),
            "permission_requested" => told.push("asked".into()),
            "permission_resolved" => told.push("answered".into()),
            _ => {}
        }
        if event.kind.as_str() != "permission_requested" {
            continue;
        }
        open.push(event.payload_str("request_id").unwrap().to_owned());
        if let Some(answer) = asked(count) {
            for request in open.drain(..) {
                session.answer_permission(&request, answer).unwrap();
            }
        }
        count += 1;
    }
    let heard = world.model.seen.lock()[1].history.clone();
    (heard, told)
}

fn read(id: &str, path: &str) -> ToolCall {
    call(id, "read", json!({ "path": path }))
}

fn write(id: &str, path: &str) -> ToolCall {
    call(id, "write", json!({"path": path, "content": id}))
}

fn edit(id: &str, path: &str, old: &str, new: &str) -> ToolCall {
    let change = json!({"path": path, "old_string": old, "new_string": new});
    call(id, "edit", change)
}

/// A changing call starts when the calls before it have ended, and the calls after it wait for it, also while it waits for
/// the user: what the test writes while the question is open is not seen by the first read, and is by the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_waits_for_an_answer_holds_back_what_comes_after_it() {
    let calls = vec![read("r1", "x"), write("w", "new"), read("r2", "z")];
    let world = World::new(vec![response(None, calls)], json!({}));
    let (heard, told) = one_reply(&world, "ask", |_| {
        std::fs::write(world.path("work/x"), "too late for r1\n").unwrap();
        std::fs::write(world.path("work/z"), "in time for r2\n").unwrap();
        Some("allow_once")
    })
    .await;
    assert!(!heard.contains("too late for r1"), "{heard}");
    assert!(heard.contains("in time for r2"), "{heard}");
    assert!(world.path("work/new").exists());
    let in_turn = [
        "start r1", "end r1", "start w", "asked", "answered", "end w", "start r2", "end r2",
    ];
    assert_eq!(told, in_turn);
}

/// Two files by their names, and one in truth: the second edit finds only what the first one wrote.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn two_edits_run_one_after_the_other_whatever_their_paths() {
    let calls = vec![
        edit("a", "x", "before", "between"),
        edit("b", "here/x", "between", "after"),
    ];
    let world = World::new(vec![response(None, calls)], json!({}));
    std::os::unix::fs::symlink(".", world.path("work/here")).unwrap();
    let (heard, told) = one_reply(&world, "auto", |_| None).await;
    assert_eq!(told, ["start a", "end a", "start b", "end b"]);
    let now = std::fs::read_to_string(world.path("work/x")).unwrap();
    assert_eq!(now, "after\n", "{heard}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_after_an_edit_of_the_same_reply_sees_the_edit() {
    let edit = edit("e", "x", "before", "changed");
    let calls = vec![read("r1", "x"), edit, read("r2", "x")];
    let world = World::new(vec![response(None, calls)], json!({}));
    let (heard, told) = one_reply(&world, "auto", |_| None).await;
    let in_turn = [
        "start r1", "end r1", "start e", "end e", "start r2", "end r2",
    ];
    assert_eq!(told, in_turn);
    let (first, second) = (heard.find("before"), heard.rfind("changed"));
    assert!(first.is_some() && first < second, "{heard}");
}

/// Three reads that each need a yes: all three have asked before the first is answered, so none waits for another.
#[tokio::test(flavor = "multi_thread")]
async fn three_reads_of_one_reply_run_together() {
    let calls = vec![read("a", "x"), read("b", "z"), read("c", "x")];
    let asks = json!({"rules": [{"kind": "tool", "tool": "read", "effect": "ask"}]});
    let world = World::new(vec![response(None, calls)], asks);
    let (heard, told) = one_reply(&world, "ask", |n| (n == 2).then_some("allow_once")).await;
    let calls = told.iter().filter(|told| told.contains(' '));
    let together = ["start a", "start b", "start c", "end a", "end b", "end c"];
    assert_eq!(calls.collect::<Vec<_>>(), together);
    assert_eq!(heard.matches("before").count(), 3, "{heard}");
}

/// The second write is asked about once the first was refused, and not before.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_is_over_before_the_next_one_is_asked_about() {
    let calls = vec![write("a", "one"), write("b", "two")];
    let world = World::new(vec![response(None, calls)], json!({}));
    let answers = ["reject_once", "allow_once"];
    let (_, told) = one_reply(&world, "ask", |n| Some(answers[n])).await;
    let of = |id: &str| {
        [
            &format!("start {id}"),
            "asked",
            "answered",
            &format!("end {id}"),
        ]
        .map(String::from)
    };
    assert_eq!(told, [of("a"), of("b")].concat());
    assert!(!world.path("work/one").exists());
    assert!(world.path("work/two").exists());
}

/// What a command prints comes between its start and its end, also for the second of a reply. When the process ends while
/// that one runs, the first keeps its result: it was stored when it ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_call_of_a_reply_keeps_its_result_when_the_process_ends_during_the_next() {
    let calls = ["go", "go-again"].map(|gate| json!({"command": GATED.replace("go", gate)}));
    let [first, second] = calls;
    let calls = vec![call("a", "bash", first), call("b", "bash", second)];
    let mut world = World::new(vec![response(None, calls)], json!({}));
    let options = SessionOptions {
        cwd: Some(world.path("work").to_string_lossy().into_owned()),
        mode: Some("auto".into()),
        ..SessionOptions::default()
    };
    let session = world.host.start_session(options).await.unwrap();
    let id = session.id().to_string();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut told: Vec<String> = Vec::new();
    loop {
        let event = tokio::time::timeout(WAIT, turn.next()).await;
        let event = event.expect("an event in time").expect("the turn runs");
        if let Some(what) = event.kind.as_str().strip_prefix("tool_") {
            told.push(format!("{what} {}", event.payload_str("id").unwrap()));
            told.dedup();
        }
        match told.last().map(String::as_str) {
            Some("update a") => world.put("work/go"),
            Some("update b") => break,
            _ => {}
        }
    }
    assert_eq!(
        told,
        ["start a", "update a", "end a", "start b", "update b"]
    );
    world.crash();
    let loaded = world.host.load_session(&id, None).await.unwrap().session;
    let answers: Vec<ChatMessage> = loaded
        .history()
        .into_iter()
        .map(|message| serde_json::from_value(message).unwrap())
        .filter(|message: &ChatMessage| message.role == "tool")
        .collect();
    assert!(
        answers[0].text().contains("finished"),
        "{}",
        answers[0].text()
    );
    assert_eq!(answers[1].text(), interrupted_call());
    // the command of the process that is gone ends too
    world.put("work/go-again");
    while turn.next().await.is_some() {}
}

/// A subagent's run is one typed event of the session: what it did is told once, by its own events,
/// and the trajectory is made of them, also for a run inside a run.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_run_is_told_once_and_is_whole_in_the_trajectory() {
    let helper = json!({"subagent_name": "helper", "prompt": "look"});
    let script = vec![
        response(None, vec![call("c1", "task", helper)]),
        response(
            Some("looking"),
            vec![call("inner", "bash", json!({"command": "echo inside"}))],
        ),
        response(Some("the helper is done"), vec![]),
        response(Some("done"), vec![]),
    ];
    let world = World::new(script, json!({}));
    let client = world.client(json!({})).await;
    let id = world.acp_session(&client, "work").await;
    client.prompt(&id, "go").await.unwrap();

    let log = world.host.stored_events(&id, 0).unwrap();
    let told: Vec<&CoreEvent> = log.iter().filter(|e| e.kind == "subagent").collect();
    let [ended] = told.as_slice() else {
        panic!("one run, one event: {told:?}")
    };
    assert_eq!(
        ended.payload,
        json!({"tool_call_id": "c1", "name": "helper", "task": "look",
               "content": "the helper is done", "stop_reason": "end_turn"})
    );
    assert_eq!(ended.parent_tool_call_id, None);
    let at = |kind: &str, parent: Option<&str>| {
        let found = |e: &&CoreEvent| e.kind == kind && e.parent_tool_call_id.as_deref() == parent;
        log.iter().rfind(found).unwrap().sequence
    };
    assert!(at("token", Some("c1")) < ended.sequence);
    assert!(ended.sequence < at("tool_end", None));

    let mut trajectory = crate::atif::SessionTrajectory::new(&id, "m");
    log.iter().for_each(|event| trajectory.push(event));
    let doc = trajectory.finish().unwrap();
    let child = json!(doc["subagent_trajectories"][0]["steps"]).to_string();
    for said in ["look", "looking", "echo inside", "the helper is done"] {
        assert!(child.contains(said), "{said}: {child}");
    }
}

/// A run inside a run is embedded in the trajectory of the run that made it, not in the session's.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_inside_a_subagent_is_in_the_trajectory_at_its_own_level() {
    let helper = json!({"subagent_name": "helper", "prompt": "look"});
    let inner = json!({"subagent_name": "inner", "prompt": "look deeper"});
    let script = vec![
        response(None, vec![call("c1", "task", helper)]),
        response(Some("asking"), vec![call("c2", "task", inner)]),
        response(
            Some("digging"),
            vec![call("c3", "bash", json!({"command": "echo deepest"}))],
        ),
        response(Some("found it"), vec![]),
        response(Some("the helper is done"), vec![]),
        response(Some("done"), vec![]),
    ];
    let world = World::new(script, json!({}));
    let client = world.client(json!({})).await;
    let id = world.acp_session(&client, "work").await;
    client.prompt(&id, "go").await.unwrap();

    let mut trajectory = crate::atif::SessionTrajectory::new(&id, "m");
    let log = world.host.stored_events(&id, 0).unwrap();
    log.iter().for_each(|event| trajectory.push(event));
    let doc = trajectory.finish().unwrap();
    let outer = &doc["subagent_trajectories"][0];
    assert_eq!(
        outer["final_metrics"]["extra"]["subagent_name"], "helper",
        "{doc}"
    );
    let inner = &outer["subagent_trajectories"][0];
    assert_eq!(
        inner["final_metrics"]["extra"]["subagent_name"], "inner",
        "{doc}"
    );
    assert!(inner["steps"].to_string().contains("echo deepest"), "{doc}");
    assert!(
        !outer["steps"].to_string().contains("echo deepest"),
        "{doc}"
    );
    assert!(!doc["steps"].to_string().contains("echo deepest"), "{doc}");
}

/// A run that failed or was cancelled has no `subagent` event: the end of its call places its steps.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_run_that_did_not_end_keeps_its_steps_in_the_trajectory() {
    let helper = json!({"subagent_name": "helper", "prompt": "look"});
    let script = vec![
        response(None, vec![call("c1", "task", helper)]),
        response(
            Some("looking"),
            vec![call("inside", "bash", json!({"command": "echo inside"}))],
        ),
        response(Some("the helper is done"), vec![]),
        response(Some("done"), vec![]),
    ];
    let world = World::new(script, json!({}));
    let client = world.client(json!({})).await;
    let id = world.acp_session(&client, "work").await;
    client.prompt(&id, "go").await.unwrap();
    let whole = world.host.stored_events(&id, 0).unwrap();

    for (status, stop_reason) in [("failed", "error"), ("cancelled", "cancelled")] {
        // The same log, as a run that did not end leaves it.
        let mut log = whole.clone();
        log.retain(|event| event.kind != "subagent");
        for event in &mut log {
            if event.kind == "tool_end" && event.payload["id"] == "c1" {
                event.payload["status"] = json!(status);
                event.payload["result"] = json!("the model is gone");
            }
        }
        let mut trajectory = crate::atif::SessionTrajectory::new(&id, "m");
        log.iter().for_each(|event| trajectory.push(event));
        let doc = trajectory.finish().unwrap();
        let child = &doc["subagent_trajectories"][0];
        assert_eq!(
            child["final_metrics"]["extra"]["stop_reason"], stop_reason,
            "{doc}"
        );
        assert_eq!(
            child["final_metrics"]["extra"]["content"], "the model is gone",
            "{doc}"
        );
        assert!(child["steps"].to_string().contains("echo inside"), "{doc}");
    }
}

/// A kind the loop sends and a session does not know is a fault of ish: a test build stops on it.
#[cfg(debug_assertions)]
#[tokio::test]
async fn a_loop_event_of_an_unknown_kind_reaches_no_client() {
    let world = World::new(vec![], json!({}));
    let client = world.client(json!({})).await;
    let id = world.acp_session(&client, "work").await;
    let session = world.host.session(&id).unwrap();
    let before = world.host.stored_events(&id, 0).unwrap().len();
    let unknown = crate::types::StreamEvent {
        event_type: "x_unknown".to_string(),
        ..Default::default()
    };
    let ingesting = session.clone();
    let stopped = tokio::spawn(async move { ingesting.ingest(unknown) }).await;
    let panic = stopped.expect_err("a test build stops").into_panic();
    let said = panic.downcast_ref::<String>().map(String::as_str);
    assert!(
        said.is_some_and(|said| said.contains("does not know the loop event `x_unknown`")),
        "{said:?}"
    );
    assert_eq!(world.host.stored_events(&id, 0).unwrap().len(), before);
}

#[test]
fn a_forwarded_event_of_an_unknown_kind_is_refused() {
    let event = |kind: &str| crate::types::StreamEvent {
        event_type: kind.to_string(),
        ..Default::default()
    };
    let refused = crate::session::forward_child_event("c1", event("progress")).unwrap_err();
    assert_eq!(
        refused.code,
        ish_data_plane::events::UiErrorCode::InvalidArgument
    );
    assert_eq!(
        crate::session::forward_child_event("c1", event("token")).ok(),
        Some(false)
    );
}

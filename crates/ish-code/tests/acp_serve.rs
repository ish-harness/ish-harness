//! `ish code serve-acp` through `ish_code::acp::serve_with_model` (what `serve-acp` runs on stdin and
//! stdout, with the session store of `--config-dir`) over a byte stream: a scripted client speaks
//! newline-delimited JSON-RPC to it while a scripted model answers each turn. Covers the mode every
//! session starts in (`--mode`), `session/close` and `session/delete`, what a disconnect ends, and
//! that a starting server keeps every stored session.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use ish_code::cli::parse_options_from;
use ish_data_plane::types::{ChatMessage, ModelResponse, ToolCall};
use ish_models::ModelBackend;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, WriteHalf};

const KEY_VAR: &str = "ISH_TEST_ACP_SERVE_KEY";
/// The longest any wait takes before the test fails instead of hanging.
const WAIT: Duration = Duration::from_secs(60);

/// A folder of its own under the temp folder, removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ish-acp-serve-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(path.join("ws")).unwrap();
        Self(path)
    }

    fn ws(&self) -> PathBuf {
        self.0.join("ws").canonicalize().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reply(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ModelResponse {
    reply(
        None,
        vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }],
    )
}

/// Answers from a script and keeps the names of the tools offered with each request.
struct Script {
    replies: Mutex<Vec<ModelResponse>>,
    offered: Mutex<Vec<Vec<String>>>,
    /// The text of each request's history.
    asked: Mutex<Vec<String>>,
}

impl Script {
    fn new(replies: Vec<ModelResponse>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies),
            offered: Mutex::new(Vec::new()),
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl ModelBackend for Script {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        let mut replies = self.replies.lock().unwrap();
        Ok(if replies.is_empty() {
            reply(Some("done"), vec![])
        } else {
            replies.remove(0)
        })
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        let mut names: Vec<String> = tools
            .iter()
            .filter_map(|tool| {
                tool.pointer("/function/name")
                    .or_else(|| tool.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        names.sort();
        self.offered.lock().unwrap().push(names);
        let asked = serde_json::to_string(history).unwrap();
        self.asked.lock().unwrap().push(asked);
        self.generate(history).await
    }
}

type Handler = Box<dyn FnMut(&str, &Value) -> Value + Send>;

/// The client side of the connection.
struct Client {
    lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
    write: Option<WriteHalf<DuplexStream>>,
    next_id: i64,
    /// Every message the agent sent.
    seen: Vec<Value>,
    /// Answers the agent's requests (method, params) → result.
    handler: Handler,
    server: tokio::task::JoinHandle<Result<(), String>>,
}

impl Client {
    async fn send(&mut self, value: Value) {
        let write = self.write.as_mut().expect("connected");
        write
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
    }

    /// Reads one message; a request from the agent is answered with the handler.
    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("the server answers in time")
            .unwrap()
            .expect("the server is still connected");
        let message: Value = serde_json::from_str(&line).unwrap();
        self.seen.push(message.clone());
        if let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) {
            let result = (self.handler)(method, &message["params"]);
            let id = id.clone();
            self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                .await;
        }
        message
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let message = self.read().await;
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
        }
    }

    async fn new_session(&mut self, cwd: &Path) -> (String, Value) {
        let answer = self
            .request(
                "session/new",
                json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}),
            )
            .await;
        let result = answer["result"].clone();
        (
            result["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("no session id: {answer}"))
                .to_string(),
            result,
        )
    }

    async fn prompt(&mut self, session: &str, text: &str) -> Value {
        self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
        .await
    }

    /// The agent's requests named `method`.
    fn requests(&self, method: &str) -> Vec<Value> {
        self.seen
            .iter()
            .filter(|m| m["method"] == method && m.get("id").is_some())
            .map(|m| m["params"].clone())
            .collect()
    }

    /// Ends the connection and waits for the server to return.
    async fn disconnect(mut self) {
        let mut write = self.write.take().expect("connected");
        write.shutdown().await.unwrap();
        drop(write);
        tokio::time::timeout(WAIT, &mut self.server)
            .await
            .expect("the server returns after the client left")
            .expect("server task")
            .expect("the server ends without an error");
    }
}

/// `serve-acp` with these extra arguments, its sessions in `dir`'s workspace and store.
async fn connect(dir: &Scratch, extra: &[&str], model: Arc<Script>, handler: Handler) -> Client {
    let ws = dir.ws();
    let config = dir.0.join("config");
    let mut args: Vec<String> = vec![
        "serve-acp".into(),
        "--workspace".into(),
        ws.to_string_lossy().into_owned(),
        "--config-dir".into(),
        config.to_string_lossy().into_owned(),
        "--model".into(),
        "stub-model".into(),
        "--api-key-env".into(),
        KEY_VAR.into(),
    ];
    args.extend(extra.iter().map(|a| a.to_string()));
    let options = parse_options_from(args.into_iter()).unwrap();
    let env: ish_code::acp::EnvFn =
        Arc::new(|name| (name == KEY_VAR).then(|| "fake-key-for-the-acp-test".into()));
    let (client_end, server_end) = duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server_end);
    let server = tokio::spawn(async move {
        ish_code::acp::serve_with_model(server_read, server_write, &options, env, model).await
    });
    let (client_read, client_write) = tokio::io::split(client_end);
    let mut client = Client {
        lines: BufReader::new(client_read).lines(),
        write: Some(client_write),
        next_id: 1,
        seen: Vec::new(),
        handler,
        server,
    };
    let init = client
        .request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert!(init.get("result").is_some(), "{init}");
    client
}

fn refuse_everything() -> Handler {
    Box::new(|method, _| panic!("the agent sent an unexpected request: {method}"))
}

fn stop_reason(answer: &Value) -> &str {
    answer["result"]["stopReason"].as_str().unwrap_or("")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_acp_mode_readonly_starts_every_session_read_only() {
    let dir = Scratch::new("readonly");
    let ws = dir.ws();
    let model = Script::new(vec![
        call("w", "write", json!({"path": "written.txt", "content": "x"})),
        call("b", "bash", json!({"command": "echo ran > ran.txt"})),
        call(
            "e",
            "edit",
            json!({"path": "kept.txt", "old_string": "a", "new_string": "b"}),
        ),
        reply(Some("done"), vec![]),
    ]);
    std::fs::write(ws.join("kept.txt"), "a").unwrap();
    let mut client = connect(
        &dir,
        &["--mode", "readonly"],
        model.clone(),
        refuse_everything(),
    )
    .await;
    let (session, created) = client.new_session(&ws).await;
    assert_eq!(created["modes"]["currentModeId"], "readonly", "{created}");
    let answer = client.prompt(&session, "change things").await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    // the model is offered only the read-only tools, and nothing it asks for changes the workspace
    let offered = model.offered.lock().unwrap().clone();
    assert!(!offered.is_empty());
    for names in &offered {
        assert_eq!(names, &["glob", "grep", "read"], "{offered:?}");
    }
    assert!(!ws.join("written.txt").exists());
    assert!(!ws.join("ran.txt").exists());
    assert_eq!(std::fs::read_to_string(ws.join("kept.txt")).unwrap(), "a");
    assert!(client.requests("session/request_permission").is_empty());
    client.disconnect().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_acp_mode_ask_asks_before_every_write_edit_and_bash() {
    let dir = Scratch::new("ask");
    let ws = dir.ws();
    std::fs::write(ws.join("edited.txt"), "before").unwrap();
    let model = Script::new(vec![
        call("w", "write", json!({"path": "written.txt", "content": "x"})),
        call(
            "e",
            "edit",
            json!({"path": "edited.txt", "old_string": "before", "new_string": "after"}),
        ),
        call("b", "bash", json!({"command": "echo ran > ran.txt"})),
        reply(Some("done"), vec![]),
    ]);
    // At each request: the tool, and whether its change had already happened.
    let asked: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let handler: Handler = {
        let (asked, ws) = (asked.clone(), ws.clone());
        Box::new(move |method, params| {
            assert_eq!(method, "session/request_permission");
            let tool = params["toolCall"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let done = match tool.as_str() {
                "write" => ws.join("written.txt").exists(),
                "edit" => std::fs::read_to_string(ws.join("edited.txt")).unwrap() != "before",
                "bash" => ws.join("ran.txt").exists(),
                other => panic!("permission asked for {other}"),
            };
            asked.lock().unwrap().push((tool, done));
            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
        })
    };
    let mut client = connect(&dir, &["--mode", "ask"], model, handler).await;
    let (session, created) = client.new_session(&ws).await;
    assert_eq!(created["modes"]["currentModeId"], "ask", "{created}");
    let answer = client.prompt(&session, "change things").await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    assert_eq!(
        *asked.lock().unwrap(),
        [
            ("write".to_string(), false),
            ("edit".to_string(), false),
            ("bash".to_string(), false)
        ]
    );
    // allowed, each then ran
    assert_eq!(
        std::fs::read_to_string(ws.join("written.txt")).unwrap(),
        "x"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("edited.txt")).unwrap(),
        "after"
    );
    assert!(ws.join("ran.txt").exists());
    client.disconnect().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_acp_without_mode_starts_in_auto_and_refuses_an_unknown_mode() {
    let dir = Scratch::new("auto");
    let ws = dir.ws();
    let mut client = connect(&dir, &[], Script::new(vec![]), refuse_everything()).await;
    let (_, created) = client.new_session(&ws).await;
    assert_eq!(created["modes"]["currentModeId"], "auto", "{created}");
    client.disconnect().await;

    // Refused with the command line, before a server starts.
    let error = parse_options_from(
        ["serve-acp", "--mode", "careful"]
            .into_iter()
            .map(str::to_string),
    )
    .expect_err("an unknown mode is refused");
    assert!(error.contains("careful"), "{error}");
}

/// The stored log of `session` in the server's store.
fn stored_kinds(dir: &Scratch, session: &str) -> Vec<String> {
    let store =
        ish_engine::session::SessionStore::open(&dir.0.join("config").join("sessions.db")).unwrap();
    store
        .events_after(session, 0, usize::MAX >> 1)
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disconnect_closes_the_sessions_and_ends_their_background_jobs() {
    let dir = Scratch::new("disconnect");
    let ws = dir.ws();
    let model = Script::new(vec![
        call(
            "b",
            "bash",
            json!({"command": "sleep 60 > /dev/null 2>&1 &"}),
        ),
        reply(Some("started"), vec![]),
    ]);
    let mut client = connect(&dir, &[], model, refuse_everything()).await;
    let (session, _) = client.new_session(&ws).await;
    let answer = client.prompt(&session, "start a job").await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    client.disconnect().await;
    let kinds = stored_kinds(&dir, &session);
    assert!(
        kinds.iter().any(|k| k == "background_job_started"),
        "{kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| k == "background_job_ended"),
        "{kinds:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some("session_closed"));
}

/// The folder of the stored full output a capped `bash` result names.
fn stored_output_folder(result: &str) -> PathBuf {
    let path = result
        .split("full output: ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no stored output in: {result}"));
    Path::new(path).parent().unwrap().to_path_buf()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_delete_removes_the_log_and_the_tool_output_folder_and_close_keeps_the_log() {
    let dir = Scratch::new("delete");
    let ws = dir.ws();
    let long = "for i in $(seq 1 3000); do echo line-$i-of-a-long-output; done";
    let model = Script::new(vec![
        call("b", "bash", json!({"command": long})),
        reply(Some("one"), vec![]),
        reply(Some("two"), vec![]),
    ]);
    let mut client = connect(&dir, &[], model, refuse_everything()).await;
    let (deleted, _) = client.new_session(&ws).await;
    let answer = client.prompt(&deleted, "print a lot").await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    let result = client
        .seen
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "tool_call_update")
        .filter_map(|m| m["params"]["update"]["rawOutput"].as_str())
        .find(|r| r.contains("full output: "))
        .expect("a capped bash result")
        .to_string();
    let folder = stored_output_folder(&result);
    assert!(folder.is_dir(), "{}", folder.display());
    // beside the store, where nothing else cleans
    let root = folder.parent().unwrap().to_string_lossy();
    assert!(root.ends_with(".db.outputs"), "{root}");

    let (closed, _) = client.new_session(&ws).await;
    let answer = client.prompt(&closed, "hello").await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    let answer = client
        .request("session/close", json!({"sessionId": closed}))
        .await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    let answer = client
        .request(
            "session/load",
            json!({"sessionId": closed, "cwd": ws.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    assert!(
        answer.get("result").is_some(),
        "a closed session loads: {answer}"
    );

    let answer = client
        .request("session/delete", json!({"sessionId": deleted}))
        .await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    assert!(!folder.exists(), "{} is left", folder.display());
    // the log goes once its last reader is done
    let store =
        ish_engine::session::SessionStore::open(&dir.0.join("config").join("sessions.db")).unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    while store.exists(&deleted).unwrap() {
        assert!(tokio::time::Instant::now() < deadline, "the log stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let answer = client
        .request(
            "session/load",
            json!({"sessionId": deleted, "cwd": ws.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    assert!(answer.get("error").is_some(), "{answer}");
    client.disconnect().await;
}

/// ish deletes no session on its own: a year old or one of hundreds, each is listed and loads,
/// with its stored tool outputs, until the client deletes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_starting_server_keeps_every_stored_session_until_it_is_deleted() {
    use ish_engine::session::{SessionState, SessionStore};
    let dir = Scratch::new("keep");
    let ws = dir.ws();
    let db = dir.0.join("config").join("sessions.db");
    // a session of an earlier server, with a stored tool output
    let long = "for i in $(seq 1 3000); do echo line-$i-of-a-long-output; done";
    let model = Script::new(vec![
        call("b", "bash", json!({"command": long})),
        reply(Some("one"), vec![]),
    ]);
    let mut client = connect(&dir, &[], model, refuse_everything()).await;
    let (old, _) = client.new_session(&ws).await;
    let answer = client.prompt(&old, "print a lot").await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    let result = client
        .seen
        .iter()
        .filter_map(|m| m["params"]["update"]["rawOutput"].as_str())
        .find(|r| r.contains("full output: "))
        .expect("a capped bash result")
        .to_string();
    let folder = stored_output_folder(&result);
    client.disconnect().await;
    // more than two pages of others, and all of them last used over a year ago
    let store = SessionStore::open(&db).unwrap();
    let ours = SessionState {
        agent_name: Some("ish-code".into()),
        cwd: Some(ws.to_string_lossy().into_owned()),
        ..SessionState::default()
    };
    let mut all: Vec<String> = (0..230).map(|n| format!("stored-{n}")).collect();
    for id in &all {
        store.create_session(id, &ours).unwrap();
    }
    all.push(old.clone());
    let long_ago = SessionStore::now_ms() - 400 * 24 * 60 * 60 * 1000;
    let aged = rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE ui_sessions SET updated_ms = ?1", [long_ago])
        .unwrap();
    assert_eq!(aged, all.len());

    let mut client = connect(&dir, &[], Script::new(vec![]), refuse_everything()).await;
    let mut listed = Vec::new();
    let mut page = json!({});
    loop {
        let answer = client.request("session/list", page).await;
        let sessions = answer["result"]["sessions"].as_array().unwrap();
        listed.extend(
            sessions
                .iter()
                .map(|s| s["sessionId"].as_str().unwrap().to_string()),
        );
        match answer["result"].get("nextCursor") {
            Some(cursor) => page = json!({"cursor": cursor}),
            None => break,
        }
    }
    let mut expected = all.clone();
    expected.sort();
    listed.sort();
    assert_eq!(listed, expected);
    for id in &all {
        let answer = client
            .request(
                "session/load",
                json!({"sessionId": id, "cwd": ws.to_string_lossy(), "mcpServers": []}),
            )
            .await;
        assert!(answer.get("result").is_some(), "{id}: {answer}");
        let answer = client
            .request("session/close", json!({"sessionId": id}))
            .await;
        assert_eq!(answer["result"], json!({}), "{id}: {answer}");
    }
    assert!(folder.is_dir(), "{} was removed", folder.display());

    let answer = client
        .request("session/delete", json!({"sessionId": old}))
        .await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    client.disconnect().await;
    assert!(!folder.exists(), "{} is left", folder.display());
    let mut left = all.clone();
    left.retain(|id| store.summary(id).unwrap().is_some());
    left.sort();
    expected.retain(|id| *id != old);
    assert_eq!(left, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_acp_offers_and_runs_the_commands_and_the_skills_of_the_folder() {
    let dir = Scratch::new("commands");
    let ws = dir.ws();
    for name in ["review", "undo"] {
        let skill = ws.join(".ish/skills").join(name);
        std::fs::create_dir_all(&skill).unwrap();
        let text = format!("---\nname: {name}\ndescription: The {name} skill\n---\nDo it.\n");
        std::fs::write(skill.join("SKILL.md"), text).unwrap();
    }
    let model = Script::new(vec![reply(Some("reviewed"), vec![])]);
    let mut client = connect(&dir, &["--skills"], model.clone(), refuse_everything()).await;
    let (session, _) = client.new_session(&ws).await;
    let workspace = format!("workspace: {}", json!(ws));
    let answers = [
        ("/skills", "review: The review skill\nundo: The undo skill"),
        ("/context", workspace.as_str()),
        ("/status", "Model: stub-model"),
        ("/undo", "Nothing to undo"),
        ("/review it", "reviewed"),
    ];
    for (line, expected) in answers {
        let before = client.seen.len();
        let answer = client.prompt(&session, line).await;
        assert_eq!(stop_reason(&answer), "end_turn", "{line}: {answer}");
        let updates = client.seen[before..].iter().map(|m| &m["params"]["update"]);
        let said: String = updates
            .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
            .map(|update| update["content"]["text"].as_str().unwrap())
            .collect();
        assert!(said.contains(expected), "{line}: {said}");
    }
    // Only the skill asked the model.
    assert_eq!(model.offered.lock().unwrap().len(), 1);
    let mut offers = client.seen.iter().map(|m| &m["params"]["update"]);
    let offer = offers
        .rfind(|update| update["sessionUpdate"] == "available_commands_update")
        .expect("the commands are offered");
    let commands = offer["availableCommands"].as_array().unwrap();
    let names: Vec<&str> = commands
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    let expected = [
        "undo", "compact", "plan", "context", "status", "skills", "review",
    ];
    assert_eq!(names, expected);
    // The option takes the skill out of what is offered, and puts it back.
    for (on, count) in [(false, expected.len() - 1), (true, expected.len())] {
        let before = client.seen.len();
        let set = json!({"sessionId": session, "configId": "skills", "value": if on { "on" } else { "off" }});
        let answer = client.request("session/set_config_option", set).await;
        assert!(answer["error"].is_null(), "{answer}");
        client.prompt(&session, "/skills").await;
        let updates = client.seen[before..].iter().map(|m| &m["params"]["update"]);
        let offers: Vec<usize> = updates
            .filter(|update| update["sessionUpdate"] == "available_commands_update")
            .map(|update| update["availableCommands"].as_array().unwrap().len())
            .collect();
        assert_eq!(offers, [count]);
    }
    client.disconnect().await;
}

fn skill(folder: &Path, name: &str, description: &str) {
    let skill = folder.join(".ish/skills").join(name);
    std::fs::create_dir_all(&skill).unwrap();
    let text = format!("---\nname: {name}\ndescription: {description}\n---\nDo it.\n");
    std::fs::write(skill.join("SKILL.md"), text).unwrap();
}

/// The skills and descriptions of the last list of commands the client was sent.
fn offered_skills(client: &Client) -> Vec<(String, String)> {
    let mut updates = client.seen.iter().map(|m| &m["params"]["update"]);
    let offer = updates
        .rfind(|update| update["sessionUpdate"] == "available_commands_update")
        .expect("the commands are offered");
    let commands = offer["availableCommands"].as_array().unwrap();
    let text = |value: &Value| value.as_str().unwrap().to_string();
    let commands = commands
        .iter()
        .map(|command| (text(&command["name"]), text(&command["description"])));
    let built_in = ["undo", "compact", "plan", "context", "status", "skills"];
    commands
        .filter(|(name, _)| !built_in.contains(&name.as_str()))
        .collect()
}

/// Skills and instruction files are those of every folder of the session, those of an untrusted
/// folder too; of two skills of one name `cwd`'s is kept, then that of the folder added first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_acp_reads_the_skills_and_instructions_of_the_added_folders() {
    let dir = Scratch::new("folders");
    let ws = dir.ws();
    let [first, second] = ["first", "second"].map(|name| {
        let folder = dir.0.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("AGENTS.md"), format!("rules of {name}")).unwrap();
        let folder = folder.canonicalize().unwrap();
        skill(&folder, "shared", &format!("shared of {name}"));
        skill(&folder, name, &format!("only in {name}"));
        skill(&folder, "both", &format!("both of {name}"));
        folder
    });
    std::fs::write(ws.join("AGENTS.md"), "rules of the workspace").unwrap();
    skill(&ws, "shared", "shared of the workspace");
    let model = Script::new(Vec::new());
    let mut client = connect(&dir, &["--skills"], model.clone(), refuse_everything()).await;
    let answer = client
        .request(
            "session/new",
            json!({"cwd": ws.to_string_lossy(), "mcpServers": [],
                   "additionalDirectories": [first.to_string_lossy()]}),
        )
        .await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_string();
    let pair = |name: &str, description: &str| (name.to_string(), description.to_string());
    let at_start = [
        pair("shared", "shared of the workspace"),
        pair("both", "both of first"),
        pair("first", "only in first"),
    ];
    let prompted = |model: &Script| model.asked.lock().unwrap().last().unwrap().clone();
    client.prompt(&session, "go").await;
    assert_eq!(offered_skills(&client), at_start);
    let asked = prompted(&model);
    let at = |text: &str| {
        asked
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {asked}"))
    };
    assert!(at("rules of the workspace") < at("Instructions of the added workspace folder"));
    assert!(at("Instructions of the added workspace folder") < at("rules of first"));
    assert!(asked.contains("only in first") && !asked.contains("rules of second"));

    let folder = |path: &Path| json!({"sessionId": session, "path": path.to_string_lossy()});
    let answer = client
        .request("_ish/session/folders/add", folder(&second))
        .await;
    assert!(answer["error"].is_null(), "{answer}");
    let mut with_both = at_start.to_vec();
    with_both.push(pair("second", "only in second"));
    // Before any turn: the change of folders lists the commands again.
    let listed = client.seen.len();
    while offered_skills(&client) != with_both {
        client.read().await;
        assert!(
            client.seen.len() < listed + 20,
            "{:?}",
            offered_skills(&client)
        );
    }
    client.prompt(&session, "go").await;
    assert_eq!(offered_skills(&client), with_both);
    let asked = prompted(&model);
    assert!(
        asked.contains("rules of second") && asked.contains("only in second"),
        "{asked}"
    );

    let answer = client
        .request("_ish/session/folders/remove", folder(&first))
        .await;
    assert!(answer["error"].is_null(), "{answer}");
    client.prompt(&session, "go").await;
    assert_eq!(
        offered_skills(&client),
        [
            pair("shared", "shared of the workspace"),
            pair("both", "both of second"),
            pair("second", "only in second"),
        ]
    );
    let asked = prompted(&model);
    assert!(!asked.contains("rules of first") && !asked.contains("only in first"));
    client.disconnect().await;
}

//! One client drives the built `ish code serve-acp` over its stdin and stdout through what a user interface needs of
//! a session: settings, trust and features, messages that wait, questions, permissions and rules, live output, the
//! context meter, and, after the process was killed in the middle of a turn and started again, the held messages, jobs,
//! compaction, checkpoints, changed files, titles, copies and commands. (Sign-in and the model are in
//! `code_acp_signin.rs`.) A second session cancels turns and calls an MCP server of its settings file. The model is a stub; every message of both directions is checked against the vendored ACP
//! schema. Nothing waits for a time to pass: commands wait for a file the test writes, turns for an answer it gives.

mod support;

use ish_data_plane::acp::schema::{Direction, Validator};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use support::*;

/// The longest any one message may take, on a machine that builds something else meanwhile.
const WAIT: Duration = Duration::from_secs(180);

struct Client {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    validator: Validator,
    next_id: i64,
    /// Every message of the server.
    seen: Vec<Value>,
}

impl Client {
    fn start(dir: &Scratch, stub: &Stub) -> Client {
        Client::spawn(serve(dir, stub, Some("stub-model")))
    }

    fn spawn(command: Command) -> Client {
        let capabilities = json!({
            "elicitation": {"form": {}},
            "session": {"compaction": {}, "notices": {}},
        });
        Client::offering(command, capabilities)
    }

    /// A client that says it has `capabilities`.
    fn offering(mut command: Command, capabilities: Value) -> Client {
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut client = Client {
            child,
            stdin,
            lines,
            validator: Validator::new(),
            next_id: 1,
            seen: Vec::new(),
        };
        let shaken = client.ok(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": capabilities}),
        );
        let served = shaken["_meta"]["ish"]["methods"].to_string();
        assert!(served.contains("_ish/session/queue/add"), "{shaken}");
        client
    }

    fn send(&mut self, value: Value) {
        self.validator
            .validate(Direction::ClientToAgent, &value)
            .unwrap_or_else(|e| panic!("{e}: {value}"));
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    }

    /// The first message from place `from` on that `is`, one that was read already or a later one.
    fn wait(&mut self, what: &str, from: usize, is: impl Fn(&Value) -> bool) -> Value {
        let mut at = from;
        loop {
            while at < self.seen.len() {
                if is(&self.seen[at]) {
                    return self.seen[at].clone();
                }
                at += 1;
            }
            let line = self.lines.recv_timeout(WAIT).unwrap_or_else(|_| {
                let last = self.seen.iter().rev().take(5).collect::<Vec<_>>();
                panic!("no {what}; the last messages: {last:?}")
            });
            let value: Value = serde_json::from_str(&line).unwrap();
            self.validator
                .validate(Direction::AgentToClient, &value)
                .unwrap_or_else(|e| panic!("{e}: {value}"));
            self.seen.push(value);
        }
    }

    fn start_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn result(&mut self, id: i64) -> Value {
        let answer = self.wait("answer", 0, |m| {
            m.get("method").is_none() && m["id"] == json!(id)
        });
        assert!(answer.get("error").is_none(), "{answer}");
        answer["result"].clone()
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let id = self.start_request(method, params);
        self.result(id)
    }

    /// The request the server makes from place `from` on.
    fn asked(&mut self, method: &str, from: usize) -> Value {
        self.wait(method, from, |m| m["method"] == method)
    }

    fn answer(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}));
    }

    fn choose(&mut self, request: &Value, option: &str) {
        self.answer(
            request,
            json!({"outcome": {"outcome": "selected", "optionId": option}}),
        );
    }

    /// The `session/update` of this kind from place `from` on that `is`.
    fn update(&mut self, kind: &str, from: usize, is: impl Fn(&Value) -> bool) -> Value {
        let message = self.wait(kind, from, |m| {
            let update = &m["params"]["update"];
            update["sessionUpdate"] == kind && is(update)
        });
        message["params"]["update"].clone()
    }

    /// The core event of this kind from place `from` on that `is`, however it travelled: as a notification of its own,
    /// beside an update, or in the answer of the prompt.
    fn event(&mut self, kind: &str, from: usize, is: impl Fn(&Value) -> bool) -> Value {
        let find = |message: &Value| {
            events(message)
                .into_iter()
                .find(|e| e["kind"] == kind && is(e))
        };
        let message = self.wait(kind, from, |m| find(m).is_some());
        find(&message).unwrap()
    }

    /// Ends the process as a crash would.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// The client leaves; the server ends by itself.
    fn leave(mut self) {
        drop(self.stdin.take());
        let child = &mut self.child;
        wait_until("the server ends", || child.try_wait().unwrap().is_some());
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The events a message carries whole.
fn events(message: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    if message["method"] == "_ish/session_event" {
        found.push(message["params"]["event"].clone());
    }
    for place in ["/params/update/_meta/ish/ext", "/result/_meta/ish/ext"] {
        let ext = message.pointer(place).and_then(Value::as_array);
        found.extend(ext.into_iter().flatten().cloned());
    }
    found
}

/// The session every request of a client is about.
struct Session<'a> {
    client: &'a mut Client,
    id: String,
}

impl Session<'_> {
    fn of(&self, mut params: Value) -> Value {
        params["sessionId"] = json!(self.id);
        params
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let params = self.of(params);
        self.client.ok(method, params)
    }

    fn start(&mut self, words: &str) -> i64 {
        let params = self.of(json!({"prompt": parts(words)}));
        self.client.start_request("session/prompt", params)
    }

    fn ended(&mut self, prompt: i64) -> Value {
        let result = self.client.result(prompt);
        assert_eq!(result["stopReason"], "end_turn", "{result}");
        result
    }

    /// A turn in which nobody is asked.
    fn prompt(&mut self, words: &str) -> Value {
        let prompt = self.start(words);
        self.ended(prompt)
    }

    /// What the model or a command said from place `from` on.
    fn said(&self, from: usize) -> String {
        let updates = self.client.seen[from..].iter().map(|m| &m["params"]);
        updates
            .filter(|p| p["sessionId"] == self.id.as_str())
            .filter(|p| p["update"]["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|p| p["update"]["content"]["text"].as_str())
            .collect()
    }
}

fn parts(words: &str) -> Value {
    json!([{"type": "text", "text": words}])
}

fn bash(command: &str) -> Reply {
    Reply::Tool {
        name: "bash".into(),
        args: json!({ "command": command }),
    }
}

fn says(words: &str) -> Reply {
    Reply::Text(words.into())
}

fn serve(dir: &Scratch, stub: &Stub, model: Option<&str>) -> Command {
    let mut cmd = ish(&dir.path("home"));
    cmd.args(["code", "serve-acp", "--skills", "--workspace"])
        .arg(dir.path("ws"))
        .arg("--config-dir")
        .arg(dir.path("config"))
        .arg("--db")
        .arg(dir.path("config").join("sessions.db"))
        .args(model.iter().flat_map(|model| ["--model", *model]))
        .args(["--base-url", &stub.base_url])
        .args(["--api-key-env", "STUB_KEY", "--context-window", "100000"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

/// `ish code login`, fed the default provider and `key`.
fn sign_in(dir: &Scratch, stub: &Stub, key: &str) {
    let mut command = ish(&dir.path("home"));
    command
        .args(["code", "login", "--workspace"])
        .arg(dir.path("ws"))
        .arg("--config-dir")
        .arg(dir.path("config"))
        .args(["--model", "stub-model", "--base-url", &stub.base_url])
        .args(["--api-key-env", "STUB_KEY"])
        .stdin(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let input = format!("\n{key}\n");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn ids(list: &Value) -> Vec<&str> {
    let list = list.as_array().unwrap().iter();
    list.map(|item| item["message_id"].as_str().unwrap())
        .collect()
}

fn option_names(request: &Value) -> Vec<&str> {
    let options = request["params"]["options"].as_array().unwrap().iter();
    options.map(|o| o["optionId"].as_str().unwrap()).collect()
}

#[test]
fn the_model_of_a_settings_file_is_the_one_called_unless_a_flag_names_one() {
    for (flag, called) in [(None, "file-model"), (Some("flag-model"), "flag-model")] {
        let dir = Scratch::new("acp-file-model");
        std::fs::create_dir_all(dir.path("ws")).unwrap();
        put(
            &dir.path("config").join("settings.json"),
            &json!({"model": "file-model"}).to_string(),
        );
        let stub = Stub::start(vec![says("done")]);
        let mut client = Client::spawn(serve(&dir, &stub, flag));
        let params = json!({"cwd": dir.path("ws"), "mcpServers": []});
        let new = client.ok("session/new", params);
        let option = new["configOptions"].as_array().unwrap().iter();
        let option = option.clone().find(|o| o["id"] == "model").unwrap();
        assert_eq!(option["currentValue"], called, "{new}");
        let id = new["sessionId"].as_str().unwrap().to_string();
        Session {
            client: &mut client,
            id,
        }
        .prompt("go");
        assert_eq!(stub.requests()[0].body["model"], called);
        client.leave();
    }
}

#[test]
fn a_client_uses_every_feature_of_a_session_across_a_restart_of_the_built_binary() {
    let dir = Scratch::new("acp-features");
    let ws = dir.path("ws");
    put(&ws.join("a.txt"), "one\n");
    put(
        &ws.join(".ish/skills/review/SKILL.md"),
        "---\nname: review\ndescription: The review skill\n---\nDo it.\n",
    );
    let allow = |words: Value| json!({"kind": "command_prefix", "words": words, "effect": "allow"});
    put(
        &ws.join(".ish/settings.json"),
        &json!({"rules": [allow(json!(["ls"]))]}).to_string(),
    );
    put(
        &dir.path("config").join("settings.json"),
        &json!({"default_mode": "ask", "models": ["second"]}).to_string(),
    );
    let ws = ws.canonicalize().unwrap();
    let long = "alpha ".repeat(4_000);
    let stub = Stub::start(vec![
        // settings and trust
        bash("ls"),
        says("listed"),
        // rules, and messages while a turn runs
        bash("git status"),
        bash("git status && touch sneaked"),
        says("first done"),
        says("summed up"),
        // live output
        // (both loops give up after longer than the test waits for anything)
        bash("echo ready; n=0; while [ ! -f go ] && [ $n -lt 4800 ]; do sleep 0.05; n=$((n+1)); done; echo finished"),
        says(&long),
        // a question, and an edit
        Reply::Tool {
            name: "ask_user".into(),
            args: json!({"question": "Which word?", "options": [{"label": "two"}, {"label": "three"}], "allow_text": false}),
        },
        Reply::Tool {
            name: "edit".into(),
            args: json!({"path": "a.txt", "edits": [{"old_string": "one", "new_string": "two"}]}),
        },
        says("edited"),
        // the process ends here
        Reply::Hang,
        // the message that waited
        says("went on"),
        // a job
        bash("(n=0; while [ ! -f job-go ] && [ $n -lt 4800 ]; do sleep 0.05; n=$((n+1)); done; echo from the job; sleep 600) & echo started"),
        says("job runs"),
        // the summary, and the turn of the copy
        says("the summary"),
        says("in the copy"),
    ]);
    let asked_of_model = || stub.requests().len();
    let last_request = || stub.requests().last().unwrap().body.to_string();

    let mut client = Client::start(&dir, &stub);
    let made = client.ok("session/new", json!({"cwd": ws, "mcpServers": []}));
    let id = made["sessionId"].as_str().unwrap().to_string();
    let mut session = Session {
        client: &mut client,
        id: id.clone(),
    };

    // 3: the settings file of the user holds, the features are options, and the project's file waits for trust
    assert_eq!(made["modes"]["currentModeId"], "ask", "{made}");
    let options = made["configOptions"].as_array().unwrap();
    let option = |id: &str| options.iter().find(|o| o["id"] == id);
    assert!(option("model").unwrap().to_string().contains("second"));
    for feature in ["planner", "subagents", "skills"] {
        assert!(option(feature).is_some(), "{feature}: {made}");
    }
    let folders = session.ok("_ish/session/trust/get", json!({}));
    let file = &folders["folders"][0];
    assert_eq!(file["state"], "untrusted", "{folders}");
    let trusted = session.ok(
        "_ish/session/trust/set",
        json!({"path": file["path"], "decision": "trusted", "content_hash": file["content_hash"]}),
    );
    assert_eq!(trusted["state"], "trusted");
    session
        .client
        .event("trust_changed", 0, |e| e["payload"]["state"] == "trusted");
    session.ok(
        "session/set_config_option",
        json!({"configId": "planner", "value": "on"}),
    );
    let permission = "session/request_permission";
    // On Windows ish reads no command, so no rule allows one: each is asked about, and no rule is offered for it.
    let commands_are_read = !cfg!(windows);
    let turn = session.start("Look around");
    if !commands_are_read {
        let request = session.client.asked(permission, 0);
        assert_eq!(option_names(&request), ["allow_once", "reject_once"]);
        session.client.choose(&request, "allow_once");
    }
    session.ended(turn);
    let asked = |client: &Client| {
        client
            .seen
            .iter()
            .filter(|m| m["method"] == permission)
            .count()
    };
    assert_eq!(
        asked(session.client),
        usize::from(!commands_are_read),
        "the trusted project allows ls"
    );
    let tools = stub.requests()[0].tool_names();
    assert!(
        tools.len() > 4,
        "the planner has a tool of its own: {tools:?}"
    );

    // 12: the first prompt is the title
    session
        .client
        .update("session_info_update", 0, |u| u["title"] == "Look around");

    // 5 and 7: messages that wait while a permission is open
    let from = session.client.seen.len();
    let turn = session.start("Begin");
    let request = session.client.asked(permission, from);
    let offered = option_names(&request);
    assert_eq!(
        offered.contains(&"allow_session"),
        commands_are_read,
        "{request}"
    );
    assert_eq!(
        request["params"]["options"]
            .to_string()
            .contains("git status"),
        commands_are_read,
        "the rule is shown: {request}"
    );
    for (name, words, delivery) in [
        ("m1", "also look at the tests", "steer"),
        ("m2", "sum it up", "queue"),
        ("m3", "not needed", "queue"),
    ] {
        let message = json!({"parts": parts(words), "message_id": name, "delivery": delivery});
        let answer = session.ok("_ish/session/queue/add", message);
        assert_eq!(answer["state"], "waiting", "{answer}");
    }
    session.ok(
        "_ish/session/queue/update",
        json!({"message_id": "m2", "parts": parts("sum up the work")}),
    );
    session.ok("_ish/session/queue/remove", json!({"message_id": "m3"}));
    let waiting = session.ok("_ish/session/queue/list", json!({}));
    assert_eq!(ids(&waiting["messages"]), ["m1", "m2"], "{waiting}");
    let next = session.client.seen.len();
    let allowed = ["allow_once", "allow_session"][usize::from(commands_are_read)];
    session.client.choose(&request, allowed);
    // the rule does not cover the compound command
    let request = session.client.asked(permission, next);
    assert!(
        request["params"].to_string().contains("sneaked"),
        "{request}"
    );
    session.client.choose(&request, "reject_once");
    session.ended(turn);
    // ACP has no message of its own for this event: it came with the next update of the turn
    session.client.event("queue_changed", from, |e| {
        e["payload"]["change"] == "removed"
    });
    let requests = stub.requests();
    assert!(
        requests[3]
            .body
            .to_string()
            .contains("also look at the tests"),
        "steered"
    );
    // the waiting message is a turn of its own, which this client is told of
    session.client.event("turn_end", from, |e| {
        e["payload"]["stop_reason"] == "end_turn"
    });
    assert!(last_request().contains("sum up the work"));
    assert!(!ws.join("sneaked").exists());
    let rules = session.ok("_ish/session/rules/list", json!({}));
    let kept = rules["rules"].as_array().unwrap();
    assert_eq!(
        kept.iter().any(|r| r["scope"] == "session"),
        commands_are_read,
        "{rules}"
    );

    // 8 and 9: a command shows what it wrote while it runs, and the meter moves
    session.ok("session/set_mode", json!({"modeId": "auto"}));
    let from = session.client.seen.len();
    let turn = session.start("Run it");
    let shown = session.client.update("tool_call_update", from, |u| {
        u["content"].to_string().contains("ready")
    });
    assert!(
        !shown["content"].to_string().contains("finished"),
        "{shown}"
    );
    assert_ne!(shown["status"], "completed", "{shown}");
    put(&ws.join("go"), "");
    session.ended(turn);
    session.client.update("tool_call_update", from, |u| {
        u["status"] == "completed" && u["content"].to_string().contains("finished")
    });
    let meter = session.client.update("usage_update", from, |_| true);
    assert_eq!(meter["size"], 100_000, "{meter}");
    assert!(meter["used"].as_u64().unwrap() > 0, "{meter}");
    assert_eq!(
        meter.get("cost"),
        None,
        "ish does not know the price: {meter}"
    );

    // 6: a question; 7: the request of an edit has its diff
    session.ok("session/set_mode", json!({"modeId": "ask"}));
    let from = session.client.seen.len();
    let turn = session.start("Change the word");
    let question = session.client.asked("elicitation/create", from);
    let choice = &question["params"]["requestedSchema"]["properties"]["choice"]["oneOf"][0];
    assert_eq!(choice["title"], "two", "{question}");
    let answer = json!({"action": "accept", "content": {"choice": choice["const"]}});
    session.client.answer(&question, answer);
    let request = session.client.asked(permission, from);
    let content = &request["params"]["toolCall"]["content"];
    let diff = content
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "diff");
    let diff = diff.unwrap_or_else(|| panic!("no diff: {request}"));
    assert_eq!(
        (&diff["oldText"], &diff["newText"]),
        (&json!("one\n"), &json!("two\n"))
    );
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
    // where no command gave the session a rule of its own, the edit does
    let allowed = ["allow_session", "allow_once"][usize::from(commands_are_read)];
    assert!(option_names(&request).contains(&allowed), "{request}");
    session.client.choose(&request, allowed);
    session.ended(turn);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "two\n");
    session.ok("session/set_title", json!({"title": "The word"}));
    session.ok("session/set_mode", json!({"modeId": "auto"}));

    // the process ends in the middle of a turn, with a message that waits
    let before = asked_of_model();
    session.start("Never answered");
    wait_until("the model is asked", || asked_of_model() > before);
    let message = json!({"parts": parts("go on"), "message_id": "later"});
    session.ok("_ish/session/queue/add", message);
    client.kill();

    let mut client = Client::start(&dir, &stub);
    let listed = client.ok("session/list", json!({"cwd": ws}));
    assert_eq!(listed["sessions"][0]["title"], "The word", "{listed}");
    let load = json!({"sessionId": id, "cwd": ws, "mcpServers": []});
    let loaded = client.ok("session/load", load);
    assert_eq!(loaded["modes"]["currentModeId"], "auto", "{loaded}");

    // 2: the key is the variable's; one stored by a sign-in can be removed by signing out
    let status = client.ok("auth/status", json!({}));
    assert_eq!(status["state"], "authenticated", "{status}");
    assert!(status.to_string().contains("STUB_KEY"), "{status}");
    sign_in(&dir, &stub, "stored-key-of-the-features-test");
    let stored = dir.path("config").join("credentials.json");
    assert!(stored.exists());
    client.ok("logout", json!({}));
    assert!(!stored.exists());
    let mut session = Session {
        client: &mut client,
        id: id.clone(),
    };
    session.client.event("turn_end", 0, |e| {
        e["payload"]["stop_reason"] == "interrupted"
    });
    assert!(
        session.said(0).contains("edited"),
        "the history was replayed"
    );

    // 16: the commands are offered, and one runs without the model
    let offered = session
        .client
        .update("available_commands_update", 0, |_| true);
    let names: Vec<&str> = offered["availableCommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    let expected = [
        "undo", "compact", "plan", "context", "status", "skills", "review",
    ];
    assert_eq!(names, expected);
    let (from, before) = (session.client.seen.len(), asked_of_model());
    session.prompt("/skills");
    assert!(
        session.said(from).contains("review: The review skill"),
        "{}",
        session.said(from)
    );
    assert_eq!(asked_of_model(), before);

    // 5: the message still waits, and runs once it may
    let held = session.ok("_ish/session/queue/list", json!({}));
    assert_eq!(
        (&held["held"], &held["reason"]),
        (&json!(true), &json!("reloaded")),
        "{held}"
    );
    assert_eq!(ids(&held["messages"]), ["later"]);
    // 1: another model holds from the next turn on
    let set = json!({"configId": "model", "value": "second"});
    session.ok("session/set_config_option", set);
    let from = session.client.seen.len();
    session.ok("_ish/session/queue/resume", json!({}));
    session.client.event("turn_end", from, |e| {
        e["payload"]["stop_reason"] == "end_turn"
    });
    assert!(session.said(from).contains("went on"));
    let asked = stub.requests().last().unwrap().body.clone();
    assert_eq!(asked["model"], "second", "{asked}");

    // 7: the rule and the trust are kept, and a rule can go
    let rules = session.ok("_ish/session/rules/list", json!({}));
    let kept = rules["rules"].as_array().unwrap().iter();
    let own = kept.clone().find(|r| r["scope"] == "session").unwrap();
    assert_eq!(kept.len(), 2, "the project's holds too: {rules}");
    session.ok(
        "_ish/session/rules/remove",
        json!({"rule_id": own["rule_id"]}),
    );
    session.client.event("rules_changed", from, |e| {
        e["payload"]["change"] == "removed"
    });

    // 15: a job is listed, read while it runs, and ended
    session.prompt("Start the job");
    let jobs = session.ok("_ish/session/jobs/list", json!({}));
    let job = jobs["jobs"][0]["job_id"].clone();
    assert_eq!(jobs["jobs"][0]["state"], "running", "{jobs}");
    put(&ws.join("job-go"), "");
    let mut read = (String::new(), 0);
    wait_until("the output of the job", || {
        let part = json!({"job_id": job, "position": read.1});
        let part = session.ok("_ish/session/jobs/output", part);
        read.0.push_str(part["text"].as_str().unwrap());
        read.1 = part["next_position"].as_u64().unwrap();
        read.0.contains("from the job\n")
    });
    let ended = session.ok("_ish/session/jobs/end", json!({ "job_id": job }));
    assert_eq!(ended["job_id"], job, "{ended}");
    session.client.event("background_job_ended", from, |e| {
        e["payload"]["job_id"] == job
    });

    // 11: what the session changed, before and after the restart
    let changes = session.ok("_ish/session/changes", json!({"diff": true}));
    let files = changes["files"].as_array().unwrap();
    let edited = files
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with("a.txt"));
    let edited = edited.unwrap_or_else(|| panic!("a.txt is missing: {changes}"));
    assert_eq!(edited["status"], "modified", "{edited}");
    assert!(edited["diff"].to_string().contains("two"), "{edited}");

    // 13: a copy that ends before the edit, and has its own turn
    let points = session.ok("_ish/session/checkpoints/list", json!({}));
    let points = points["checkpoints"].as_array().unwrap();
    let point = points
        .iter()
        .find(|p| p["prompt_preview"] == "Change the word")
        .unwrap();
    let point = point["checkpoint_id"].clone();

    // 14: the conversation is made shorter
    let from = session.client.seen.len();
    let done = session.ok(
        "_ish/session/compact",
        json!({"instructions": "Keep the word."}),
    );
    assert_eq!(done["status"], "completed", "{done}");
    assert!(last_request().contains("Keep the word."));
    let ended = |u: &Value| u["_meta"]["ish"]["event"]["kind"] == "compaction";
    session.client.update("compaction_update", from, ended);

    let copy = session.ok("_ish/session/fork", json!({ "checkpoint_id": point }));
    let copy = copy["session_id"].as_str().unwrap().to_string();
    assert_ne!(copy, id);
    let mut other = Session {
        client: &mut *session.client,
        id: copy,
    };
    let from = other.client.seen.len();
    let load = json!({"cwd": ws, "mcpServers": []});
    other.ok("session/load", load);
    other.prompt("Are you a copy?");
    assert!(
        other.said(from).ends_with("in the copy"),
        "{}",
        other.said(from)
    );
    assert!(!last_request().contains("Change the word"));

    // 10: a look at what going back would do, the restore, and the way forward again
    let back = json!({"checkpoint_id": point, "restore": "files"});
    let plan = session.ok("_ish/session/checkpoints/preview", back.clone());
    let action = plan["files"].as_array().unwrap().iter();
    let mut action = action.filter(|f| f["path"].as_str().unwrap().ends_with("a.txt"));
    assert_eq!(action.next().unwrap()["action"], "restore", "{plan}");
    let from = session.client.seen.len();
    let done = session.ok("_ish/session/checkpoints/restore", back);
    assert_eq!(
        std::fs::read_to_string(ws.join("a.txt")).unwrap(),
        "one\n",
        "{done}"
    );
    session.client.event("checkpoint_restored", from, |_| true);
    let forward = json!({"checkpoint_id": done["undo_checkpoint_id"], "restore": "files"});
    session.ok("_ish/session/checkpoints/restore", forward);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "two\n");

    // the client leaves, and the server with it
    session.ok("session/close", json!({}));
    client.leave();
    assert_eq!(asked_of_model(), 17, "every reply was used once");
}

/// An MCP server over HTTP with one tool, `ping`. Returns its URL and how often the tool was called.
fn mcp_over_http() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let counted = counted.clone();
            std::thread::spawn(move || {
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut length) = (String::new(), 0);
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                let (status, body) = match request.get("id") {
                    None => ("202 Accepted", String::new()),
                    Some(id) => {
                        let result = match request["method"].as_str().unwrap_or_default() {
                            "initialize" => json!({
                                "protocolVersion": request["params"]["protocolVersion"],
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "stub", "version": "1"},
                            }),
                            "tools/list" => json!({"tools": [{
                                "name": "ping", "description": "Answer pong.",
                                "inputSchema": {"type": "object", "properties": {}},
                            }]}),
                            "tools/call" => {
                                counted.fetch_add(1, Ordering::SeqCst);
                                json!({"content": [{"type": "text", "text": "pong"}]})
                            }
                            _ => json!({}),
                        };
                        let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        ("200 OK", answer.to_string())
                    }
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (url, calls)
}

#[test]
fn a_client_cancels_turns_and_calls_an_mcp_server_of_its_settings_file() {
    let dir = Scratch::new("acp-cancel");
    let ws = dir.path("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let (url, pinged) = mcp_over_http();
    put(
        &dir.path("config").join("settings.json"),
        &json!({"default_mode": "ask", "mcp_servers": [{"name": "web", "url": url}]}).to_string(),
    );
    let stub = Stub::start(vec![
        bash("touch made"),
        Reply::Hang,
        says("went on"),
        Reply::Tool {
            name: "mcp__web__ping".into(),
            args: json!({}),
        },
        says("got the pong"),
    ]);
    let mut client = Client::start(&dir, &stub);
    let new = client.ok("session/new", json!({"cwd": ws, "mcpServers": []}));
    let id = new["sessionId"].as_str().unwrap().to_string();
    let mut session = Session {
        client: &mut client,
        id,
    };
    let cancel = |session: &mut Session, turn: i64, asked: Option<Value>| {
        let params = session.of(json!({}));
        session
            .client
            .send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}));
        if let Some(request) = asked {
            let outcome = json!({"outcome": {"outcome": "cancelled"}});
            session.client.answer(&request, outcome);
        }
        let result = session.client.result(turn);
        assert_eq!(result["stopReason"], "cancelled", "{result}");
    };

    // a turn cancelled while it waits for a permission runs nothing
    let turn = session.start("Make a file");
    let request = session.client.asked("session/request_permission", 0);
    cancel(&mut session, turn, Some(request));
    assert!(!ws.join("made").exists());

    // a turn cancelled while the model answers holds the messages that wait
    let turn = session.start("Never answered");
    wait_until("the model is asked", || stub.requests().len() == 2);
    let message = json!({"parts": parts("go on"), "message_id": "later"});
    session.ok("_ish/session/queue/add", message);
    cancel(&mut session, turn, None);
    let held = session.ok("_ish/session/queue/list", json!({}));
    assert_eq!(
        (&held["held"], &held["reason"]),
        (&json!(true), &json!("cancelled")),
        "{held}"
    );
    assert_eq!(ids(&held["messages"]), ["later"]);
    let from = session.client.seen.len();
    session.ok("_ish/session/queue/resume", json!({}));
    session.client.event("turn_end", from, |e| {
        e["payload"]["stop_reason"] == "end_turn"
    });
    assert!(session.said(from).contains("went on"));

    // the server of the user's settings file is the session's, and its tool is called
    session.ok("session/set_mode", json!({"modeId": "auto"}));
    session.prompt("Ping");
    assert_eq!(pinged.load(Ordering::SeqCst), 1);
    assert!(stub.requests()[4].body.to_string().contains("pong"));
    client.leave();
}

/// A client with its own files and terminal: ish edits and runs through them, not on this disk,
/// and asks before it does.
#[test]
fn a_client_with_files_and_a_terminal_is_used_instead_of_the_local_disk() {
    let dir = Scratch::new("acp-client-tools");
    let ws = dir.path("ws");
    put(&ws.join("a.txt"), "on disk\n");
    put(
        &dir.path("config").join("settings.json"),
        &json!({"default_mode": "ask"}).to_string(),
    );
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "edit".into(),
            args: json!({"path": "a.txt", "edits": [{"old_string": "one", "new_string": "two"}]}),
        },
        bash("touch ran"),
        bash("touch refused"),
        says("done"),
    ]);
    // a command the sandbox confines stays here: only one that nothing confines is the client's
    let mut command = serve(&dir, &stub, Some("stub-model"));
    command.args(["--sandbox", "off"]);
    let capabilities = json!({
        "fs": {"readTextFile": true, "writeTextFile": true},
        "terminal": true,
    });
    let mut client = Client::offering(command, capabilities);
    let new = client.ok("session/new", json!({"cwd": ws, "mcpServers": []}));
    let id = new["sessionId"].as_str().unwrap().to_string();
    let prompt = client.start_request(
        "session/prompt",
        json!({"sessionId": id, "prompt": parts("go")}),
    );

    // the editor's buffer, which is not what the disk holds
    let mut buffer = "one in the editor\n".to_string();
    let mut asked = Vec::new();
    let mut commands = Vec::new();
    let mut at = 0;
    let result = loop {
        let from = at;
        let message = client.wait("a request or the answer", from, |m| {
            m.get("id").is_some() && (m.get("method").is_some() || m["id"] == json!(prompt))
        });
        at = from
            + client.seen[from..]
                .iter()
                .position(|m| *m == message)
                .unwrap()
            + 1;
        let params = &message["params"];
        let answer = match message["method"].as_str() {
            None if message["id"] == json!(prompt) => break message["result"].clone(),
            None => continue,
            Some("session/request_permission") => {
                let call = params["toolCall"].to_string();
                let option = if call.contains("touch refused") {
                    "reject_once"
                } else {
                    "allow_once"
                };
                asked.push(option);
                client.choose(&message, option);
                continue;
            }
            Some("fs/read_text_file") => json!({"content": buffer}),
            Some("fs/write_text_file") => {
                buffer = params["content"].as_str().unwrap().to_string();
                json!({})
            }
            Some("terminal/create") => {
                commands.push(params["args"].to_string());
                json!({"terminalId": "t1"})
            }
            Some("terminal/wait_for_exit") => json!({"exitCode": 0}),
            Some("terminal/output") => json!({
                "output": "from the client's terminal\n",
                "truncated": false,
                "exitStatus": {"exitCode": 0},
            }),
            Some("terminal/release" | "terminal/kill") => json!({}),
            Some(other) => panic!("not offered: {other}"),
        };
        client.answer(&message, answer);
    };
    assert_eq!(result["stopReason"], "end_turn", "{result}");
    assert_eq!(asked, ["allow_once", "allow_once", "reject_once"]);
    assert_eq!(buffer, "two in the editor\n");
    assert_eq!(
        std::fs::read_to_string(ws.join("a.txt")).unwrap(),
        "on disk\n"
    );
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(commands[0].contains("touch ran"), "{commands:?}");
    assert!(!ws.join("ran").exists() && !ws.join("refused").exists());
    let told = stub.requests()[2].body.to_string();
    assert!(told.contains("from the client's terminal"), "{told}");
    client.leave();
}

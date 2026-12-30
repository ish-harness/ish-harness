//! Sign-in and model choice of `ish code`, driving the built `ish` binary: `serve-acp` over its
//! stdin and stdout with a scripted client and the stub model, and `login`, `status` and `logout`.
//! Every message of both directions is checked against the vendored ACP schema. Keys go to the
//! file store (`ISH_CREDENTIAL_STORE=file`), never to the system's.

mod support;

use ish_data_plane::acp::schema::{Direction, Validator};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use support::*;

const KEY: &str = "stored-test-key-3f9c1a7e5b2d";

/// `ish code <command>` with the flags every invocation of one test shares. No key variable.
fn ish_code(dir: &Scratch, stub: &Stub, command: &str) -> Command {
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let mut cmd = ish(&dir.path("home"));
    cmd.env_remove("STUB_KEY")
        .env("ISH_CREDENTIAL_STORE", "file")
        .args(["code", command, "--workspace"])
        .arg(dir.path("ws"))
        .arg("--config-dir")
        .arg(dir.path("config"))
        .arg("--db")
        .arg(dir.path("sessions.db"))
        .args(["--model", "stub-model", "--base-url", &stub.base_url])
        .args(["--api-key-env", "STUB_KEY"]);
    cmd
}

fn fed(mut cmd: Command, input: &str) -> Output {
    let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let (ended, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || ended.send(child.wait_with_output()));
    let output = output.recv_timeout(Duration::from_secs(60));
    output.expect("the command ends").unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

struct Server {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    validator: Validator,
    next_id: i64,
    /// Every line of stdout.
    seen: Vec<Value>,
}

impl Server {
    fn start(mut cmd: Command) -> Server {
        let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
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
        Server {
            child,
            stdin,
            lines,
            validator: Validator::new(),
            next_id: 1,
            seen: Vec::new(),
        }
    }

    fn send(&mut self, value: Value) {
        self.validator
            .validate(Direction::ClientToAgent, &value)
            .unwrap_or_else(|e| panic!("{e}: {value}"));
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    }

    fn read(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("the server answers in time");
        let value: Value = serde_json::from_str(&line).unwrap();
        self.validator
            .validate(Direction::AgentToClient, &value)
            .unwrap_or_else(|e| panic!("{e}: {value}"));
        self.seen.push(value.clone());
        value
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.read();
            if message["method"] == "session/request_permission" {
                self.send(json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}}));
            } else if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.request(method, params);
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    fn initialize(&mut self, terminal: bool) -> Value {
        self.ok(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"auth": {"terminal": terminal}}}),
        )
    }

    fn new_session(&mut self, dir: &Scratch) -> Value {
        self.ok(
            "session/new",
            json!({"cwd": dir.path("ws"), "mcpServers": []}),
        )
    }

    fn prompt(&mut self, session: &Value, words: &str) -> Value {
        self.ok(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": words}]}),
        )
    }

    /// The `auth/status_update` states sent so far.
    fn updates(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter(|m| m["method"] == "auth/status_update")
            .map(|m| m["params"]["state"].as_str().unwrap().to_string())
            .collect()
    }

    /// Closes stdin, waits for the exit, and returns everything written to stdout and stderr.
    fn finish(mut self) -> String {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while self.child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "the server stays");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out = String::new();
        std::io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut out).unwrap();
        for message in &self.seen {
            out.push_str(&message.to_string());
        }
        out
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn option<'a>(result: &'a Value, id: &str) -> &'a Value {
    result["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == id)
        .unwrap_or_else(|| panic!("no option {id}: {result}"))
}

fn values(option: &Value) -> Vec<&str> {
    option["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect()
}

fn files(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            files(&entry.path(), found);
        } else {
            found.push(entry.path());
        }
    }
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn a_login_made_while_serving_signs_the_server_in_and_logout_signs_it_out() {
    let dir = Scratch::new("signin");
    let stub = Stub::start(vec![
        // the shell's environment, to look for the key in it
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "env"}),
        },
        Reply::Text("done".into()),
        // the headless run below
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "env"}),
        },
        Reply::Text("done".into()),
    ]);
    let mut command = ish_code(&dir, &stub, "serve-acp");
    // a variable that holds the stored key under another name: its value must not reach a child
    command
        .env("A_COPY", KEY)
        .arg("--isolated=force")
        .arg("--log-dir")
        .arg(dir.path("logs"));
    let mut server = Server::start(command);

    let init = server.initialize(true);
    assert_eq!(
        init["agentCapabilities"]["auth"],
        json!({"status": {}, "logout": {}})
    );
    let terminal = &init["authMethods"][0];
    assert_eq!(terminal["type"], "terminal");
    assert_eq!(terminal["args"], json!(["--login"]));
    let variable = init["authMethods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "env_var:STUB_KEY")
        .unwrap();
    assert_eq!(variable.get("type"), None);
    assert_eq!(
        server.ok("auth/status", json!({}))["state"],
        "unauthenticated"
    );
    // a session opens without a key; its turn does not
    let session = server.new_session(&dir)["sessionId"].clone();
    let refused = server.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
    );
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    assert!(
        refused["error"].to_string().contains("ish code login"),
        "{refused}"
    );

    // what the client runs for the terminal method: the server's own command line, then `args`
    let mut login = ish_code(&dir, &stub, "serve-acp");
    login.arg("--isolated=force").args(
        terminal["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap()),
    );
    let login = fed(login, &format!("\n{KEY}\n"));
    assert!(login.status.success(), "{}", text(&login));
    assert!(
        text(&login).contains("only you can read"),
        "{}",
        text(&login)
    );
    assert!(!text(&login).contains(KEY), "{}", text(&login));
    let stored = dir.path("config").join("credentials.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&stored).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // no restart: the same server now finds the key
    server.ok("authenticate", json!({"methodId": terminal["id"]}));
    let status = server.ok("auth/status", json!({}));
    assert_eq!(status["state"], "authenticated", "{status}");
    assert_eq!(status["accounts"][0]["active"], true);
    assert_eq!(server.updates(), ["authenticated"]);
    assert_eq!(server.prompt(&session, "go")["stopReason"], "end_turn");
    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                    && value == &format!("Bearer {KEY}")),
            "the stored key is sent to the provider"
        );
        assert!(!request.body.to_string().contains(KEY), "{}", request.body);
    }
    let shell = requests[1].body.to_string();
    assert!(shell.contains("HOME="), "the shell ran: {shell}");
    assert!(!shell.contains("A_COPY"), "{shell}");

    // a headless run with the stored key, which writes a trajectory
    let mut run = ish_code(&dir, &stub, "run");
    run.env("A_COPY", KEY)
        .arg("--isolated=force")
        .arg("--trajectory")
        .arg(dir.path("trajectory.json"))
        .arg("--log-dir")
        .arg(dir.path("run-logs"))
        .args(["--output-format", "json", "go"]);
    let run = run.output().unwrap();
    assert!(run.status.success(), "{}", text(&run));
    assert!(!text(&run).contains(KEY), "{}", text(&run));
    assert_eq!(stub.requests().len(), 4);
    assert!(!stub.requests()[3].body.to_string().contains(KEY));

    server.ok("logout", json!({}));
    assert!(!stored.exists());
    assert_eq!(
        server.ok("auth/status", json!({}))["state"],
        "unauthenticated"
    );
    assert_eq!(server.updates(), ["authenticated", "unauthenticated"]);
    let refused = server.request("authenticate", json!({"methodId": "env_var:STUB_KEY"}));
    assert_eq!(refused["error"]["code"], -32000, "{refused}");

    let output = server.finish();
    assert!(!output.contains(KEY), "{output}");
    let mut found = Vec::new();
    files(&dir.0, &mut found);
    assert!(
        found.iter().any(|f| f.ends_with("sessions.db")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|f| f.ends_with("trajectory.json")),
        "{found:?}"
    );
    for file in found {
        assert!(
            !holds(&std::fs::read(&file).unwrap(), KEY),
            "the key is in {}",
            file.display()
        );
    }
}

#[test]
fn a_client_without_terminal_sign_in_is_not_offered_it() {
    let dir = Scratch::new("signin-none");
    let stub = Stub::start(vec![]);
    let mut server = Server::start(ish_code(&dir, &stub, "serve-acp"));
    let init = server.initialize(false);
    let methods = init["authMethods"].as_array().unwrap();
    assert!(methods.iter().all(|m| m.get("type").is_none()), "{init}");
    assert!(
        methods.iter().any(|m| m["id"] == "env_var:STUB_KEY"),
        "{init}"
    );
    // status and logout do not depend on the client running a terminal
    server.ok("logout", json!({}));
    server.finish();
}

#[test]
fn status_and_logout_say_where_the_key_is_and_a_variable_wins() {
    let dir = Scratch::new("signin-cli");
    let stub = Stub::start(vec![]);
    let run = |command: &str| ish_code(&dir, &stub, command).output().unwrap();

    let before = run("status");
    assert!(text(&before).contains("API key: none"), "{}", text(&before));
    let login = fed(ish_code(&dir, &stub, "login"), &format!("\n{KEY}\n"));
    assert!(login.status.success(), "{}", text(&login));
    let stored = text(&run("status"));
    assert!(stored.contains("credentials.json"), "{stored}");
    assert!(!stored.contains(KEY), "{stored}");

    let both = ish_code(&dir, &stub, "status")
        .env("STUB_KEY", "from-the-variable-000000")
        .output()
        .unwrap();
    let both = text(&both);
    assert!(both.contains("API key: the variable STUB_KEY"), "{both}");
    assert!(both.contains("Not used: a key stored"), "{both}");
    assert!(!both.contains("from-the-variable"), "{both}");

    let out = run("logout");
    assert!(text(&out).contains("Removed the key"), "{}", text(&out));
    assert!(!dir.path("config").join("credentials.json").exists());
    assert!(text(&run("logout")).contains("No key"));

    // a key pasted where the provider is asked for is not repeated
    let pasted = fed(ish_code(&dir, &stub, "login"), &format!("{KEY}\n"));
    assert!(!pasted.status.success());
    assert!(!text(&pasted).contains(KEY), "{}", text(&pasted));
}

/// `status` lists what the key file holds, for whatever provider and address, and `settings` says
/// where a run's key comes from; neither shows a key.
#[test]
fn status_lists_every_stored_key_and_settings_names_the_source() {
    let dir = Scratch::new("signin-list");
    let stub = Stub::start(vec![]);
    for input in [format!("\n{KEY}\n"), format!("anthropic\n{KEY}\n")] {
        let login = fed(ish_code(&dir, &stub, "login"), &input);
        assert!(login.status.success(), "{}", text(&login));
    }
    let status = text(&ish_code(&dir, &stub, "status").output().unwrap());
    let stub_address = stub.base_url.trim_end_matches("/v1");
    for account in [
        format!("openai at {stub_address}"),
        "anthropic at https://api.anthropic.com".to_string(),
    ] {
        assert!(status.contains(&format!("\n  {account}")), "{status}");
    }
    assert!(!status.contains(KEY), "{status}");

    let record = |key: Option<&str>| {
        let mut command = ish_code(&dir, &stub, "settings");
        command.args(["--format", "json", "--models", "second,third"]);
        if let Some(key) = key {
            command.env("STUB_KEY", key);
        }
        let output = command.output().unwrap();
        assert!(!text(&output).contains(KEY), "{}", text(&output));
        let record: Value = serde_json::from_slice(&output.stdout).unwrap();
        move |name: &str| {
            let list = record["settings"].as_array().unwrap();
            let entry = list.iter().find(|entry| entry["name"] == name).unwrap();
            assert!(entry["source"].is_string(), "{entry}");
            entry["value"].clone()
        }
    };
    let stored = record(None);
    assert_eq!(stored("models"), json!(["second", "third"]));
    assert_eq!(stored("key_source")["kind"], "file");
    assert_eq!(
        record(Some(KEY))("key_source"),
        json!({"kind": "variable", "name": "STUB_KEY"})
    );
}

#[cfg(unix)]
#[test]
fn a_key_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new("signin-mode");
    let stub = Stub::start(vec![]);
    let login = fed(ish_code(&dir, &stub, "login"), &format!("\n{KEY}\n"));
    assert!(login.status.success(), "{}", text(&login));
    let stored = dir.path("config").join("credentials.json");
    std::fs::set_permissions(&stored, std::fs::Permissions::from_mode(0o644)).unwrap();

    let status = text(&ish_code(&dir, &stub, "status").output().unwrap());
    assert!(status.contains("chmod 600"), "{status}");
    assert!(!status.contains(KEY), "{status}");
    let mut server = Server::start(ish_code(&dir, &stub, "serve-acp"));
    server.initialize(false);
    assert_eq!(
        server.ok("auth/status", json!({}))["state"],
        "unauthenticated"
    );
    let session = server.new_session(&dir)["sessionId"].clone();
    let refused = server.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
    );
    assert!(
        refused["error"].to_string().contains("chmod 600"),
        "{refused}"
    );
    assert!(!server.finish().contains(KEY));
    assert!(stub.requests().is_empty());
}

#[test]
fn a_session_takes_another_model_from_the_next_turn_and_keeps_it_on_load() {
    let dir = Scratch::new("model-choice");
    let stub = Stub::start(vec![
        Reply::Text("one".into()),
        Reply::Text("two".into()),
        Reply::Text("three".into()),
        Reply::Text("four".into()),
    ]);
    let serve = |models: &[&str]| {
        let mut command = ish_code(&dir, &stub, "serve-acp");
        command.env("STUB_KEY", "stub-secret").args(models);
        command
    };
    let mut server = Server::start(serve(&["--models", "second", "--models", "third,second"]));
    server.initialize(false);
    let first = server.new_session(&dir);
    let other = server.new_session(&dir)["sessionId"].clone();
    let model = option(&first, "model");
    assert_eq!(model["category"], "model");
    assert_eq!(model["currentValue"], "stub-model");
    assert_eq!(values(model), ["stub-model", "second", "third"]);
    assert_eq!(option(&first, "effort")["category"], "thought_level");
    let session = first["sessionId"].clone();
    server.prompt(&session, "a");

    let set = server.ok(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "model", "value": "second"}),
    );
    assert_eq!(option(&set, "model")["currentValue"], "second");
    let unknown = server.request(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "model", "value": "not-listed"}),
    );
    assert!(unknown.get("error").is_some(), "{unknown}");
    server.prompt(&session, "b");
    // the other session keeps its own model
    server.prompt(&other, "c");
    server.finish();

    // after a restart the session has its model again
    let mut server = Server::start(serve(&["--models", "second,third"]));
    server.initialize(false);
    let loaded = server.ok(
        "session/load",
        json!({"sessionId": session, "cwd": dir.path("ws"), "mcpServers": []}),
    );
    let model = option(&loaded, "model");
    assert_eq!(model["currentValue"], "second");
    server.prompt(&session, "d");
    server.finish();

    // a model the settings no longer name is not used
    let mut server = Server::start(serve(&[]));
    server.initialize(false);
    let loaded = server.ok(
        "session/load",
        json!({"sessionId": session, "cwd": dir.path("ws"), "mcpServers": []}),
    );
    assert_eq!(option(&loaded, "model")["currentValue"], "stub-model");
    assert_eq!(values(option(&loaded, "model")), ["stub-model"]);
    // and the client is told, as of any other change
    let told = server
        .seen
        .iter()
        .rfind(|m| {
            m["method"] == "_ish/session_event" && m["params"]["event"]["kind"] == "config_changed"
        })
        .expect("a config_changed event");
    assert_eq!(told["params"]["event"]["payload"]["key"], "model", "{told}");
    assert_eq!(
        told["params"]["event"]["payload"]["value"], "stub-model",
        "{told}"
    );
    server.finish();

    let asked: Vec<Value> = stub
        .requests()
        .iter()
        .map(|r| r.body["model"].clone())
        .collect();
    assert_eq!(asked, ["stub-model", "second", "stub-model", "second"]);
    // the history went along
    assert!(stub.requests()[1].body.to_string().contains("one"));
}

#[test]
fn a_stored_key_is_sent_to_the_address_it_was_stored_for_only() {
    let dir = Scratch::new("signin-address");
    let stub = Stub::start(vec![]);
    let elsewhere = Stub::start(vec![]);
    let login = fed(ish_code(&dir, &stub, "login"), &format!("\n{KEY}\n"));
    assert!(login.status.success(), "{}", text(&login));
    for (server, signed_in) in [(&stub, true), (&elsewhere, false)] {
        // no `--api-key-env`: such an endpoint is called without a key
        let mut run = ish(&dir.path("home"));
        run.env_remove("STUB_KEY")
            .args(["code", "run", "go", "--model", "stub-model"])
            .args(["--base-url", &server.base_url, "--config-dir"])
            .arg(dir.path("config"))
            .arg("--workspace")
            .arg(dir.path("ws"));
        let run = run.output().unwrap();
        assert!(run.status.success(), "{}", text(&run));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let sent = requests[0].headers.iter().any(|(_, v)| v.contains(KEY));
        assert_eq!(sent, signed_in, "{:?}", requests[0].headers);
    }
    // the variables of the provider say the same for a provider's own endpoint
    let other = ish_code(&dir, &elsewhere, "status").output().unwrap();
    assert!(text(&other).contains("API key: none"), "{}", text(&other));
}

#[test]
fn a_login_that_gives_no_key_stores_nothing() {
    let dir = Scratch::new("signin-end");
    let stub = Stub::start(vec![]);
    // the input ends before the provider, before the key; an empty key
    for input in ["", "\n", "\n\n", "\n   \n"] {
        for (command, args) in [("login", &[][..]), ("serve-acp", &["--login"][..])] {
            let mut login = ish_code(&dir, &stub, command);
            login.args(args);
            let output = fed(login, input);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{input:?}: {}",
                text(&output)
            );
            assert!(
                text(&output).contains("nothing was stored"),
                "{}",
                text(&output)
            );
        }
    }
    assert!(!dir.path("config").join("credentials.json").exists());
}

#[test]
fn two_servers_share_one_login() {
    let dir = Scratch::new("signin-two");
    let stub = Stub::start(vec![Reply::Text("one".into()), Reply::Text("two".into())]);
    let mut servers = [
        Server::start(ish_code(&dir, &stub, "serve-acp")),
        Server::start(ish_code(&dir, &stub, "serve-acp")),
    ];
    for server in &mut servers {
        server.initialize(true);
        let status = server.ok("auth/status", json!({}));
        assert_eq!(status["state"], "unauthenticated");
    }
    let login = fed(ish_code(&dir, &stub, "login"), &format!("\n{KEY}\n"));
    assert!(login.status.success(), "{}", text(&login));
    let sessions: Vec<Value> = servers
        .iter_mut()
        .map(|server| {
            let session = server.new_session(&dir)["sessionId"].clone();
            assert_eq!(server.prompt(&session, "go")["stopReason"], "end_turn");
            session
        })
        .collect();
    // signing out in one signs the other out
    servers[0].ok("logout", json!({}));
    let refused = servers[1].request(
        "session/prompt",
        json!({"sessionId": sessions[1], "prompt": [{"type": "text", "text": "go"}]}),
    );
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    let status = servers[1].ok("auth/status", json!({}));
    assert_eq!(status["state"], "unauthenticated");
    // a second logout finds nothing to remove, which is no error
    servers[1].ok("logout", json!({}));
    for server in servers {
        assert!(!server.finish().contains(KEY));
    }
}

#[test]
fn a_logout_lets_the_running_turn_end_and_stops_the_next() {
    let dir = Scratch::new("signin-running");
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command":
                // (the loop gives up by itself, so that a failed test leaves nothing running)
                "echo > started; n=0; while [ ! -e go-on ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done; echo went-on"}),
        },
        Reply::Text("finished".into()),
    ]);
    let login = fed(ish_code(&dir, &stub, "login"), &format!("\n{KEY}\n"));
    assert!(login.status.success(), "{}", text(&login));
    let mut command = ish_code(&dir, &stub, "serve-acp");
    command.arg("--isolated=force");
    let mut server = Server::start(command);
    server.initialize(false);
    let session = server.new_session(&dir)["sessionId"].clone();
    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    let turn = 1000;
    server.send(
        json!({"jsonrpc": "2.0", "id": turn, "method": "session/prompt",
                       "params": prompt}),
    );
    wait_until("the turn's command runs", || {
        dir.path("ws").join("started").exists()
    });
    server.ok("logout", json!({}));
    std::fs::write(dir.path("ws").join("go-on"), "").unwrap();
    let ended = loop {
        let message = server.read();
        if message["id"] == turn {
            break message;
        }
    };
    assert_eq!(ended["result"]["stopReason"], "end_turn", "{ended}");
    assert_eq!(stub.requests().len(), 2);
    let refused = server.request("session/prompt", prompt);
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    assert_eq!(stub.requests().len(), 2);
    server.finish();
}

/// A login at a pseudo-terminal: what was typed, and everything the terminal showed.
#[cfg(unix)]
fn typed_login(
    mut command: Command,
    steps: &[(&str, &str)],
    closes: bool,
) -> (std::process::ExitStatus, String) {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: openpty fills in both descriptors, which are owned from here on.
    let (mut terminal, side) = unsafe {
        let none = std::ptr::null_mut();
        assert_eq!(
            libc::openpty(&mut ours, &mut theirs, none, none.cast(), none.cast()),
            0
        );
        libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC);
        (
            std::fs::File::from_raw_fd(ours),
            std::fs::File::from_raw_fd(theirs),
        )
    };
    command
        .stdin(side.try_clone().unwrap())
        .stdout(side.try_clone().unwrap())
        .stderr(side);
    // SAFETY: both calls are async-signal-safe; they give the child the terminal as its own.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    // its copies of the terminal: the read below ends when the child's are closed
    drop(command);
    let mut shown = String::new();
    let mut read = |shown: &mut String| {
        let mut bytes = [0; 1024];
        match terminal.read(&mut bytes) {
            Ok(n) if n > 0 => shown.push_str(&String::from_utf8_lossy(&bytes[..n])),
            // Linux reports the closed terminal as an error
            _ => return false,
        }
        true
    };
    let mut keyboard = unsafe { std::fs::File::from_raw_fd(libc::dup(ours)) };
    for (question, answer) in steps {
        while !shown.contains(question) {
            assert!(read(&mut shown), "no {question:?} in {shown:?}");
        }
        // the question is there before the echo is off: wait for the terminal, not for a time
        if question.contains("not shown") {
            wait_until("the terminal stops echoing", || unsafe {
                let mut state = std::mem::zeroed::<libc::termios>();
                libc::tcgetattr(ours, &mut state) == 0 && state.c_lflag & libc::ECHO == 0
            });
        }
        keyboard.write_all(answer.as_bytes()).unwrap();
    }
    if closes {
        drop((keyboard, terminal));
    } else {
        while read(&mut shown) {}
    }
    wait_until("the login ends", || child.try_wait().unwrap().is_some());
    (child.wait().unwrap(), shown)
}

#[cfg(unix)]
#[test]
fn a_key_typed_at_a_terminal_is_not_shown() {
    let dir = Scratch::new("signin-tty");
    let stub = Stub::start(vec![]);
    let stored = dir.path("config").join("credentials.json");
    let login = || {
        let mut command = ish_code(&dir, &stub, "serve-acp");
        command.arg("--login");
        command
    };
    // Ctrl-D and Ctrl-C at the key end the login; a half typed key is not stored
    let (ended, shown) = typed_login(login(), &[("[openai]", "\r"), ("not shown", "\x04")], false);
    assert_eq!(ended.code(), Some(1), "{shown}");
    assert!(shown.contains("nothing was stored"), "{shown}");
    let half = "half-typed-key\x03";
    let (ended, shown) = typed_login(login(), &[("[openai]", "\r"), ("not shown", half)], false);
    assert!(!ended.success(), "{shown}");
    assert!(!shown.contains("half-typed"), "{shown}");
    assert!(!stored.exists());

    let key = format!("{KEY}\r");
    let (ended, shown) = typed_login(
        login(),
        &[("[openai]", "openai\r"), ("not shown", &key)],
        false,
    );
    assert!(ended.success(), "{shown}");
    assert!(shown.contains("Stored the key"), "{shown}");
    assert!(!shown.contains(KEY), "{shown}");
    // a control: what is typed at the first question is echoed
    assert!(shown.contains("[openai]: openai"), "{shown}");
    assert!(holds(&std::fs::read(&stored).unwrap(), KEY));
}

/// The window is closed at either question, or with half a key typed.
#[cfg(unix)]
#[test]
fn a_terminal_that_closes_during_the_login_ends_it_and_stores_nothing() {
    let dir = Scratch::new("signin-hangup");
    let stub = Stub::start(vec![]);
    let provider = ("[openai]", "openai\r");
    for steps in [
        &[("[openai]", "")][..],
        &[provider, ("not shown", "")],
        &[provider, ("not shown", "half-typed-key")],
    ] {
        let (ended, shown) = typed_login(ish_code(&dir, &stub, "login"), steps, true);
        assert!(!ended.success(), "{shown}");
        assert!(!shown.contains("half-typed"), "{shown}");
        assert!(!dir.path("config").join("credentials.json").exists());
    }
}

/// Standard output belongs to the protocol: a server that cannot start says why on standard error only. A missing key is
/// told to the session instead (see the sign-in tests).
#[test]
fn a_server_with_a_setting_that_is_not_valid_ends_with_the_reason() {
    let dir = Scratch::new("acp-not-valid");
    // (Chat Completions and Responses take any effort, so the effort cases name a provider that does not.)
    let anthropic: &[&str] = &["--provider-api", "anthropic"];
    for (given, flag, variable) in [
        (anthropic, Some("--effort"), None),
        (anthropic, None, Some("ISH_EFFORT")),
        (&[], Some("--provider-api"), None),
        (&[], None, Some("ISH_SANDBOX")),
    ] {
        let mut cmd = ish(&dir.path("home"));
        cmd.args(["code", "serve-acp"]).args(given);
        if let Some(flag) = flag {
            cmd.args([flag, "no-such-value"]);
        }
        if let Some(variable) = variable {
            cmd.env(variable, "no-such-value");
        }
        let output = fed(cmd, "");
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!output.status.success(), "{flag:?} {variable:?}: {said}");
        assert!(
            said.contains("no-such-value"),
            "{flag:?} {variable:?}: {said}"
        );
        assert!(output.stdout.is_empty(), "{flag:?} {variable:?}");
    }
}

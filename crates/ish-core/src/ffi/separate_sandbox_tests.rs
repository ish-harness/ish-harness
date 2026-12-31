//! A sandbox of the application's own functions: they stand for a place whose `/workspace` and `/tmp/.ish` lie in a
//! folder of the test, so a command or a file that went past them would be found outside that folder.

use super::host_ops::HostCall;
use super::sessions_tests::Model;
use super::sse_fixtures::{chat_reply, chat_tool_call_reply};
use super::{global_registry, ish_invoke_json};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The application: one folder for each session, and a log of the calls.
#[derive(Default)]
struct App {
    root: PathBuf,
    calls: Mutex<Vec<(String, Value)>>,
    /// What to answer instead, by function.
    instead: Mutex<Vec<(&'static str, Result<Value, String>)>>,
    closed: AtomicBool,
}

/// A folder of this machine that has a twin of the same name in the application's sandbox.
fn twin() -> String {
    let folder = std::env::temp_dir().join(format!("ish-twin-{}", std::process::id()));
    folder.to_string_lossy().into_owned()
}

impl App {
    fn new(root: &std::path::Path) -> Arc<Self> {
        Arc::new(App {
            root: root.canonicalize().unwrap(),
            ..App::default()
        })
    }

    fn folder(&self, request: &Value) -> String {
        let session = request["session_id"].as_str().unwrap_or("none");
        let folder = self.root.join(session);
        std::fs::create_dir_all(folder.join("workspace")).unwrap();
        std::fs::create_dir_all(folder.join("tmp/.ish")).unwrap();
        folder.to_string_lossy().into_owned()
    }

    fn outside(folder: &str, text: &str) -> String {
        text.replace(&twin(), &format!("{folder}/twin"))
            .replace("/workspace", "\u{1}")
            .replace("/tmp/.ish", "\u{2}")
            .replace('\u{1}', &format!("{folder}/workspace"))
            .replace('\u{2}', &format!("{folder}/tmp/.ish"))
    }

    fn asked(&self, name: &str) -> Vec<Value> {
        let calls = self.calls.lock().unwrap();
        let asked = calls.iter().filter(|(function, _)| function == name);
        asked.map(|(_, request)| request.clone()).collect()
    }

    fn answer(&self, name: &'static str, answer: Result<Value, String>) {
        let mut instead = self.instead.lock().unwrap();
        instead.retain(|(function, _)| *function != name);
        instead.push((name, answer));
    }

    /// Opens a backend of these functions and a sandbox with it.
    fn sandbox(self: &Arc<Self>, scope: &str) -> (String, String) {
        let app = self.clone();
        let opened = super::host_sandbox::open(
            global_registry(),
            &json!({"functions": ["execute", "upload_files", "download_files", "close"], "scope": scope}),
            Arc::new(Functions(self.clone())),
            Box::new(move || app.closed.store(true, Ordering::SeqCst)),
        )
        .unwrap();
        let backend = opened["handle"].as_str().unwrap().to_string();
        let made = data("sandbox.create", json!({"backend_handle": backend}));
        assert_eq!(made["root_dir"], Value::Null);
        assert_eq!(made["working_dir"], "/workspace");
        (backend, made["handle"].as_str().unwrap().to_string())
    }
}

struct Functions(Arc<App>);

impl HostCall for Functions {
    fn call(&self, name: &str, request: &Value) -> Result<Value, String> {
        let app = &self.0;
        app.calls
            .lock()
            .unwrap()
            .push((name.to_string(), request.clone()));
        let instead = app.instead.lock().unwrap();
        if let Some((_, answer)) = instead.iter().find(|(function, _)| *function == name) {
            return answer
                .clone()
                .map_err(|error| super::host_failure::record("handler", Some(name), error));
        }
        drop(instead);
        let folder = app.folder(request);
        match name {
            "execute" => {
                let text = |member: &str| request[member].as_str().unwrap().to_string();
                let done = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(App::outside(
                        &folder,
                        &format!("{{ {}\n}} 2>&1", text("command")),
                    ))
                    .current_dir("/")
                    .env_clear()
                    .env("PATH", std::env::var_os("PATH").unwrap())
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                let output = String::from_utf8_lossy(&done.stdout).replace(&folder, "");
                Ok(json!({"output": output, "exit_code": done.status.code().unwrap_or(137)}))
            }
            "upload_files" => {
                for file in request["files"].as_array().unwrap() {
                    let path = App::outside(&folder, file["path"].as_str().unwrap());
                    let path = std::path::Path::new(&path);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let bytes = STANDARD.decode(file["content"].as_str().unwrap()).unwrap();
                    std::fs::write(path, bytes).unwrap();
                }
                Ok(Value::Null)
            }
            "download_files" => {
                let paths = request["paths"].as_array().unwrap();
                let read = |path: &Value| match std::fs::read(App::outside(
                    &folder,
                    path.as_str().unwrap(),
                )) {
                    Ok(bytes) => json!({"path": path, "content": STANDARD.encode(bytes)}),
                    Err(_) => json!({"path": path, "error": "file_not_found"}),
                };
                Ok(paths.iter().map(read).collect())
            }
            _ => Ok(Value::Null),
        }
    }
}

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
}

fn data(op: &str, payload: Value) -> Value {
    let answer = call(op, payload);
    assert_eq!(answer["ok"], true, "{op}: {answer}");
    answer["data"].clone()
}

fn close(handles: &[&str]) {
    for handle in handles {
        data("handle.close", json!({"handle": handle}));
    }
}

#[test]
fn the_tools_and_the_applications_calls_work_through_its_functions_alone() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let on = |mut payload: Value| {
        payload["handle"] = json!(sandbox);
        payload
    };
    data(
        "sandbox.write",
        on(json!({"path": "a/b.txt", "content": "one\ntwo\n"})),
    );
    let there = root.path().join("none/workspace/a/b.txt");
    assert_eq!(std::fs::read_to_string(&there).unwrap(), "one\ntwo\n");
    let read = data("sandbox.read", on(json!({"path": "/workspace/a/b.txt"})));
    assert!(read["output"].as_str().unwrap().contains("two"), "{read}");
    let ran = data(
        "sandbox.bash",
        on(json!({"command": "cat a/b.txt; exit 3"})),
    );
    assert!(
        ran["output"].as_str().unwrap().contains("one\ntwo"),
        "{ran}"
    );
    let ran = data("sandbox.execute", on(json!({"command": "pwd; exit 3"})));
    assert_eq!(ran["output"], "/workspace\n[exit_code: 3]");
    let found = data("sandbox.grep", on(json!({"pattern": "tw"})));
    assert!(
        found["output"].as_str().unwrap().contains("b.txt"),
        "{found}"
    );

    let bytes = STANDARD.encode([0u8, 159, 146, 150]);
    let up = data(
        "sandbox.upload_files",
        on(
            json!({"files": [{"path": "/workspace/x.bin", "content": bytes}, {"path": "x.bin", "content": bytes}]}),
        ),
    );
    assert_eq!(up["files"][0], json!({"path": "/workspace/x.bin"}));
    assert_eq!(up["files"][1]["error"], "invalid_path");
    let down = data(
        "sandbox.download_files",
        on(json!({"paths": ["/workspace/none", "/workspace/x.bin"]})),
    );
    assert_eq!(down["files"][0]["error"], "file_not_found");
    assert_eq!(down["files"][1]["content"], json!(bytes));
    // No key, and no other variable, of this process is handed over.
    for request in app.asked("execute") {
        let mut members: Vec<&String> = request.as_object().unwrap().keys().collect();
        members.sort();
        assert_eq!(members, ["command", "session_id", "timeout"], "{request}");
        assert_eq!(request["session_id"], Value::Null);
    }

    // The functions stay until the last sandbox made with them is closed.
    close(&[&backend]);
    assert!(!app.closed.load(Ordering::SeqCst));
    data("sandbox.execute", on(json!({"command": "true"})));
    close(&[&sandbox]);
    assert_eq!(app.asked("close"), [json!({"session_id": null})]);
    for _ in 0..3000 {
        if app.closed.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the functions were not released");
}

#[test]
fn a_wrong_answer_or_a_failed_function_fails_the_call_and_runs_nothing_here() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let on = |mut payload: Value| {
        payload["handle"] = json!(sandbox);
        payload
    };
    let run = || call("sandbox.execute", on(json!({"command": "echo hi"})));
    for (answer, told) in [
        (Ok(json!("hi")), "output must be a string"),
        (Ok(json!({"output": "hi"})), "exit_code must be an integer"),
        (
            Ok(json!({"output": "hi", "exit_code": 0})),
            "did not run the command as expected",
        ),
        (
            Err(json!({"message": "the box is full"}).to_string()),
            "the box is full",
        ),
    ] {
        app.answer("execute", answer);
        let answer = run();
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains(told), "{answer}");
    }
    for (code, other) in [
        ("sandbox_unavailable", false),
        ("sandbox_gone", true),
        ("stream_cancelled", false),
    ] {
        let report = json!({"message": "no box", "code": code}).to_string();
        app.answer("execute", Err(report));
        let answer = run();
        assert_eq!(answer["code"], code, "{answer} {other}");
    }
    app.answer(
        "download_files",
        Ok(json!([{"path": "/workspace/other", "content": ""}])),
    );
    let answer = call(
        "sandbox.download_files",
        on(json!({"paths": ["/workspace/a"]})),
    );
    assert!(
        answer["error"].as_str().unwrap().contains("same order"),
        "{answer}"
    );
    app.answer(
        "upload_files",
        Ok(json!([{"path": "/workspace/a", "error": "permission_denied"}])),
    );
    let files =
        json!([{"path": "/workspace/a", "content": ""}, {"path": "/workspace/b", "content": ""}]);
    let answer = data("sandbox.upload_files", on(json!({"files": files})));
    assert_eq!(answer["files"][0]["error"], "permission_denied");
    assert_eq!(answer["files"][1]["error"], Value::Null);
    // An entry of the answer is a file that failed, also when it does not say why.
    app.answer("upload_files", Ok(json!([{"path": "/workspace/b"}])));
    let answer = data("sandbox.upload_files", on(json!({"files": files})));
    assert_eq!(answer["files"][0]["error"], Value::Null);
    assert_eq!(answer["files"][1]["error"], "failed");
    let answer = call(
        "sandbox.execute",
        on(json!({"command": "true", "session_id": "nobody"})),
    );
    assert_eq!(answer["code"], "session_not_found", "{answer}");
    close(&[&sandbox, &backend]);
    let missing = super::host_sandbox::open(
        global_registry(),
        &json!({"functions": ["execute", "upload_files"]}),
        Arc::new(Functions(app.clone())),
        Box::new(|| ()),
    );
    assert!(missing
        .unwrap_err()
        .contains("needs the function download_files"));
}

/// The model's first reply calls `bash`, the second ends the turn.
fn bash_model(command: &str) -> Model {
    Model::scripted(vec![
        chat_tool_call_reply("bash", &json!({"command": command})),
        chat_reply("done", 3, 2),
    ])
}

#[test]
fn a_cancellation_a_sandbox_function_reports_ends_the_run_with_its_code() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let report = json!({"message": "stopped by the app", "code": "stream_cancelled"});
    app.answer("execute", Err(report.to_string()));
    let model = bash_model("echo hi");
    let tools = data("sandbox.tools", json!({"handle": sandbox}))["tools"].clone();
    let answer = call(
        "agent.run",
        json!({
            "user_prompt": "go",
            "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
            "tools": tools,
        }),
    );
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(answer["code"], "stream_cancelled", "{answer}");
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    close(&[&sandbox, &backend]);
}

#[test]
fn a_session_has_a_sandbox_of_its_own_whose_jobs_it_lists_and_ends() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("session");
    let model = bash_model("echo mine > note.txt; sleep 93 > /dev/null 2>&1 &\necho started");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let persistence = data("persistence.create", json!({"path": db.to_str().unwrap()}));
    let persistence = persistence["handle"].as_str().unwrap().to_string();
    let tools = data("sandbox.tools", json!({"handle": sandbox}))["tools"].clone();
    let agent = json!({
        "name": "apart",
        "instructions": "answer briefly",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
        "persistence_handle": persistence,
        "tools": tools,
    });
    let opened = data("session.start", json!({"agent": agent}));
    let session = opened["handle"].as_str().unwrap().to_string();
    let id = super::sessions::session_of(&session)
        .unwrap()
        .id()
        .to_string();
    let turn = data("session.prompt", json!({"handle": session, "text": "go"}));
    let stream = turn["stream"].as_str().unwrap();
    while !data("agent.stream.advance", super::stream::behind(stream))["event"].is_null() {}

    assert!(root.path().join(&id).join("workspace/note.txt").is_file());
    assert!(!root.path().join("none/workspace/note.txt").exists());
    let note = data(
        "sandbox.download_files",
        json!({"handle": sandbox, "paths": ["/workspace/note.txt"], "session_id": id}),
    );
    assert_eq!(
        note["files"][0]["content"],
        json!(STANDARD.encode("mine\n"))
    );

    let jobs = data("session.jobs", json!({"handle": session}))["jobs"].clone();
    assert_eq!(jobs.as_array().unwrap().len(), 1, "{jobs}");
    assert_eq!(jobs[0]["state"], "running", "{jobs}");
    let job = jobs[0]["job_id"].as_str().unwrap();
    data("session.end_job", json!({"handle": session, "job_id": job}));
    let jobs = data("session.jobs", json!({"handle": session}))["jobs"].clone();
    assert_eq!(jobs, json!([]));
    app.answer("close", Err("it is locked".into()));
    let (_, entry) = super::sessions::session_handle(&json!({"handle": session})).unwrap();
    close(&[&session]);
    assert_eq!(app.asked("close"), [json!({"session_id": id})]);
    let log = entry.host.host().stored_events(&id, 0).unwrap();
    let warnings = log.iter().filter(|event| event.kind == "warning");
    let warnings: Vec<_> = warnings.map(|event| event.payload.to_string()).collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("was not closed: it is locked"),
        "{warnings:?}"
    );
    close(&[&sandbox, &backend, &persistence]);
}

/// The prompt of a session that works in a folder of the sandbox names that folder and has its instruction files, not
/// those of the folder the sandbox starts in.
#[test]
fn the_prompt_of_a_session_is_about_the_folder_it_works_in() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let start = root.path().join("none/workspace");
    std::fs::create_dir_all(start.join("app")).unwrap();
    std::fs::write(start.join("AGENTS.md"), "Rule of the start folder.").unwrap();
    std::fs::write(start.join("app/AGENTS.md"), "Rule of the app.").unwrap();
    let model = Model::scripted(vec![chat_reply("done", 3, 2)]);
    let agent = json!({
        "name": "apart",
        "preset": "coding",
        "sandbox_handle": sandbox,
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
    });
    let options = json!({"cwd": "/workspace/app"});
    let opened = data("session.start", json!({"agent": agent, "options": options}));
    let session = opened["handle"].as_str().unwrap().to_string();
    let turn = data("session.prompt", json!({"handle": session, "text": "go"}));
    let stream = turn["stream"].as_str().unwrap();
    while !data("agent.stream.advance", super::stream::behind(stream))["event"].is_null() {}
    let asked = model.requests.lock().unwrap().clone();
    let prompt = &asked[0];
    assert!(prompt.contains("`/workspace/app`"), "{prompt}");
    assert!(prompt.contains("Rule of the app."), "{prompt}");
    assert!(!prompt.contains("Rule of the start folder."), "{prompt}");
    close(&[&session, &sandbox, &backend]);
}

/// The instruction files of a sandbox are read as those of a folder here are: a link that stays in the folder is
/// followed, one that leaves it, a pipe and more than the most a file may give are not.
#[cfg(unix)]
#[test]
fn the_instruction_files_of_a_sandbox_stay_in_its_folder() {
    use std::os::unix::fs::symlink;
    let most = crate::engine::presets::MAX_INSTRUCTION_FILE_BYTES;
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let start = root.path().join("none/workspace");
    let prompt_of = |folder: &str| {
        let model = Model::scripted(vec![chat_reply("done", 3, 2)]);
        let agent = json!({
            "name": "apart",
            "preset": "coding",
            "sandbox_handle": sandbox,
            "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
        });
        let options = json!({"cwd": format!("/workspace/{folder}")});
        let opened = data("session.start", json!({"agent": agent, "options": options}));
        let session = opened["handle"].as_str().unwrap().to_string();
        let turn = data("session.prompt", json!({"handle": session, "text": "go"}));
        let stream = turn["stream"].as_str().unwrap();
        let mut warnings = String::new();
        loop {
            let next = data("agent.stream.advance", super::stream::behind(stream));
            if next["event"].is_null() {
                break;
            }
            let shown = next["event"].to_string();
            if shown.contains("instructions_") {
                warnings.push_str(&shown);
            }
        }
        close(&[&session]);
        let prompt = model.requests.lock().unwrap()[0].clone();
        (prompt, warnings)
    };

    std::fs::create_dir_all(&start).unwrap();
    std::fs::write(start.join("outside.md"), "Not of the folder.").unwrap();
    let within = start.join("within");
    std::fs::create_dir_all(within.join("docs")).unwrap();
    std::fs::write(within.join("CLAUDE.md"), "Rule behind a link.").unwrap();
    std::fs::write(within.join("docs/AGENTS.md"), "a".repeat(most + 1)).unwrap();
    symlink("CLAUDE.md", within.join("AGENTS.md")).unwrap();
    symlink("docs", within.join(".agents")).unwrap();
    let (prompt, warnings) = prompt_of("within");
    assert_eq!(prompt.matches("Rule behind a link.").count(), 2);
    assert!(prompt.contains(&"a".repeat(most)) && !prompt.contains(&"a".repeat(most + 1)));
    assert!(
        warnings.contains("instruction file '.agents/AGENTS.md' is cut"),
        "{warnings}"
    );

    let out = start.join("out");
    std::fs::create_dir_all(&out).unwrap();
    symlink("../outside.md", out.join("AGENTS.md")).unwrap();
    let pipe = std::process::Command::new("mkfifo")
        .arg(out.join("CLAUDE.md"))
        .status()
        .unwrap();
    assert!(pipe.success());
    symlink("..", out.join(".agents")).unwrap();
    std::fs::write(start.join("AGENTS.md"), "Not of the folder either.").unwrap();
    let (prompt, warnings) = prompt_of("out");
    assert!(!prompt.contains("Not of the folder"), "{prompt}");
    for said in [
        "'AGENTS.md' is not loaded: it is a link that leads out of the folder",
        "'CLAUDE.md' is not loaded: it is not a regular file",
        "'.agents/AGENTS.md' is not loaded: it is a link that leads out of the folder",
    ] {
        assert!(warnings.contains(said), "{said}: {warnings}");
    }
    close(&[&sandbox, &backend]);
}

/// The change of a finished `write` or `edit` is the sandbox's, though this machine has a file of the same name that
/// changes meanwhile.
#[test]
fn a_change_shown_to_a_client_is_the_sandboxs_and_never_a_file_of_this_machine() {
    let here = PathBuf::from(twin());
    std::fs::create_dir_all(&here).unwrap();
    let name = format!("{}/notes.txt", twin());
    std::fs::write(&name, "of this machine").unwrap();
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("session");
    let model = Model::scripted(vec![
        chat_tool_call_reply("write", &json!({"path": name, "content": "one\n"})),
        chat_tool_call_reply(
            "edit",
            &json!({"path": name, "old_text": "one", "new_text": "two"}),
        ),
        chat_reply("done", 3, 2),
    ]);
    let tools = data("sandbox.tools", json!({"handle": sandbox}))["tools"].clone();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let persistence = data("persistence.create", json!({"path": db.to_str().unwrap()}));
    let persistence = persistence["handle"].as_str().unwrap().to_string();
    let agent = json!({
        "name": "apart",
        "persistence_handle": persistence,
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url, "api_key": "fixture"},
        "tools": tools,
    });
    let opened = data("session.start", json!({"agent": agent}));
    let session = opened["handle"].as_str().unwrap().to_string();
    let turn = data("session.prompt", json!({"handle": session, "text": "go"}));
    let stream = turn["stream"].as_str().unwrap();
    let mut diffs = Vec::new();
    loop {
        let next = data("agent.stream.advance", super::stream::behind(stream));
        if next["event"].is_null() {
            break;
        }
        let shown = next["event"].to_string();
        assert!(!shown.contains("of this machine"), "{shown}");
        if let Some(diff) = find_diff(&next["event"]) {
            diffs.push(diff);
        }
        std::fs::write(&name, format!("of this machine {}", diffs.len())).unwrap();
    }
    let _ = std::fs::remove_dir_all(&here);
    assert_eq!(
        diffs,
        [
            json!({"path": name, "old_text": null, "new_text": "one\n"}),
            json!({"path": name, "old_text": "one\n", "new_text": "two\n"}),
        ]
    );
    close(&[&session, &sandbox, &backend, &persistence]);
}

fn find_diff(value: &Value) -> Option<Value> {
    match value {
        Value::Object(map) => map
            .get("diff")
            .filter(|diff| !diff.is_null())
            .cloned()
            .or_else(|| map.values().find_map(find_diff)),
        _ => None,
    }
}

/// A function that blocks until the test lets it go, or a cancel is heard when it listens to one.
struct Slow {
    go: Arc<(Mutex<bool>, std::sync::Condvar)>,
    seen: Arc<Mutex<Vec<String>>>,
    cancelled: Arc<AtomicBool>,
}

impl HostCall for Slow {
    fn call(&self, name: &str, request: &Value) -> Result<Value, String> {
        let command = request["command"].as_str().unwrap_or(name).to_string();
        self.seen.lock().unwrap().push(command);
        let (go, changed) = &*self.go;
        let mut free = go.lock().unwrap();
        while !*free {
            free = changed.wait(free).unwrap();
        }
        Ok(json!({"output": "late", "exit_code": 0}))
    }

    fn call_cancelable(
        &self,
        name: &str,
        request: &Value,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Value, String> {
        let (cancelled, token) = (self.cancelled.clone(), cancellation.clone());
        std::thread::spawn(move || {
            for _ in 0..500 {
                if token.is_cancelled() {
                    cancelled.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        self.call(name, request)
    }
}

impl Slow {
    fn open() -> (Self, crate::caps::backend::SeparateSandbox) {
        let slow = Slow {
            go: Arc::default(),
            seen: Arc::default(),
            cancelled: Arc::default(),
        };
        let functions =
            json!({"functions": ["execute", "upload_files", "download_files"], "scope": "shared"});
        let host = Slow {
            go: slow.go.clone(),
            seen: slow.seen.clone(),
            cancelled: slow.cancelled.clone(),
        };
        let opened = super::host_sandbox::open(
            global_registry(),
            &functions,
            Arc::new(host),
            Box::new(|| ()),
        )
        .unwrap();
        let backend = opened["handle"].as_str().unwrap();
        let places = super::host_sandbox::backend_of(global_registry(), backend).unwrap();
        close(&[backend]);
        let settings = crate::caps::backend::SeparateSettings {
            working_dir: "/workspace".into(),
            default_timeout: None,
            folders: Vec::new(),
        };
        let sandbox =
            crate::caps::backend::SeparateSandbox::new(Arc::new(places), settings).unwrap();
        (slow, sandbox)
    }

    fn free(&self) {
        *self.go.0.lock().unwrap() = true;
        self.go.1.notify_all();
    }
}

/// One call straight to the functions, whose limit is `limit`.
async fn ask(
    sandbox: &crate::caps::backend::SeparateSandbox,
    limit: Duration,
) -> crate::caps::backend::BackendError {
    let command = crate::caps::backend::BackendCommand {
        command: "one".into(),
        timeout: limit,
    };
    sandbox.backend().execute(command).await.unwrap_err()
}

/// The command and the end of it are both without an answer: the tool's error keeps the code that says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_whose_function_does_not_answer_is_late() {
    let (slow, sandbox) = Slow::open();
    let error = sandbox.tool_bash("one", Some(0.05), None).await;
    let error = error.unwrap_err();
    assert_eq!(error.code(), Some("handler_timeout"), "{error}");
    assert!(error.to_string().contains("could not be ended"), "{error}");
    slow.free();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_that_does_not_answer_is_late_and_too_many_of_them_end_the_run() {
    let (slow, sandbox) = Slow::open();
    let limit = Duration::from_millis(20);
    for _ in 0..8 {
        let error = ask(&sandbox, limit).await;
        assert_eq!(error.code(), Some("handler_timeout"), "{error}");
        assert!(error.to_string().contains("did not answer within"));
    }
    for _ in 0..200 {
        if slow.cancelled.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(slow.cancelled.load(Ordering::SeqCst), "no cancel was heard");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let asked = slow.seen.lock().unwrap().len();
    let error = ask(&sandbox, limit).await;
    assert_eq!(error.code(), Some("sandbox_unavailable"), "{error}");
    assert!(error.to_string().contains("do not return"), "{error}");
    assert_eq!(slow.seen.lock().unwrap().len(), asked, "it was not called");
    // Those that return after all are not held against the next call.
    slow.free();
    for _ in 0..200 {
        let command = crate::caps::backend::BackendCommand {
            command: "again".into(),
            timeout: Duration::from_secs(5),
        };
        if sandbox.backend().execute(command).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the functions stayed unusable");
}

/// Calls that are cancelled together may still be on their way back when the next one comes: nothing hangs.
#[tokio::test(flavor = "multi_thread")]
async fn calls_that_were_just_cancelled_do_not_stop_the_next_one() {
    let (slow, sandbox) = Slow::open();
    let command = |timeout| crate::caps::backend::BackendCommand {
        command: "one".into(),
        timeout,
    };
    let calls = (0..9).map(|_| {
        let backend = sandbox.backend();
        tokio::spawn(async move { backend.execute(command(Duration::from_secs(60))).await })
    });
    let calls: Vec<_> = calls.collect();
    for _ in 0..500 {
        if slow.seen.lock().unwrap().len() == 9 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for call in calls {
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
    }
    let backend = sandbox.backend();
    let next = tokio::spawn(async move { backend.execute(command(Duration::from_secs(5))).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    slow.free();
    let answer = next.await.unwrap();
    assert!(answer.is_ok(), "{:?}", answer.err());
}

/// Giving up a `bash` call has the application's function end the command: a second `execute` while the first runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_asks_the_application_to_end_the_command() {
    let (slow, sandbox) = Slow::open();
    let call = sandbox.tool_bash("sleep 4711", None, None);
    // Given up only once the command has reached the application's function.
    let reached = async {
        while slow.seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = call => panic!("the command ended by itself"),
        given_up = tokio::time::timeout(Duration::from_secs(60), reached) => {
            given_up.expect("the command never reached the application");
        }
    }
    for _ in 0..6000 {
        if slow.seen.lock().unwrap().len() > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen = slow.seen.lock().unwrap().clone();
    slow.free();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].contains("sleep 4711"));
    assert!(seen[1].contains("kill -TERM"), "{}", seen[1]);
}

/// An answer is cut where a character ends, and says that it was.
#[test]
fn an_output_over_a_mebibyte_is_cut() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let long = "é".repeat(700_000);
    app.answer("execute", Ok(json!({"output": long, "exit_code": 0})));
    let places = super::host_sandbox::backend_of(global_registry(), &backend).unwrap();
    let place = crate::caps::backend::SandboxPlaces::place(&places, None);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let command = crate::caps::backend::BackendCommand {
        command: "x".into(),
        timeout: Duration::from_secs(5),
    };
    let done = runtime.block_on(place.execute(command)).unwrap();
    assert!(done.truncated);
    assert_eq!(done.output.len(), 1024 * 1024);
    app.answer("execute", Ok(json!({"output": "short", "exit_code": 0})));
    let command = crate::caps::backend::BackendCommand {
        command: "x".into(),
        timeout: Duration::from_secs(5),
    };
    let done = runtime.block_on(place.execute(command)).unwrap();
    assert!(!done.truncated);
    close(&[&sandbox, &backend]);
}

/// The tools of a session's turn name their session themselves: one whose task lost its owner still works in the
/// session's sandbox, and never in the one of the work outside sessions.
#[test]
fn a_sessions_tool_never_works_outside_its_session() {
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("session");
    for (op, arguments) in [
        ("sandbox.bash", json!({"command": "echo a >a.txt"})),
        ("sandbox.delete", json!({"path": "/workspace/a.txt"})),
    ] {
        let mut arguments = arguments;
        arguments["handle"] = json!(sandbox);
        arguments[super::sandbox_fs::OF_SESSION] = json!("s9");
        data(op, arguments);
    }
    let asked = app.asked("execute");
    assert!(asked.len() >= 2);
    for request in asked {
        assert_eq!(request["session_id"], "s9", "{request}");
    }
    close(&[&sandbox, &backend]);
}

#[tokio::test(flavor = "multi_thread")]
async fn artifacts_are_looked_for_through_the_applications_functions() {
    use ish_data_plane::barrier::ArtifactPlace as _;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("app")).unwrap();
    let app = App::new(&root.path().join("app"));
    let (backend, sandbox) = app.sandbox("shared");
    let found = global_registry().sandboxes.get(&sandbox).unwrap();
    let separate = found.separate().unwrap().clone();
    drop(found);
    let wrote = separate.tool_bash("mkdir -p a; echo x >'a/it'\\''s.md'", None, None);
    wrote.await.unwrap();
    let paths = ["a/it's.md", "/workspace/a/it's.md", "none"];
    let missing = separate.missing(&paths.map(String::from)).await.unwrap();
    assert_eq!(missing, ["none"]);
    tokio::task::spawn_blocking(move || close(&[&sandbox, &backend]))
        .await
        .unwrap();
}

/// `network: false` asks for a restriction: it is refused where the commands may reach a network, never dropped.
#[test]
fn network_false_is_refused_where_the_commands_may_reach_a_network() {
    let refused = |answer: Value| {
        assert_eq!(answer["code"], "invalid_argument", "{answer}");
        let message = answer["error"].to_string();
        assert!(message.contains("network: false"), "{answer}");
    };
    let container = |network: bool| json!({"container": {"image": "img:1", "network": network}});
    let with = |mut body: Value, more: Value| {
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    let open = data("sandbox.create", container(true))["handle"].clone();
    let run = json!({"handle": open, "command": "true", "network": false});
    refused(call("sandbox.execute", run));
    refused(call(
        "sandbox.create",
        with(container(true), json!({"network": false})),
    ));
    // A container without a network has what is asked for.
    let closed = data(
        "sandbox.create",
        with(container(false), json!({"network": false})),
    );
    let root = tempfile::tempdir().unwrap();
    let app = App::new(root.path());
    let (backend, sandbox) = app.sandbox("shared");
    let run = json!({"handle": sandbox, "command": "true", "network": false});
    refused(call("sandbox.execute", run));
    assert_eq!(app.asked("execute"), Vec::<Value>::new());
    refused(call(
        "sandbox.create",
        json!({"backend_handle": backend, "network": false}),
    ));
    close(&[
        open.as_str().unwrap(),
        closed["handle"].as_str().unwrap(),
        &sandbox,
        &backend,
    ]);
}

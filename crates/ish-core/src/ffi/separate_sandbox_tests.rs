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
        text.replace("/workspace", "\u{1}")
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
            &json!({"functions": ["execute", "upload_files", "download_files", "close_session"], "scope": scope}),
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
                    .current_dir(match text("cwd").as_str() {
                        "/" => "/".to_string(),
                        cwd => App::outside(&folder, cwd),
                    })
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
        assert_eq!(request["environment"], json!({}), "{request}");
        assert_eq!(request["session_id"], Value::Null);
    }

    // The functions stay until the last sandbox made with them is closed.
    close(&[&backend]);
    assert!(!app.closed.load(Ordering::SeqCst));
    data("sandbox.execute", on(json!({"command": "true"})));
    close(&[&sandbox]);
    assert_eq!(app.asked("close_session"), [json!({"session_id": null})]);
    for _ in 0..100 {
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
    for (code, other) in [("sandbox_unavailable", false), ("sandbox_gone", true)] {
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
    let job = jobs[0]["id"].as_str().unwrap();
    data("session.end_job", json!({"handle": session, "job_id": job}));
    let jobs = data("session.jobs", json!({"handle": session}))["jobs"].clone();
    assert_eq!(jobs, json!([]));
    close(&[&session]);
    assert_eq!(app.asked("close_session"), [json!({"session_id": id})]);
    close(&[&sandbox, &backend, &persistence]);
}

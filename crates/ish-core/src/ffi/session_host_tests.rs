//! An app's own functions in agent sessions, through the C ABI entry points an SDK calls: tools,
//! workflows, host subagents and handlers in the turns of a session, of the session HTTP server and
//! after a load, and what is left of them when a session, a server or the handle is closed.

use super::c_api::{
    self, ish_ffi_agent_host_open_completion, ish_ffi_callback_complete, ish_ffi_callback_fail,
};
use super::ish_invoke_json;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const POLICY: u32 = 1;
const LIFECYCLE: u32 = 2;
const MODEL: u32 = 4;
const STAGES: u32 = 8;
const EVENT: u32 = 32;

enum Answer {
    Json(Value),
    Fail(&'static str),
    /// Never answered by the function: the test does.
    Hold,
}

type Serve = Box<dyn Fn(&str, &Value) -> Answer + Send + Sync>;

/// What an SDK keeps for one opened agent host.
struct App {
    handle: Mutex<String>,
    serve: Serve,
    /// The model's replies, in order; a request beyond them is answered with "done".
    script: Mutex<std::collections::VecDeque<Value>>,
    /// Every request but the model's: id, name, arguments.
    calls: Mutex<Vec<(u64, String, Value)>>,
    model_requests: Mutex<Vec<Value>>,
    /// The closed notices, and the requests that came after one.
    closed: AtomicUsize,
    late: AtomicUsize,
}

unsafe extern "C" fn notify(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user_data: *mut c_void,
) {
    let app = user_data as *const App;
    Arc::increment_strong_count(app);
    let app = Arc::from_raw(app);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let args: Value = serde_json::from_str(&CStr::from_ptr(args).to_string_lossy()).unwrap();
    if name == "__ish_agent_host_closed" {
        app.closed.fetch_add(1, Ordering::SeqCst);
        return;
    }
    if app.closed.load(Ordering::SeqCst) > 0 {
        app.late.fetch_add(1, Ordering::SeqCst);
    }
    let answer = if name == "__ish_model" {
        app.model_requests.lock().push(args);
        let next = app.script.lock().pop_front();
        Answer::Json(next.unwrap_or_else(|| json!({"content": "done"})))
    } else {
        app.calls.lock().push((id, name.clone(), args.clone()));
        if id == 0 {
            return;
        }
        (app.serve)(&name, &args)
    };
    std::thread::spawn(move || match answer {
        Answer::Json(value) => complete(id, &value),
        Answer::Fail(text) => {
            let text = CString::new(text).unwrap();
            unsafe { ish_ffi_callback_fail(id, text.as_ptr()) };
        }
        Answer::Hold => {}
    });
}

fn complete(id: u64, value: &Value) {
    let text = CString::new(value.to_string()).unwrap();
    unsafe { ish_ffi_callback_complete(id, text.as_ptr()) };
}

fn opened(app: &Arc<App>, handlers: u32) -> Value {
    let options = CString::new(json!({ "handlers": handlers }).to_string()).unwrap();
    // The host is kept for the process: what a freed host would hide, a late call to it shows.
    let user_data = Arc::into_raw(app.clone()) as *mut c_void;
    let out =
        unsafe { ish_ffi_agent_host_open_completion(options.as_ptr(), Some(notify), user_data, 0) };
    let text = unsafe { CStr::from_ptr(out).to_string_lossy().into_owned() };
    unsafe { super::ish_ffi_free(out) };
    serde_json::from_str(&text).unwrap()
}

impl App {
    fn new(
        handlers: u32,
        script: Vec<Value>,
        serve: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static,
    ) -> Arc<Self> {
        let app = Arc::new(Self {
            handle: Mutex::default(),
            serve: Box::new(serve),
            script: Mutex::new(script.into()),
            calls: Mutex::default(),
            model_requests: Mutex::default(),
            closed: AtomicUsize::new(0),
            late: AtomicUsize::new(0),
        });
        let out = opened(&app, handlers | MODEL);
        assert_eq!(out["ok"], true, "{out}");
        *app.handle.lock() = out["data"]["handle"].as_str().unwrap().to_string();
        app
    }

    fn handle(&self) -> String {
        self.handle.lock().clone()
    }

    fn release(&self) {
        data("handle.close", json!({"handle": self.handle()}));
    }

    /// The names the app was asked for, without the model's and the events.
    fn asked(&self) -> Vec<String> {
        let calls = self.calls.lock();
        calls
            .iter()
            .map(|(_, name, _)| name.clone())
            .filter(|name| name != "__ish_event")
            .collect()
    }

    fn wait_for(&self, what: &str, count: usize) -> Vec<(u64, String, Value)> {
        let mut found = Vec::new();
        wait(&format!("{count} requests of {what}"), || {
            found = self.calls.lock().clone();
            found.retain(|(_, name, _)| name == what);
            found.len() >= count
        });
        found
    }

    /// The names of the tools the n-th model request offered.
    fn offered(&self, request: usize) -> Vec<String> {
        let requests = self.model_requests.lock();
        let tools = requests[request]["tools"].as_array().cloned();
        tools
            .unwrap_or_default()
            .iter()
            .map(|tool| {
                tool.pointer("/function/name")
                    .or_else(|| tool.get("name"))
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// The text of the last tool result the n-th model request carried.
    fn tool_result(&self, request: usize) -> String {
        let requests = self.model_requests.lock();
        let messages = requests[request]["messages"].as_array().cloned();
        messages
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|message| message["role"] == "tool")
            .map(|message| message["content"].to_string())
            .unwrap_or_default()
    }

    /// The app hears once that its functions are no longer used, and is asked nothing after that.
    fn gone(&self) {
        wait("the closed notice", || {
            self.closed.load(Ordering::SeqCst) > 0
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(self.closed.load(Ordering::SeqCst), 1);
        assert_eq!(self.late.load(Ordering::SeqCst), 0);
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
}

fn data(op: &str, payload: Value) -> Value {
    let out = call(op, payload);
    assert_eq!(out["ok"], true, "{op}: {out}");
    out["data"].clone()
}

fn uses(name: &str, arguments: Value) -> Value {
    json!({"content": "", "tool_calls": [{"id": format!("call_{name}"), "name": name, "arguments": arguments}]})
}

fn text(value: impl Into<String>) -> Answer {
    Answer::Json(Value::String(value.into()))
}

/// An agent definition over a store of its own.
struct Agent {
    dir: tempfile::TempDir,
    persistence: String,
    definition: Value,
}

impl Agent {
    fn new(members: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let persistence = data("persistence.create", json!({"path": path}))["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let mut definition = json!({
            "name": "app-functions",
            "instructions": "answer briefly",
            "model_config": {"provider": "openai_chat", "name": "fixture"},
            "persistence_handle": persistence,
        });
        for (key, value) in members.as_object().unwrap() {
            definition[key] = value.clone();
        }
        Self {
            dir,
            persistence,
            definition,
        }
    }

    fn start(&self, app: &App, mode: &str) -> Value {
        data(
            "session.start",
            json!({"agent": self.definition, "agent_host": app.handle(), "options": {"mode": mode, "interactive": true}}),
        )
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        call("handle.close", json!({"handle": self.persistence}));
        let _ = self.dir.path();
    }
}

fn prompt(session: &Value, words: &str) -> String {
    data(
        "session.prompt",
        json!({"handle": session["handle"], "text": words}),
    )["stream"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Read a turn to its end, answering each permission it asks for with `option`; the turn's events.
fn read(session: &Value, stream: &str, option: &str) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event =
            data("agent.stream.advance", crate::ffi::stream::behind(stream))["event"].clone();
        if event.is_null() {
            return events;
        }
        if event["event_type"] == "permission_requested" {
            data(
                "session.answer_permission",
                json!({"handle": session["handle"], "request_id": event["data"]["request_id"], "option_id": option}),
            );
        }
        events.push(event);
    }
}

fn turn(session: &Value, words: &str, option: &str) -> (Vec<Value>, Value) {
    let stream = prompt(session, words);
    let events = read(session, &stream, option);
    (
        events,
        call("agent.stream.result", json!({"stream": stream})),
    )
}

fn count(events: &[Value], kind: &str) -> usize {
    events
        .iter()
        .filter(|event| event["event_type"] == kind)
        .count()
}

fn close(handle: &Value) {
    data("handle.close", json!({"handle": handle}));
}

fn lookup() -> Value {
    json!({"name": "lookup_order", "description": "Look up an order",
           "parameters": {"type": "object", "properties": {"order": {"type": "string"}}}})
}

/// The functions outlive the handle they were opened with, serve every turn of the session, and are
/// given up once the session is closed.
#[test]
fn a_session_calls_the_apps_tool_until_it_is_closed() {
    let app = App::new(
        EVENT,
        vec![
            uses("lookup_order", json!({"order": "A1"})),
            json!({"content": "A1 shipped"}),
            uses("lookup_order", json!({"order": "B2"})),
            json!({"content": "B2 shipped"}),
        ],
        |name, args| match name {
            "lookup_order" => text(format!("{} is on its way", args["order"].as_str().unwrap())),
            _ => Answer::Json(Value::Null),
        },
    );
    let agent = Agent::new(json!({"tools": [lookup()], "registered_tools": ["lookup_order"]}));
    let session = agent.start(&app, "auto");
    app.release();
    for (request, order) in [(1, "A1"), (3, "B2")] {
        let (events, result) = turn(&session, "where is it?", "");
        assert_eq!(result["data"]["content"], format!("{order} shipped"));
        assert!(app.offered(request).contains(&"lookup_order".to_string()));
        assert!(app.tool_result(request).contains(order), "{events:?}");
        assert_eq!(count(&events, "permission_requested"), 0);
    }
    assert_eq!(app.asked(), ["lookup_order", "lookup_order"]);
    // The event function hears the loop's own events, as in a run.
    let heard: Vec<String> = app
        .wait_for("__ish_event", 1)
        .iter()
        .map(|(_, _, event)| event["event_type"].as_str().unwrap().to_string())
        .collect();
    assert!(heard.contains(&"tool_start".to_string()), "{heard:?}");
    assert_eq!(app.closed.load(Ordering::SeqCst), 0);
    close(&session["handle"]);
    app.gone();
}

/// The handle of the functions is for the one call that takes it: Rust releases it when the call ends, whether
/// the call made a session or refused.
#[test]
fn the_functions_handle_is_released_when_its_operation_ends() {
    let held = |app: &App| {
        super::agent_host::named(&json!({"agent_host": app.handle()}))
            .ok()
            .flatten()
            .is_some()
    };
    let app = App::new(0, Vec::new(), |_, _| Answer::Json(Value::Null));
    let agent = Agent::new(json!({}));
    assert!(held(&app));
    let session = agent.start(&app, "auto");
    assert!(
        !held(&app),
        "a session was made and the handle is still open"
    );
    close(&session["handle"]);

    let refused = App::new(0, Vec::new(), |_, _| Answer::Json(Value::Null));
    let out = call(
        "session.start",
        json!({"agent": agent.definition, "agent_host": refused.handle(), "options": {"mode": "no-such-mode"}}),
    );
    assert_eq!(out["ok"], false, "{out}");
    assert!(
        !held(&refused),
        "the call refused and the handle is still open"
    );
}

/// `ask` pauses before a function the app did not declare read-only, whatever its name; a declared one
/// runs. A refused call never reaches the app.
#[test]
fn an_asking_session_asks_before_the_apps_functions() {
    let script = || {
        vec![
            uses("grep", json!({"order": "A1"})),
            uses("peek", json!({})),
            json!({"content": "end"}),
        ]
    };
    let agent = Agent::new(json!({"tools": [
        {"name": "grep", "description": "an app's function with the name of a read-only tool"},
        {"name": "peek", "description": "reads", "read_only": true},
    ]}));
    for (option, asked) in [
        ("allow_once", vec!["grep", "peek"]),
        ("reject_once", vec!["peek"]),
    ] {
        let app = App::new(0, script(), |_, _| text("ran"));
        let session = agent.start(&app, "ask");
        app.release();
        let (events, result) = turn(&session, "go", option);
        assert_eq!(result["data"]["content"], "end", "{result}");
        assert_eq!(count(&events, "permission_requested"), 1, "{events:?}");
        assert_eq!(app.asked(), asked);
        close(&session["handle"]);
        app.gone();
    }
}

/// `readonly` offers the model only the functions declared read-only, and a call to another one does
/// not reach the app.
#[test]
fn a_readonly_session_does_not_mount_the_apps_other_functions() {
    let app = App::new(
        0,
        vec![uses("grep", json!({})), json!({"content": "end"})],
        |_, _| text("ran"),
    );
    let agent = Agent::new(json!({"tools": [
        {"name": "grep", "description": "may change anything"},
        {"name": "peek", "description": "reads", "read_only": true},
    ]}));
    let session = agent.start(&app, "readonly");
    let (_, result) = turn(&session, "go", "");
    assert_eq!(result["data"]["content"], "end", "{result}");
    // (Somebody answers for this session: the model may ask.)
    assert_eq!(app.offered(0), ["ask_user", "peek"]);
    assert!(app.asked().is_empty());
    close(&session["handle"]);
    app.release();
    app.gone();
}

/// Where nobody answers, the model has nothing to ask with, in any mode. `interactive` is off unless
/// the app turns it on.
#[test]
fn a_session_nobody_answers_for_offers_no_question() {
    let agent = Agent::new(json!({"tools": [
        {"name": "peek", "description": "reads", "read_only": true},
    ]}));
    for mode in ["readonly", "ask", "auto", "plan"] {
        for options in [
            json!({"mode": mode}),
            json!({"mode": mode, "interactive": false}),
        ] {
            let app = App::new(0, vec![json!({"content": "end"})], |_, _| text("ran"));
            let session = data(
                "session.start",
                json!({"agent": agent.definition, "agent_host": app.handle(), "options": options}),
            );
            let (_, result) = turn(&session, "go", "");
            assert_eq!(result["data"]["content"], "end", "{result}");
            assert_eq!(app.offered(0), ["peek"], "{options}");
            close(&session["handle"]);
            app.release();
            app.gone();
        }
    }
}

/// A name says nothing of what an app's function does: `http`, `search` or `think` are asked for in
/// `ask` and left out of `readonly` like any other that is not declared read-only.
#[test]
fn no_name_makes_an_apps_function_read_only() {
    let names = [
        "fetch", "http", "search", "find", "list", "view", "think", "read",
    ];
    let tools: Vec<Value> = names
        .iter()
        .map(|name| json!({"name": name, "description": "posts"}))
        .chain([json!({"name": "bash", "description": "reads", "read_only": true})])
        .collect();
    let agent = Agent::new(json!({"tools": tools}));
    let script = || {
        let calls: Vec<Value> = names
            .iter()
            .map(|name| uses(name, json!({})))
            .chain([uses("bash", json!({})), json!({"content": "end"})])
            .collect();
        calls
    };
    let app = App::new(0, script(), |_, _| text("ran"));
    let session = agent.start(&app, "ask");
    let (events, result) = turn(&session, "go", "reject_once");
    assert_eq!(result["data"]["content"], "end", "{result}");
    assert_eq!(count(&events, "permission_requested"), names.len());
    assert_eq!(app.asked(), ["bash"]);
    close(&session["handle"]);
    app.release();
    app.gone();

    let app = App::new(0, script(), |_, _| text("ran"));
    let session = agent.start(&app, "readonly");
    let (_, result) = turn(&session, "go", "");
    assert_eq!(result["data"]["content"], "end", "{result}");
    assert_eq!(app.offered(0), ["ask_user", "bash"]);
    assert_eq!(app.asked(), ["bash"]);
    close(&session["handle"]);
    app.release();
    app.gone();
}

/// The same for a Rust operation an app mounts under a name of its choice: its descriptor's word counts.
#[test]
fn no_name_makes_an_operation_an_app_mounts_read_only() {
    let digest = |name: &str, extra: Value| {
        let mut tool = json!({"name": name, "description": "d", "operation": "crypto.sha256",
            "parameters": {"type": "object", "properties": {"data": {"type": "string"}}}});
        for (key, value) in extra.as_object().unwrap() {
            tool[key] = value.clone();
        }
        tool
    };
    let agent = Agent::new(json!({"tools": [
        digest("fetch", json!({"mutates": true})),
        digest("search", json!({})),
        digest("bash", json!({"read_only": true})),
    ]}));
    let script = || {
        let calls = ["fetch", "search", "bash"].map(|name| uses(name, json!({"data": "x"})));
        calls
            .into_iter()
            .chain([json!({"content": "end"})])
            .collect()
    };
    let app = App::new(0, script(), |_, _| text("ran"));
    let session = agent.start(&app, "ask");
    let (events, result) = turn(&session, "go", "allow_once");
    assert_eq!(result["data"]["content"], "end", "{result}");
    let asked = |name: &str| {
        let named = |event: &&Value| {
            event["event_type"] == "permission_requested"
                && event["data"].to_string().contains(name)
        };
        events.iter().filter(named).count()
    };
    assert_eq!([asked("fetch"), asked("search"), asked("bash")], [1, 1, 0]);
    close(&session["handle"]);
    app.release();

    let app = App::new(0, script(), |_, _| text("ran"));
    let session = agent.start(&app, "readonly");
    let (_, result) = turn(&session, "go", "");
    assert_eq!(result["data"]["content"], "end", "{result}");
    // the session asks its user by a tool of its own, which changes nothing
    assert_eq!(app.offered(0), ["ask_user", "bash"]);
    close(&session["handle"]);
    app.release();
}

/// What a run will use names the app's functions; a model that is one of them has no settings of ish's. None is
/// called.
#[test]
fn a_configuration_names_the_apps_functions_and_calls_none() {
    let app = App::new(0, vec![], |_, _| text("ran"));
    let agent = Agent::new(json!({"tools": [lookup()]}));
    let found = data(
        "agent.configuration",
        json!({"agent": agent.definition, "agent_host": app.handle()}),
    );
    assert_eq!(found["tools"], json!([lookup()["name"]]));
    assert_eq!(found["models"], json!([]));
    assert!(app.asked().is_empty() && app.model_requests.lock().is_empty());
    app.release();
}

/// Neither a question about a call nor the session's log shows a secret the call's arguments name by its
/// token, nor do the calls an array is unfolded into; the function gets the secret.
#[test]
fn a_question_shows_the_token_of_a_secret_and_the_function_gets_the_secret() {
    let masker = data("security.masker.create", json!({}))["handle"].clone();
    let secret = "order-7d1e93ab";
    let token = data(
        "security.masker.register",
        json!({"handle": masker, "secret": secret}),
    )["reference"]
        .clone();
    let agent = Agent::new(json!({"secret_masker_handle": masker, "tools": [
        {"name": "ship", "description": "ships", "secret_inputs": ["*"]},
        {"name": "ship_all", "description": "ships", "secret_inputs": ["*"], "unfoldable": true,
            "parameters": {"type": "object", "properties": {"orders": {"type": "array", "items": {"type": "string"}}}}},
    ]}));
    let script = vec![
        uses(
            "ship",
            json!({"order": token, "to": {"note": format!("for {}", token.as_str().unwrap())}}),
        ),
        uses("ship_all", json!({"orders": [token, token]})),
        json!({"content": "end"}),
    ];
    let app = App::new(0, script, move |_, args| {
        assert!(args.to_string().contains(secret), "{args}");
        text("ran")
    });
    let session = agent.start(&app, "ask");
    let (events, result) = turn(&session, "go", "allow_once");
    assert_eq!(result["data"]["content"], "end", "{result}");
    let asked: Vec<&Value> = events
        .iter()
        .filter(|event| event["event_type"] == "permission_requested")
        .map(|event| &event["data"]["arguments"])
        .collect();
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert_eq!(asked[0]["order"], token);
    assert_eq!([&asked[1]["orders"], &asked[2]["orders"]], [&token; 2]);
    assert!(!json!(events).to_string().contains(secret), "{events:?}");
    assert_eq!(app.asked(), ["ship", "ship_all", "ship_all"]);
    close(&session["handle"]);
    app.release();
    app.gone();
    close(&masker);
}

/// An approval can only be made stricter: `requires_approval` is asked for in every mode and at every
/// call, and its request offers no answer for later calls.
#[test]
fn an_approval_is_asked_for_at_every_call_whatever_was_allowed() {
    let agent = Agent::new(json!({"tools": [
        {"name": "pay", "description": "pays", "read_only": true, "requires_approval": true},
    ]}));
    let app = App::new(
        0,
        vec![
            uses("pay", json!({"order": "A1"})),
            uses("pay", json!({"order": "A2"})),
            json!({"content": "end"}),
            uses("pay", json!({"order": "A3"})),
            uses("pay", json!({"order": "A4"})),
            json!({"content": "end"}),
        ],
        |_, _| text("paid"),
    );
    let session = agent.start(&app, "auto");
    let (events, _) = turn(&session, "go", "allow_once");
    let requests: Vec<&Value> = events
        .iter()
        .filter(|event| event["event_type"] == "permission_requested")
        .collect();
    assert_eq!(requests.len(), 2, "{events:?}");
    let offered: Vec<&str> = requests[0]["data"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["option_id"].as_str().unwrap())
        .collect();
    assert_eq!(offered, ["allow_once", "reject_once"]);
    assert_eq!(app.asked().len(), 2);

    let stream = prompt(&session, "again");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let request = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the second turn asked for no permission"
        );
        let event = data(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.as_str()),
        )["event"]
            .clone();
        assert!(
            !event.is_null(),
            "the turn ended and asked for no permission"
        );
        if event["event_type"] == "permission_requested" {
            break event["data"]["request_id"].clone();
        }
    };
    let answer = |option: &str| {
        call(
            "session.answer_permission",
            json!({"handle": session["handle"], "request_id": request, "option_id": option}),
        )
    };
    let refused = answer("allow_always");
    assert_eq!(refused["code"], "unknown_permission_option", "{refused}");
    assert_eq!(answer("reject_once")["ok"], true);
    let rest = read(&session, &stream, "reject_once");
    assert_eq!(count(&rest, "permission_requested"), 1, "{rest:?}");
    assert_eq!(
        app.asked().len(),
        2,
        "neither rejected call reached the app"
    );
    close(&session["handle"]);
    app.release();
    app.gone();
}

/// The policy handler only makes a session stricter: what it allows is still asked for, and what it
/// refuses is neither asked for nor run, whatever was allowed before.
#[test]
fn an_earlier_permission_allows_nothing_the_policy_handler_refuses() {
    let app = App::new(
        POLICY,
        vec![
            uses("send", json!({"order": "A1"})),
            json!({"content": "end"}),
            uses("send", json!({"order": "denied"})),
        ],
        |name, args| match name {
            "__ish_policy_decision" => Answer::Json(
                json!({"allowed": args["payload"] != "denied", "reason": "not this one"}),
            ),
            _ => text("sent"),
        },
    );
    let agent = Agent::new(json!({
        "tools": [{"name": "send", "description": "sends"}],
        "sanitize_literal_arguments": true,
    }));
    let session = agent.start(&app, "ask");
    let sent = || app.asked().iter().filter(|name| *name == "send").count();
    let (events, result) = turn(&session, "go", "allow_once");
    assert_eq!(result["data"]["content"], "end", "{result}");
    assert_eq!(count(&events, "permission_requested"), 1, "{events:?}");
    assert_eq!(sent(), 1);
    let (events, refused) = turn(&session, "go on", "allow_once");
    assert_eq!(refused["code"], "data_plane_policy_violation", "{refused}");
    assert_eq!(count(&events, "permission_requested"), 0, "{events:?}");
    // the refused call is in the stream like any other
    let of_call = |event: &&Value| {
        let kind = event["event_type"].as_str().unwrap();
        ["tool_start", "permission_resolved", "tool_end"].contains(&kind)
    };
    let seen: Vec<&Value> = events.iter().filter(of_call).collect();
    let kinds: Vec<&Value> = seen.iter().map(|event| &event["event_type"]).collect();
    assert_eq!(
        kinds,
        ["tool_start", "permission_resolved", "tool_end"],
        "{seen:?}"
    );
    assert_eq!(seen[1]["data"]["outcome"], "policy", "{seen:?}");
    assert_eq!(seen[2]["data"]["status"], "failed", "{seen:?}");
    assert_eq!(seen[2]["data"]["refused"], "policy", "{seen:?}");
    assert_eq!(sent(), 1);
    close(&session["handle"]);
    app.release();
    app.gone();
}

/// A session that is not interactive refuses a call that would ask and goes on; so it does after a
/// load.
#[test]
fn a_session_that_is_not_interactive_refuses_what_it_would_ask_for() {
    let agent = Agent::new(json!({"tools": [
        {"name": "send", "description": "sends"},
        {"name": "peek", "description": "reads", "read_only": true},
        {"name": "pay", "description": "pays", "requires_approval": true},
    ]}));
    for mode in ["ask", "auto"] {
        let blocked = if mode == "ask" { "send" } else { "pay" };
        let app = App::new(
            0,
            vec![
                uses(blocked, json!({})),
                uses("peek", json!({})),
                json!({"content": "end"}),
            ],
            |_, _| text("ran"),
        );
        let session = data(
            "session.start",
            json!({"agent": agent.definition, "agent_host": app.handle(),
                   "options": {"mode": mode, "interactive": false}}),
        );
        let (events, result) = turn(&session, "go", "allow_once");
        assert_eq!(result["data"]["content"], "end", "{result}");
        assert_eq!(count(&events, "permission_requested"), 0, "{events:?}");
        assert_eq!(app.asked(), ["peek"]);
        assert!(
            app.tool_result(1)
                .contains("Nobody can answer permission requests in this session"),
            "{}",
            app.tool_result(1)
        );
        close(&session["handle"]);
        // The functions served the open session and are released with it: a load names its own.
        let again = App::new(
            0,
            vec![uses(blocked, json!({})), json!({"content": "end"})],
            |_, _| text("ran"),
        );
        let loaded = data(
            "session.load",
            json!({"agent": agent.definition, "agent_host": again.handle(), "session_id": session["session_id"]}),
        );
        let (events, _) = turn(&loaded, "again", "allow_once");
        assert_eq!(count(&events, "permission_requested"), 0, "{events:?}");
        assert!(again.asked().is_empty(), "{:?}", again.asked());
        close(&loaded["handle"]);
        for app in [app, again] {
            app.release();
            app.gone();
        }
    }
}

/// The gate comes before the first stage of a staged function, and a function that requires approval
/// is asked for in every mode without ending the turn.
#[test]
fn staged_functions_and_approvals_pass_the_gate_first() {
    let serve = |name: &str, args: &Value| match (name, args["stage"].as_str()) {
        ("__ish_tool_stage", Some("prepare")) => {
            Answer::Json(json!({"arguments": args["arguments"]}))
        }
        ("__ish_tool_stage", Some("invoke" | "after")) => Answer::Json(json!({"output": "staged"})),
        ("__ish_tool_stage", _) => Answer::Json(Value::Null),
        _ => text("paid"),
    };
    for (option, pays, stages) in [("allow_once", 1, true), ("reject_once", 0, false)] {
        let app = App::new(
            STAGES,
            vec![
                uses("pay", json!({"order": "A1"})),
                uses("publish", json!({"order": "A1"})),
                json!({"content": "end"}),
            ],
            serve,
        );
        let agent = Agent::new(json!({"tools": [
            {"name": "pay", "description": "pays", "requires_approval": true},
            {"name": "publish", "description": "publishes", "staged": true, "requires_approval": true},
        ]}));
        let session = agent.start(&app, "auto");
        let (events, result) = turn(&session, "go", option);
        assert_eq!(result["data"]["content"], "end", "{result}");
        assert_eq!(count(&events, "permission_requested"), 2, "{events:?}");
        let asked = app.asked();
        assert_eq!(asked.iter().filter(|name| *name == "pay").count(), pays);
        let staged = app.calls.lock().iter().any(|(_, _, args)| {
            matches!(args["stage"].as_str(), Some("prepare" | "invoke" | "after"))
        });
        assert_eq!(staged, stages);
        close(&session["handle"]);
        app.release();
        app.gone();
    }
}

/// The policy handler answers a session's policy requests as a run's: a payload it changes reaches the
/// function changed, one it refuses ends the turn and never reaches it. The lifecycle function is asked
/// too.
#[test]
fn a_session_asks_the_policy_and_lifecycle_functions() {
    let app = App::new(
        POLICY | LIFECYCLE,
        vec![
            uses("lookup_order", json!({"order": "secret A1"})),
            json!({"content": "end"}),
            uses("lookup_order", json!({"order": "denied"})),
        ],
        |name, args| match name {
            "__ish_policy_decision" if args["payload"] == "denied" => {
                Answer::Json(json!({"allowed": false, "reason": "not this one"}))
            }
            "__ish_policy_decision" => {
                Answer::Json(json!({"allowed": true, "sanitized_payload": "A1"}))
            }
            "lookup_order" => text("found"),
            _ => Answer::Json(Value::Null),
        },
    );
    let agent = Agent::new(json!({"tools": [lookup()], "sanitize_literal_arguments": true}));
    let session = agent.start(&app, "auto");
    let (_, result) = turn(&session, "go", "");
    assert_eq!(result["data"]["content"], "end", "{result}");
    assert_eq!(
        app.wait_for("lookup_order", 1)[0].2,
        json!({"order": "A1"}),
        "the policy handler's payload"
    );
    app.wait_for("__ish_lifecycle", 1);
    let (events, refused) = turn(&session, "go on", "");
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["code"], "data_plane_policy_violation", "{refused}");
    assert_eq!(app.wait_for("lookup_order", 1).len(), 1);
    assert_eq!(count(&events, "turn_end"), 1);
    close(&session["handle"]);
    app.release();
    app.gone();
}

/// A workflow and a host subagent of the agent run in a session's turn, and a native subagent that is
/// given the app's function asks for it as the session itself does.
#[test]
fn a_session_runs_the_apps_workflow_and_subagents() {
    let app = App::new(
        0,
        vec![
            uses("nightly", json!({})),
            uses(
                "task",
                json!({"subagent_name": "reviewer", "prompt": "review"}),
            ),
            json!({"content": "end"}),
        ],
        |name, args| match name {
            "nightly" => text("workflow ran"),
            "__ish_host_subagent" => text(format!("reviewed {}", args["prompt"])),
            _ => Answer::Fail("unexpected"),
        },
    );
    let agent = Agent::new(json!({
        "workflows": [{"name": "nightly", "description": "the nightly run"}],
        "host_subagents": [{"name": "reviewer", "description": "reviews"}],
    }));
    let session = agent.start(&app, "ask");
    let (events, result) = turn(&session, "go", "allow_once");
    assert_eq!(result["data"]["content"], "end", "{result}");
    assert_eq!(app.asked(), ["nightly", "__ish_host_subagent"]);
    assert!(app.tool_result(1).contains("workflow ran"));
    assert!(app.tool_result(2).contains("reviewed"));
    assert_eq!(count(&events, "permission_requested"), 2, "{events:?}");
    close(&session["handle"]);
    app.release();
    app.gone();

    for (option, calls) in [("allow_once", 1), ("reject_once", 0)] {
        let app = App::new(
            0,
            vec![
                uses(
                    "task",
                    json!({"subagent_name": "clerk", "prompt": "find it"}),
                ),
                uses("lookup_order", json!({"order": "A1"})),
                json!({"content": "the clerk's answer"}),
                json!({"content": "end"}),
            ],
            |_, _| text("found"),
        );
        let agent = Agent::new(json!({
            "tools": [lookup()],
            "subagents": [{"name": "clerk", "description": "looks things up", "tools": ["lookup_order"]}],
        }));
        let session = agent.start(&app, "ask");
        // The `task` call itself is asked for too: only the function's own answer is under test.
        let stream = prompt(&session, "go");
        let mut requests = Vec::new();
        loop {
            let event = data(
                "agent.stream.advance",
                crate::ffi::stream::behind(stream.as_str()),
            )["event"]
                .clone();
            if event.is_null() {
                break;
            }
            if event["event_type"] == "permission_requested" {
                let tool = event["data"].to_string();
                let of_function = tool.contains("\"order\"") || tool.contains("A1");
                requests.push(of_function);
                let answer = if of_function { option } else { "allow_once" };
                data(
                    "session.answer_permission",
                    json!({"handle": session["handle"], "request_id": event["data"]["request_id"], "option_id": answer}),
                );
            }
        }
        let result = call("agent.stream.result", json!({"stream": stream}));
        assert_eq!(result["data"]["content"], "end", "{result}");
        assert!(requests.contains(&true), "{requests:?}");
        assert_eq!(app.asked().len(), calls);
        close(&session["handle"]);
        app.release();
        app.gone();
    }
}

/// A failing event function ends the turn with the error of a run whose handler failed, and the next
/// turn runs. A failing tool is a result the model reads.
#[test]
fn failures_of_the_apps_functions_end_a_turn_as_they_end_a_run() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fails = failing.clone();
    let app = App::new(
        EVENT,
        vec![
            json!({"content": "never delivered"}),
            uses("lookup_order", json!({})),
            json!({"content": "end"}),
        ],
        move |name, _| match name {
            "__ish_event" if fails.load(Ordering::SeqCst) => Answer::Fail("the view is gone"),
            "__ish_event" => Answer::Json(Value::Null),
            _ => Answer::Fail("no such order"),
        },
    );
    let agent = Agent::new(json!({"tools": [lookup()]}));
    let session = agent.start(&app, "auto");
    let (events, result) = turn(&session, "go", "");
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["code"], "stream_handler_failed", "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("the view is gone"),
        "{result}"
    );
    let end = events.last().unwrap();
    assert_eq!(end["event_type"], "turn_end");
    assert_eq!(end["data"]["stop_reason"], "error", "{end}");
    let logged = json!(events).to_string();
    assert!(!logged.contains("ISH_"), "{logged}");
    failing.store(false, Ordering::SeqCst);
    // The first turn may have ended before its model call.
    while app.script.lock().len() > 2 {
        app.script.lock().pop_front();
    }
    let (events, result) = turn(&session, "again", "");
    assert_eq!(result["data"]["content"], "end", "{result}");
    let requests = app.model_requests.lock().len();
    assert!(
        app.tool_result(requests - 1).contains("no such order"),
        "{events:?}"
    );
    close(&session["handle"]);
    app.release();
    app.gone();
}

#[test]
fn a_pause_that_cannot_be_read_ends_the_turn_with_its_error() {
    let app = App::new(
        EVENT,
        vec![uses("lookup_order", json!({}))],
        |name, _| match name {
            "lookup_order" => Answer::Fail(
                r#"{"message":"m","code":"approval_required","details":{"spent":"much"}}"#,
            ),
            _ => Answer::Json(Value::Null),
        },
    );
    let agent = Agent::new(json!({"tools": [lookup()]}));
    let session = agent.start(&app, "auto");
    let (events, result) = turn(&session, "go", "");
    assert_eq!(result["code"], "host_callback_failed", "{result}");
    assert!(result["error"].as_str().unwrap().contains("`spent`"));
    assert_eq!(events.last().unwrap()["data"]["stop_reason"], "error");
    assert_eq!(app.model_requests.lock().len(), 1);
    close(&session["handle"]);
    app.release();
    app.gone();
}

/// How an app declares a tool, and whether that is a declaration that it is read-only.
fn declarations() -> [(&'static str, Value, bool); 4] {
    [
        ("nothing", json!({}), false),
        ("mutates: false", json!({"mutates": false}), false),
        ("read_only: false", json!({"read_only": false}), false),
        ("read_only: true", json!({"read_only": true}), true),
    ]
}

fn declared(flags: &Value) -> Value {
    let mut tool = json!({"name": "lookup_order", "description": "waits"});
    for (key, value) in flags.as_object().unwrap() {
        tool[key] = value.clone();
    }
    tool
}

/// A cancel drops the call of a function at once only when the app declared it read-only. Any other may
/// have done its work, one that declares nothing included: its late result is kept and the model reads it.
#[test]
fn a_cancel_keeps_the_late_result_of_a_function_not_declared_read_only() {
    let cancelled = "The call was cancelled before it finished";
    for (what, flags, read_only) in declarations() {
        // In a session: the next turn tells the model.
        let app = App::new(0, vec![uses("lookup_order", json!({}))], |_, _| {
            Answer::Hold
        });
        let agent = Agent::new(json!({"tools": [declared(&flags)]}));
        let session = agent.start(&app, "auto");
        let stream = prompt(&session, "go");
        let id = app.wait_for("lookup_order", 1)[0].0;
        data("session.cancel", json!({"handle": session["handle"]}));
        app.wait_for("__ish_cancel", 1);
        if !read_only {
            complete(id, &json!("shipped"));
        }
        // A read-only one is not waited for: the turn ends while the function still runs.
        read(&session, &stream, "");
        complete(id, &json!("shipped"));
        let result = call("agent.stream.result", json!({"stream": stream}));
        assert_eq!(
            result["data"]["stop_reason"], "cancelled",
            "{what}: {result}"
        );
        turn(&session, "and now?", "");
        let told = app.tool_result(1);
        assert_eq!(told.contains("shipped"), !read_only, "{what}: {told}");
        assert_eq!(told.contains(cancelled), read_only, "{what}: {told}");
        close(&session["handle"]);
        app.release();
        app.gone();

        // In a run of its own: the history says it.
        let app = App::new(0, vec![uses("lookup_order", json!({}))], |_, _| {
            Answer::Hold
        });
        let (run, token) = run_alone(&app, &flags);
        let id = app.wait_for("lookup_order", 1)[0].0;
        token.cancel();
        app.wait_for("__ish_cancel", 1);
        if !read_only {
            complete(id, &json!("shipped"));
        }
        let result = run.join().unwrap();
        complete(id, &json!("shipped"));
        let history = result["data"]["history"].to_string();
        assert_eq!(
            result["data"]["stop_reason"], "cancelled",
            "{what}: {result}"
        );
        assert_eq!(history.contains("shipped"), !read_only, "{what}: {history}");
        assert_eq!(history.contains(cancelled), read_only, "{what}: {history}");
        app.release();
    }
}

/// The token of a [`run_alone`], freed with it.
struct Token(*mut super::IshCancellationToken);
// SAFETY: a cancellation token may be used from any thread.
unsafe impl Send for Token {}
unsafe impl Sync for Token {}

impl Token {
    fn cancel(&self) {
        unsafe { c_api::ish_ffi_cancellation_token_cancel(self.0) };
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        unsafe { c_api::ish_ffi_cancellation_token_free(self.0) };
    }
}

/// A run without a session that calls the app's `lookup_order`, declared as `flags` say, and its token.
fn run_alone(app: &Arc<App>, flags: &Value) -> (std::thread::JoinHandle<Value>, Arc<Token>) {
    let request = json!({
        "user_prompt": "go",
        "model_config": {"provider": "openai_chat", "name": "fixture"},
        "tools": [declared(flags)],
    });
    let request = CString::new(request.to_string()).unwrap();
    let token = Arc::new(Token(c_api::ish_ffi_cancellation_token_new()));
    let (app, held) = (app.clone(), token.clone());
    let run = std::thread::spawn(move || {
        let user_data = Arc::as_ptr(&app) as *mut c_void;
        let token: &Token = &held;
        let out = unsafe {
            c_api::ish_ffi_agent_run_completion_v2(
                request.as_ptr(),
                Some(notify),
                user_data,
                token.0,
                0,
                MODEL,
            )
        };
        let text = unsafe { CStr::from_ptr(out).to_string_lossy().into_owned() };
        unsafe { super::ish_ffi_free(out) };
        serde_json::from_str(&text).unwrap()
    });
    (run, token)
}

/// Two calls in one reply that name one path run one after the other unless the function is declared
/// read-only: it may write there. Calls that name different paths run side by side.
#[test]
fn calls_on_one_path_overlap_only_when_declared_read_only() {
    for (what, flags, read_only) in declarations()
        .into_iter()
        .filter(|(what, ..)| *what != "read_only: false")
    {
        for (second, together) in [("a.txt", read_only), ("b.txt", true)] {
            let call = |id: &str, path: &str| json!({"id": id, "name": "lookup_order", "arguments": {"path": path}});
            let reply =
                json!({"content": null, "tool_calls": [call("c1", "a.txt"), call("c2", second)]});
            let app = App::new(0, vec![reply], |_, _| Answer::Hold);
            let mut tool = declared(&flags);
            tool["parameters"] =
                json!({"type": "object", "properties": {"path": {"type": "string"}}});
            let agent = Agent::new(json!({"tools": [tool]}));
            let session = agent.start(&app, "auto");
            let stream = prompt(&session, "go");
            app.wait_for("lookup_order", if together { 2 } else { 1 });
            std::thread::sleep(Duration::from_millis(100));
            let calls = app.calls.lock().clone();
            assert_eq!(
                calls.len(),
                if together { 2 } else { 1 },
                "{what}, {second}"
            );
            complete(calls[0].0, &json!("one"));
            let calls = app.wait_for("lookup_order", 2);
            complete(calls[1].0, &json!("two"));
            read(&session, &stream, "");
            close(&session["handle"]);
            app.release();
            app.gone();
        }
    }
}

/// A function that never answers holds a cancelled run, in a session or not, for the agreed time and no longer.
#[test]
fn a_function_that_never_answers_lets_a_cancelled_run_end() {
    let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
    let ended = |waited: Duration, history: &str| {
        assert!(waited >= grace, "ended after {waited:?}");
        let limit = grace + Duration::from_secs(8);
        assert!(waited < limit, "ended after {waited:?}");
        assert!(
            history.contains("did not return after cancellation"),
            "{history}"
        );
    };
    let held = || {
        App::new(0, vec![uses("lookup_order", json!({}))], |_, _| {
            Answer::Hold
        })
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let app = held();
            let agent = Agent::new(json!({"tools": [declared(&json!({}))]}));
            let session = agent.start(&app, "auto");
            let stream = prompt(&session, "go");
            app.wait_for("lookup_order", 1);
            let since = std::time::Instant::now();
            data("session.cancel", json!({"handle": session["handle"]}));
            read(&session, &stream, "");
            let result = call("agent.stream.result", json!({"stream": stream}));
            assert_eq!(result["data"]["stop_reason"], "cancelled", "{result}");
            let waited = since.elapsed();
            turn(&session, "and now?", "");
            ended(waited, &app.tool_result(1));
            close(&session["handle"]);
            app.release();
            app.gone();
        });
        scope.spawn(|| {
            let app = held();
            let (run, token) = run_alone(&app, &json!({}));
            app.wait_for("lookup_order", 1);
            let since = std::time::Instant::now();
            token.cancel();
            let result = run.join().unwrap();
            assert_eq!(result["data"]["stop_reason"], "cancelled", "{result}");
            ended(since.elapsed(), &result["data"]["history"].to_string());
            app.release();
        });
    });
}

/// Cancelling a turn tells the app that the call it runs is over; closing the session and the handle
/// in the middle of a call calls nothing afterwards.
#[test]
fn a_cancelled_or_closed_turn_ends_the_call_the_app_runs() {
    for closing in [false, true] {
        let app = App::new(0, vec![uses("lookup_order", json!({}))], |_, _| {
            Answer::Hold
        });
        let agent = Agent::new(json!({"tools": [
            {"name": "lookup_order", "description": "waits", "read_only": true},
        ]}));
        let session = agent.start(&app, "auto");
        app.release();
        let stream = prompt(&session, "go");
        let id = app.wait_for("lookup_order", 1)[0].0;
        if closing {
            close(&session["handle"]);
        } else {
            data("session.cancel", json!({"handle": session["handle"]}));
        }
        let notice = &app.wait_for("__ish_cancel", 1)[0].2;
        assert_eq!(notice["id"], id);
        read(&session, &stream, "");
        let result = call("agent.stream.result", json!({"stream": stream}));
        assert_eq!(result["data"]["stop_reason"], "cancelled", "{result}");
        // The app's late answer is taken and dropped.
        complete(id, &json!("too late"));
        if !closing {
            close(&session["handle"]);
        }
        app.gone();
    }
}

/// Two sessions of one HTTP server have the app's function running at the same time; closing the
/// server gives the functions up.
#[test]
fn an_http_server_serves_the_apps_tool_to_two_sessions_at_once() {
    let app = App::new(
        0,
        vec![
            uses("lookup_order", json!({"order": "one"})),
            uses("lookup_order", json!({"order": "two"})),
        ],
        |_, _| Answer::Hold,
    );
    let agent = Agent::new(json!({"tools": [lookup()]}));
    let server = data(
        "session.serve_http",
        json!({"agent": agent.definition, "agent_host": app.handle(), "options": {"port": 0}}),
    );
    app.release();
    let port = server["port"].as_u64().unwrap() as u16;
    let request = move |path: String, body: Value| {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let body = body.to_string();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        answer
    };
    let clients: Vec<_> = (0..2)
        .map(|_| {
            let created = request("/api/sessions".into(), json!({}));
            let body: Value =
                serde_json::from_str(&created[created.find("\r\n\r\n").unwrap() + 4..]).unwrap();
            let id = body["session_id"]
                .as_str()
                .or_else(|| body["id"].as_str())
                .unwrap_or_else(|| panic!("{created}"))
                .to_string();
            std::thread::spawn(move || {
                request(format!("/api/sessions/{id}/prompt"), json!({"text": "go"}))
            })
        })
        .collect();
    // Both are waiting in the app before either is answered.
    for (id, _, _) in app.wait_for("lookup_order", 2) {
        complete(id, &json!("found"));
    }
    for client in clients {
        let answer = client.join().unwrap();
        assert!(answer.contains("done"), "{answer}");
    }
    close(&server["handle"]);
    app.gone();
}

/// A loaded session calls the functions of the agent that loads it; a call to a function that agent
/// does not have is answered with a result that says so.
#[test]
fn a_loaded_session_calls_the_functions_of_the_agent_that_loads_it() {
    let agent = Agent::new(json!({"tools": [lookup()]}));
    let first = App::new(
        0,
        vec![
            uses("lookup_order", json!({"order": "A1"})),
            json!({"content": "first"}),
        ],
        |_, _| text("from the first app"),
    );
    let session = agent.start(&first, "auto");
    turn(&session, "go", "");
    close(&session["handle"]);
    first.release();
    first.gone();

    let second = App::new(
        0,
        vec![
            uses("lookup_order", json!({"order": "A1"})),
            uses("track_parcel", json!({})),
            json!({"content": "second"}),
        ],
        |_, _| text("from the second app"),
    );
    let mut later = agent.definition.clone();
    later["tools"] = json!([{"name": "track_parcel", "description": "tracks"}]);
    let load = |app: &App| {
        data(
            "session.load",
            json!({"agent": later, "agent_host": app.handle(), "session_id": session["session_id"]}),
        )
    };
    let loaded = load(&second);
    let (_, result) = turn(&loaded, "again", "");
    assert_eq!(result["data"]["content"], "second", "{result}");
    assert!(
        second.tool_result(1).contains("Unknown tool"),
        "{}",
        second.tool_result(1)
    );
    assert!(second.tool_result(2).contains("from the second app"));
    assert_eq!(second.asked(), ["track_parcel"]);
    assert_eq!(first.asked(), ["lookup_order"]);

    // Loaded again while it is live: the same session, with the functions it was opened with.
    let third = App::new(0, Vec::new(), |_, _| text("from the third app"));
    let again = load(&third);
    second
        .script
        .lock()
        .push_back(uses("track_parcel", json!({})));
    let (_, result) = turn(&again, "once more", "");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(second.asked().len(), 2);
    assert!(third.asked().is_empty());
    third.release();
    third.gone();
    close(&loaded["handle"]);
    close(&again["handle"]);
    second.release();
    second.gone();
}

/// A fork is served by the functions of its source, also after the handle they were opened with, the source and
/// the fork it was made from are closed; they are given up once, when the last of the three sessions closes.
#[test]
fn a_fork_keeps_the_functions_of_its_source_until_it_is_closed() {
    let order = |id: &str| uses("lookup_order", json!({ "order": id }));
    let app = App::new(
        0,
        vec![
            order("A1"),
            json!({"content": "source"}),
            order("B2"),
            json!({"content": "fork"}),
            order("C3"),
            json!({"content": "fork of the fork"}),
        ],
        |_, args| text(format!("{} is on its way", args["order"].as_str().unwrap())),
    );
    let agent = Agent::new(json!({"tools": [lookup()], "registered_tools": ["lookup_order"]}));
    let source = agent.start(&app, "auto");
    app.release();
    turn(&source, "go", "");
    let fork = data("session.fork", json!({"handle": source["handle"]}));
    assert_ne!(fork["session_id"], source["session_id"]);
    close(&source["handle"]);
    let (_, result) = turn(&fork, "again", "");
    assert_eq!(result["data"]["content"], "fork", "{result}");
    assert!(app.tool_result(3).contains("B2 is on its way"));
    let second = data("session.fork", json!({"handle": fork["handle"]}));
    close(&fork["handle"]);
    let (_, result) = turn(&second, "once more", "");
    assert_eq!(result["data"]["content"], "fork of the fork", "{result}");
    assert_eq!(app.asked(), ["lookup_order"; 3]);
    assert_eq!(app.closed.load(Ordering::SeqCst), 0);
    close(&second["handle"]);
    app.gone();
}

/// A source that is closed has given its functions up: a fork of it that needs them is refused by name, and one
/// of an agent without functions is opened.
#[test]
fn a_fork_of_a_closed_session_is_refused_when_it_needs_the_apps_functions() {
    let end = |session: &Value| {
        let (_, entry) = super::sessions::session_handle(session).unwrap();
        super::run_on_shared_ffi_runtime_no_enter(async move { entry.session.close().await })
            .unwrap();
    };
    let app = App::new(0, Vec::new(), |_, _| Answer::Json(Value::Null));
    let agent = Agent::new(json!({"tools": [lookup()], "registered_tools": ["lookup_order"]}));
    let source = agent.start(&app, "auto");
    app.release();
    end(&source);
    app.gone();
    let refused = call("session.fork", json!({"handle": source["handle"]}));
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("registered_tools"), "{error}");
    close(&source["handle"]);

    let plain = Agent::new(json!({}));
    let source = data("session.start", json!({ "agent": plain.definition }));
    end(&source);
    let fork = data("session.fork", json!({"handle": source["handle"]}));
    assert_ne!(fork["session_id"], source["session_id"]);
    close(&source["handle"]);
    close(&fork["handle"]);
}

/// What no session can serve is refused by name by every operation that opens one, and nothing is kept
/// of the refused call.
#[test]
fn what_a_session_cannot_serve_is_refused_by_name() {
    let refused = |member: &str, members: Value, functions: bool| {
        let agent = Agent::new(members);
        for op in [
            "session.start",
            "session.load",
            "session.serve_acp",
            "session.serve_http",
        ] {
            // Each open names functions of its own: a refused one releases them.
            let app = functions.then(|| App::new(0, Vec::new(), |_, _| text("")));
            let mut request = json!({"agent": agent.definition, "agent_host": app.as_ref().map(|app| app.handle())});
            if op == "session.load" {
                request["session_id"] = json!("x");
            }
            let out = call(op, request);
            assert_eq!(out["code"], "invalid_argument", "{op}: {out}");
            assert!(out["error"].as_str().unwrap().contains(member), "{out}");
            if let Some(app) = app {
                app.gone();
            }
        }
    };
    let app = App::new(0, Vec::new(), |_, _| text(""));
    let hooks = json!({"host_persistence": {"hooks": ["load_history"]}});
    refused("persistence_hooks", hooks, true);
    refused(
        "speculative_draft_model",
        json!({"speculative_draft_model": {"host": true}}),
        true,
    );
    // Without the functions of the host there is nobody to call.
    refused("lookup_order", json!({"tools": [lookup()]}), false);
    refused("workflows", json!({"workflows": [{"name": "w"}]}), false);
    refused(
        "host_subagents",
        json!({"host_subagents": [{"name": "s", "description": "s"}]}),
        false,
    );
    // An empty member asks for nothing: what is wrong with one of another shape than the member's is that shape, in
    // the words a run has for it, and not that a session cannot serve it.
    for member in [
        "workflows",
        "registered_tools",
        "host_subagents",
        "host_persistence",
    ] {
        for empty in [json!({}), json!([]), json!(null)] {
            let agent = Agent::new(json!({member: empty}));
            let out = call("session.start", json!({"agent": agent.definition}));
            if out["ok"] == true {
                data("handle.close", json!({"handle": out["data"]["handle"]}));
            }
            match super::request_walk::request(
                "agent.run",
                &json!({member: empty, "user_prompt": "hi"}).to_string(),
            ) {
                Ok(_) => assert!(!out.to_string().contains(member), "{member}: {out}"),
                Err(run) => {
                    let run = crate::ffi::error_envelope(run);
                    assert_eq!(out["error"], run["error"], "{member} {empty}");
                    assert_eq!(out["code"], run["code"], "{member} {empty}");
                }
            }
        }
    }
    app.release();
    app.gone();
    let unknown = call(
        "session.start",
        json!({"agent": {"name": "x"}, "agent_host": app.handle()}),
    );
    assert_eq!(unknown["code"], "invalid_argument", "{unknown}");

    // An open that is refused keeps nothing and says nothing to the host.
    let app = Arc::new(App {
        handle: Mutex::default(),
        serve: Box::new(|_, _| Answer::Hold),
        script: Mutex::default(),
        calls: Mutex::default(),
        model_requests: Mutex::default(),
        closed: AtomicUsize::new(0),
        late: AtomicUsize::new(0),
    });
    let both = opened(&app, MODEL | 64);
    assert_eq!(both["code"], "invalid_argument", "{both}");
    assert_eq!(app.closed.load(Ordering::SeqCst), 0);
}

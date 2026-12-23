//! The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK
//! (`Agent::start_session`, `load_session`, `serve_http`, `serve_acp`). The member `session` of a case says what the agent has, what its
//! model answers and how the session is driven; every runner reports the same observation.

use crate::host::{to_json, InvokeError};
use ish_harness::errors::Error;
use ish_harness::types::{
    AgentSessionOptions, HostModelRequest, ModelResponse, SessionHttpServerOptions,
    SessionServeHttpRequest, SessionStartRequest, ToolCall,
};
use ish_harness::{
    Agent, AgentRunResponse, AgentSession, Cancellation, Persistence, PersistenceOptions,
    StreamEvent, Subagent, Tool,
};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

/// The longest any wait takes before the case fails.
const WAIT: Duration = Duration::from_secs(30);
/// Set in the child process that serves the agent of a case over the Agent Client Protocol.
pub const ACP_CHILD: &str = "ISH_CONFORMANCE_ACP_CHILD";

type Case<T> = Result<T, InvokeError>;

/// A count that is waited for: `reached` returns once it is at least the number asked for, or after `WAIT`.
#[derive(Default)]
struct Latch {
    count: Mutex<usize>,
    changed: Condvar,
}

impl Latch {
    fn arrive(&self) {
        *self.count.lock().unwrap() += 1;
        self.changed.notify_all();
    }

    fn reached(&self, wanted: usize) -> bool {
        let count = self.count.lock().unwrap();
        let waited = self
            .changed
            .wait_timeout_while(count, WAIT, |count| *count < wanted);
        *waited.unwrap().0 >= wanted
    }
}

/// What the functions of one agent saw.
#[derive(Default)]
struct Seen {
    calls: Vec<String>,
    events: Vec<Value>,
    policy: Vec<Value>,
    requests: Vec<HostModelRequest>,
}

/// The functions of one agent and what they saw.
struct Observed {
    spec: Value,
    seen: Mutex<Seen>,
    started: Latch,
    cancelled: Latch,
    meeting: Latch,
}

fn host_failure(message: impl Into<String>) -> Error {
    Error::new(message, None, Map::new(), None)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

impl Observed {
    fn new(spec: &Value) -> Arc<Self> {
        Arc::new(Self {
            spec: spec.clone(),
            seen: Mutex::default(),
            started: Latch::default(),
            cancelled: Latch::default(),
            meeting: Latch::default(),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.seen.lock().unwrap().calls.clone()
    }

    fn call(
        &self,
        name: &str,
        behaviour: &str,
        arguments: &Map<String, Value>,
        cancellation: &Cancellation,
    ) -> Result<String, Error> {
        let given = arguments.get("order").or_else(|| arguments.get("prompt"));
        let given = given.and_then(Value::as_str).unwrap_or_default();
        self.seen
            .lock()
            .unwrap()
            .calls
            .push(format!("{name} {given}"));
        match behaviour {
            // returns only while the other session's call is in flight too
            "meet" => {
                self.meeting.arrive();
                if !self.meeting.reached(2) {
                    return Err(host_failure("the other call never came"));
                }
            }
            "wait_for_cancel" => {
                self.started.arrive();
                if cancellation.wait(Some(WAIT.as_secs_f64()))? {
                    self.cancelled.arrive();
                }
            }
            _ => {}
        }
        Ok(format!("{name} handled {given}"))
    }

    /// The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers.
    fn model(&self, request: HostModelRequest) -> Result<ModelResponse, Error> {
        let messages = serde_json::to_string(&request.messages)?;
        self.seen.lock().unwrap().requests.push(request);
        let entry = items(&self.spec["model"])
            .iter()
            .find(|entry| {
                messages.contains(text(&entry["match"]))
                    && messages.contains(text(&entry["requires"]))
            })
            .ok_or_else(|| host_failure("no model entry matches"))?;
        let calls = items(&entry["tool_calls"]).iter().map(|call| {
            ToolCall::new()
                .id(text(&call["id"]))
                .name(text(&call["name"]))
                .arguments(call["arguments"].as_object().cloned().unwrap_or_default())
        });
        let answer = ModelResponse::new().tool_calls(calls);
        Ok(match entry["content"].as_str() {
            Some(content) => answer.content(content),
            None => answer,
        })
    }

    fn decide(&self, request: &Value) -> Value {
        self.seen.lock().unwrap().policy.push(json!({
            "action": request["action"], "target_tool": request["target_tool"], "payload": request["payload"],
        }));
        let denied = items(&self.spec["policy_denies"]).contains(&request["payload"]);
        json!({"allowed": !denied, "reason": "denied by the policy"})
    }

    fn event(&self, event: &StreamEvent) -> Result<(), Error> {
        let members = event.data.as_object().map(|data| {
            let mut names: Vec<String> = data.keys().cloned().collect();
            names.sort();
            names
        });
        self.seen
            .lock()
            .unwrap()
            .events
            .push(json!({"type": event.event_type, "members": members}));
        if self.spec["on_event"] == "fail" {
            return Err(host_failure("the event function failed"));
        }
        Ok(())
    }

    fn tools(self: &Arc<Self>, tools: &Value) -> Vec<Tool> {
        items(tools)
            .iter()
            .map(|item| {
                let (this, name) = (self.clone(), text(&item["name"]).to_string());
                let behaviour = text(&item["behaviour"]).to_string();
                let tool = Tool::new(
                    text(&item["name"]),
                    text(&item["description"]),
                    "order: string",
                    move |arguments, cancellation| {
                        this.call(&name, &behaviour, &arguments, &cancellation)
                    },
                );
                let tool = tool.requires_approval(item["requires_approval"] == true);
                match item["read_only"].as_bool() {
                    Some(read_only) => tool.read_only(read_only),
                    None => tool,
                }
            })
            .collect()
    }

    /// The agent of the case, built from public values only.
    fn agent(self: &Arc<Self>, store: Option<&Persistence>, tools: &Value) -> Agent {
        let spec = &self.spec;
        let subagents = items(&spec["subagents"]).iter().map(|item| {
            let (this, name) = (self.clone(), text(&item["name"]).to_string());
            Subagent::new(
                text(&item["name"]),
                text(&item["description"]),
                move |arguments, cancellation| this.call(&name, "", &arguments, &cancellation),
            )
        });
        let mut agent = Agent::new()
            .name("clerk")
            .instructions("Answer briefly.")
            .tools(self.tools(tools))
            .workflows(self.tools(&spec["workflows"]))
            .subagents(subagents);
        if let Some(store) = store {
            agent = agent.persistence(store);
        }
        if spec["model"].is_null() {
            agent = agent.model_config(json!({
                "provider": "openai_chat", "name": "gpt-4.1", "api_key": "conformance-test-key",
                "base_url": std::env::var("ISH_CONFORMANCE_MOCK_URL").unwrap_or_default(),
            }));
        } else {
            let this = self.clone();
            agent = agent.model_handler(move |request, _chunks| this.model(request));
        }
        if !spec["policy_denies"].is_null() {
            let this = self.clone();
            agent = agent
                .policy_handler(move |request| Ok(this.decide(&request)))
                .sanitize_literal_arguments(true);
        }
        if !spec["on_event"].is_null() {
            let this = self.clone();
            agent = agent.on_event(move |event| this.event(&event));
        }
        if spec["persistence_hooks"] == true {
            // the crate exports no name for a hook's function type: a tool's function is one
            let hook = Tool::new("start_trace", "", "", |_, _| Ok(Value::Null));
            agent =
                agent.persistence_hooks(hook.function().map(|run| ("start_trace", run.clone())));
        }
        agent
    }

    /// What the functions saw: the calls in order, the policy requests, the tools offered with the first model request and the tool
    /// results the last one carried.
    fn report(&self) -> Case<Value> {
        let seen = self.seen.lock().unwrap();
        let mut offered: Vec<&str> = seen.requests.first().map_or_else(Vec::new, |request| {
            let names = request.tools.iter();
            names.map(|tool| text(&tool["function"]["name"])).collect()
        });
        offered.sort_unstable();
        let mut results = Vec::new();
        for message in seen.requests.last().iter().flat_map(|last| &last.messages) {
            if message.role == "tool" {
                let content = to_json(&message.content)?;
                let parts = items(&content).iter();
                results.push(parts.map(|part| text(&part["text"])).collect::<String>());
            }
        }
        let event_types: Vec<&Value> = seen.events.iter().map(|event| &event["type"]).collect();
        Ok(json!({
            "calls": seen.calls, "policy": seen.policy, "offered": offered, "tool_results": results, "event_types": event_types,
        }))
    }
}

/// The answer of a run or a turn, or the code of the error it ended with.
fn outcome(answer: Result<AgentRunResponse, Error>) -> Value {
    match answer {
        Ok(answer) => json!({"content": answer.content, "stop_reason": answer.stop_reason}),
        Err(error) => json!({"code": error.code()}),
    }
}

/// `report` with the members of `more` added.
fn with(mut report: Value, more: Value) -> Value {
    if let (Some(report), Value::Object(more)) = (report.as_object_mut(), more) {
        report.extend(more);
    }
    report
}

/// The turns of one session: the answers left for its permission requests and the requests it got.
struct Turns<'a> {
    observed: &'a Observed,
    session: &'a AgentSession,
    answers: VecDeque<Value>,
    permissions: Vec<Value>,
}

impl<'a> Turns<'a> {
    fn new(observed: &'a Observed, session: &'a AgentSession) -> Self {
        Self {
            observed,
            session,
            answers: items(&observed.spec["answers"]).iter().cloned().collect(),
            permissions: Vec::new(),
        }
    }

    /// One turn read to its end; each permission request is recorded and gets the next answer. With `cancel`, the turn is cancelled while
    /// its function runs.
    fn turn(&mut self, prompt: &Value, cancel: bool) -> Case<Value> {
        let stream = self.session.prompt(text(prompt))?;
        while let Some(event) = stream.next()? {
            if event.event_type == "permission_requested" {
                let data = &event.data;
                let options = items(&data["options"]).iter();
                let options: Vec<&Value> = options.map(|option| &option["option_id"]).collect();
                self.permissions.push(json!({
                    "tool": data["tool"], "arguments": data["arguments"], "calls_before": self.observed.calls(), "options": options,
                }));
                let answer = self.answers.pop_front().ok_or_else(|| {
                    InvokeError::new("the case has no answer left for a permission request")
                })?;
                self.session
                    .answer_permission(text(&data["request_id"]), text(&answer))?;
            }
            if cancel && event.event_type == "tool_start" {
                if !self.observed.started.reached(1) {
                    return Err(InvokeError::new("the function never started"));
                }
                self.session.cancel()?;
            }
        }
        Ok(outcome(stream.result()))
    }

    /// The prompts one after the other; with `cancel_first` the first turn is cancelled while its function runs.
    fn all(&mut self, prompts: &Value, cancel_first: bool) -> Case<Vec<Value>> {
        let prompts = items(prompts).iter().enumerate();
        prompts
            .map(|(index, prompt)| self.turn(prompt, cancel_first && index == 0))
            .collect()
    }
}

/// The options of the case's session: the ones it gives, none by default.
fn session_options(spec: &Value) -> SessionStartRequest {
    let mut options = AgentSessionOptions::new();
    if let Some(mode) = spec["mode"].as_str() {
        options = options.mode(mode);
    }
    if let Some(interactive) = spec["interactive"].as_bool() {
        options = options.interactive(interactive);
    }
    SessionStartRequest::new().options(options)
}

/// Every prompt as a turn of one session.
fn drive_session(spec: &Value, store: &Persistence) -> Case<Value> {
    let observed = Observed::new(spec);
    let session = observed
        .agent(Some(store), &spec["tools"])
        .start_session_with(session_options(spec))?;
    let mut turns = Turns::new(&observed, &session);
    let answered = turns.all(&spec["prompts"], false);
    let permissions = std::mem::take(&mut turns.permissions);
    session.close()?;
    let answered = answered?;
    let mut out = with(
        observed.report()?,
        json!({"turns": answered, "permissions": permissions, "function_cancelled": false}),
    );
    if spec["as_in_run"] == true {
        // the same agent and prompts through `run`: the same outcome, functions, policy requests and events
        let run = Observed::new(spec);
        let agent = run.agent(None, &spec["tools"]);
        let runs: Vec<Value> = items(&spec["prompts"])
            .iter()
            .map(|prompt| outcome(agent.run(text(prompt))))
            .collect();
        let (run, seen) = (run.seen.lock().unwrap(), observed.seen.lock().unwrap());
        out["as_in_run"] = json!({
            "turns": runs == answered, "calls": run.calls == seen.calls, "policy": run.policy == seen.policy,
            "events": run.events == seen.events,
        });
    }
    Ok(out)
}

/// The first prompt is cancelled while its function runs; the session then answers the others.
fn drive_cancel(spec: &Value, store: &Persistence) -> Case<Value> {
    let observed = Observed::new(spec);
    let session = observed
        .agent(Some(store), &spec["tools"])
        .start_session()?;
    let answered = Turns::new(&observed, &session).all(&spec["prompts"], true);
    let cancelled =
        answered.is_ok() && !observed.calls().is_empty() && observed.cancelled.reached(1);
    session.close()?;
    let mut out = with(
        observed.report()?,
        json!({"turns": answered?, "permissions": [], "function_cancelled": cancelled}),
    );
    // Whether the abandoned call's late result or Rust's note about it is in the history is a race the case does not decide.
    if let Some(report) = out.as_object_mut() {
        report.remove("tool_results");
    }
    Ok(out)
}

/// One agent, one session per prompt, both turns at once.
fn drive_two_sessions(spec: &Value, store: &Persistence) -> Case<Value> {
    let observed = Observed::new(spec);
    let agent = observed.agent(Some(store), &spec["tools"]);
    let prompts = items(&spec["prompts"]);
    let mut sessions = Vec::new();
    for _ in prompts {
        sessions.push(agent.start_session()?);
    }
    let turns = std::thread::scope(|scope| {
        let running: Vec<_> = sessions
            .iter()
            .zip(prompts)
            .map(|(session, prompt)| {
                let observed = &observed;
                scope.spawn(move || Turns::new(observed, session).turn(prompt, false))
            })
            .collect();
        let turns = running.into_iter().map(|turn| turn.join().expect("a turn"));
        turns.collect::<Case<Vec<Value>>>()
    })?;
    for session in &sessions {
        session.close()?;
    }
    let mut calls = observed.calls();
    calls.sort();
    Ok(json!({"turns": turns, "calls": calls}))
}

/// A session started by the first of `agents` (each a list of tools) and loaded by every later one from the store reopened on the same
/// file; one prompt per agent.
fn drive_load(spec: &Value, store: &Persistence, path: &str) -> Case<Value> {
    let (mut turns, mut permissions, mut ids) = (Vec::new(), Vec::new(), Vec::<String>::new());
    let (mut calls, mut offered, mut results) = (Vec::new(), Vec::new(), Value::Null);
    let mut answers: VecDeque<Value> = items(&spec["answers"]).iter().cloned().collect();
    for (index, tools) in items(&spec["agents"]).iter().enumerate() {
        let observed = Observed::new(spec);
        let (opened, session) = match ids.first() {
            None => {
                let agent = observed.agent(Some(store), tools);
                (
                    store.clone(),
                    agent.start_session_with(session_options(spec))?,
                )
            }
            Some(id) => {
                let reopened = Persistence::new(PersistenceOptions::new().path(path))?;
                let agent = observed.agent(Some(&reopened), tools);
                (reopened, agent.load_session(id)?)
            }
        };
        ids.push(session.id()?);
        let mut driven = Turns::new(&observed, &session);
        driven.answers = std::mem::take(&mut answers);
        turns.push(driven.turn(&spec["prompts"][index], false)?);
        answers = driven.answers;
        permissions.extend(driven.permissions);
        session.close()?;
        opened.close()?;
        let mut report = observed.report()?;
        calls.push(report["calls"].take());
        offered.push(report["offered"].take());
        results = report["tool_results"].take();
    }
    let same = ids.iter().all(|id| *id == ids[0]);
    Ok(json!({
        "turns": turns, "permissions": permissions, "same_session": same, "calls": calls, "offered": offered, "tool_results": results,
    }))
}

/// The session API of `serve_http`, driven by a plain HTTP client.
fn drive_http(spec: &Value, store: &Persistence) -> Case<Value> {
    let observed = Observed::new(spec);
    let options = SessionHttpServerOptions::new()
        .port(0)
        .auth_token("conformance");
    let server = observed
        .agent(Some(store), &spec["tools"])
        .serve_http_with(SessionServeHttpRequest::new().options(options))?;
    let address = server.address()?;
    let base = format!("http://{}:{}/api/sessions", address.host, address.port);
    let exchanged = http_turn(&base, &spec["prompts"][0]);
    server.close()?;
    let (status, reply) = exchanged.map_err(|error| InvokeError::new(error.to_string()))?;
    let (mut results, mut answer, mut stop_reason) = (Vec::new(), String::new(), Vec::new());
    for line in reply.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let event: Value =
            serde_json::from_str(data).map_err(|error| InvokeError::new(error.to_string()))?;
        let payload = &event["payload"];
        match text(&event["kind"]) {
            "tool_end" => results.push(json!({"name": payload["name"], "status": payload["status"], "result": payload["result"]})),
            "token" => answer.push_str(text(&payload["text"])),
            "turn_end" => stop_reason.push(payload["stop_reason"].clone()),
            _ => {}
        }
    }
    Ok(json!({
        "status": status, "calls": observed.calls(), "tool_results": results, "text": answer, "stop_reason": stop_reason,
    }))
}

/// Creates a session and prompts it: the two statuses and the event stream of the reply.
fn http_turn(base: &str, prompt: &Value) -> Result<([u16; 2], String), reqwest::Error> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()?;
    let post = |url: String, body: Value| {
        let request = client.post(url).bearer_auth("conformance").json(&body);
        request.send()
    };
    let created = post(base.to_string(), json!({}))?;
    let created_status = created.status().as_u16();
    let session: Value = created.json()?;
    let reply = post(
        format!("{base}/{}/prompt", text(&session["session_id"])),
        json!({"text": prompt}),
    )?;
    Ok(([created_status, reply.status().as_u16()], reply.text()?))
}

/// The child process of `drive_acp`: the agent of the case, served on standard input and output until the client closes them.
pub fn acp_child(case: &Value) -> Case<()> {
    let spec = &case["session"];
    Observed::new(spec)
        .agent(None, &spec["tools"])
        .serve_acp()?;
    Ok(())
}

/// A client of the Agent Client Protocol over a child process's standard input and output, one JSON-RPC message per line.
struct AcpClient {
    child: Arc<Mutex<Child>>,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
    updates: Vec<Value>,
    /// Dropped when the exchange is over; until then a child that never answers is killed after twice `WAIT`, which ends the reads.
    done: mpsc::Sender<()>,
}

impl AcpClient {
    fn start() -> std::io::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .env(ACP_CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().expect("a piped input");
        let output = BufReader::new(child.stdout.take().expect("a piped output"));
        let child = Arc::new(Mutex::new(child));
        let (done, over) = mpsc::channel::<()>();
        let watched = child.clone();
        std::thread::spawn(move || {
            if over.recv_timeout(2 * WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = watched.lock().unwrap().kill();
            }
        });
        Ok(Self {
            child,
            input,
            output,
            next_id: 0,
            updates: Vec::new(),
            done,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> std::io::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.input, "{message}")?;
        loop {
            let mut line = String::new();
            if self.output.read_line(&mut line)? == 0 {
                return Err(std::io::Error::other(format!(
                    "the ACP server ended before it answered {method}"
                )));
            }
            let message: Value = serde_json::from_str(&line)?;
            if message["method"] == "session/update" {
                self.updates.push(message["params"]["update"].clone());
            } else if message["id"] == id && message["method"].is_null() {
                return Ok(message);
            }
        }
    }

    /// Closes the child's input and waits for the end of its output, then for its exit code.
    fn close(mut self) -> std::io::Result<(Vec<Value>, Option<i32>)> {
        drop(self.input);
        std::io::copy(&mut self.output, &mut std::io::sink())?;
        let status = self.child.lock().unwrap().wait()?;
        drop(self.done);
        Ok((self.updates, status.code()))
    }
}

fn drive_acp(spec: &Value, folder: &str) -> std::io::Result<Value> {
    let mut client = AcpClient::start()?;
    let initialized = client.request(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )?;
    let created = client.request("session/new", json!({"cwd": folder, "mcpServers": []}))?;
    let answered = client.request(
        "session/prompt",
        json!({"sessionId": created["result"]["sessionId"], "prompt": [{"type": "text", "text": spec["prompts"][0]}]}),
    )?;
    let (updates, exit_code) = client.close()?;
    let of = |kind: &'static str| {
        let updates = updates.iter();
        updates.filter(move |update| update["sessionUpdate"] == kind)
    };
    let results: Vec<Value> = of("tool_call_update")
        .map(|update| json!({"status": update["status"], "result": update["rawOutput"]}))
        .collect();
    let answer: String = of("agent_message_chunk")
        .map(|update| text(&update["content"]["text"]))
        .collect();
    Ok(json!({
        "protocol_version": initialized["result"]["protocolVersion"], "tool_results": results, "text": answer,
        "stop_reason": answered["result"]["stopReason"], "error": answered["error"]["message"], "exit_code": exit_code,
    }))
}

/// The observation of a `session_functions` case; an agent the SDK or Rust refuses gives the refusal's code and whether it names the member.
pub fn results(case: &Value) -> Case<Value> {
    let (spec, folder) = (&case["session"], text(&case["storage_path"]));
    let io_failed = |error: std::io::Error| InvokeError::new(error.to_string());
    std::fs::create_dir_all(folder).map_err(io_failed)?;
    if spec["drive"] == "acp" {
        return drive_acp(spec, folder).map_err(io_failed);
    }
    let path = Path::new(folder).join("sessions.db").display().to_string();
    let store = Persistence::new(PersistenceOptions::new().path(&path))?;
    let driven = match text(&spec["drive"]) {
        "two_sessions" => drive_two_sessions(spec, &store),
        "load" => drive_load(spec, &store, &path),
        "http" => drive_http(spec, &store),
        "cancel" => drive_cancel(spec, &store),
        _ => drive_session(spec, &store),
    };
    store.close()?;
    match driven {
        Err(InvokeError {
            message,
            code: Some(code),
            ..
        }) => {
            let named = ["persistence_hooks", "host_persistence"];
            Ok(
                json!({"refused": code, "names_the_member": named.iter().any(|name| message.contains(name))}),
            )
        }
        other => other,
    }
}

//! The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK
//! (`Agent::start_session`, `load_session`; `serve_http` and `serve_acp` with them are the case kind `session_entries`). The member `session` of a case says what the agent has, what its
//! model answers and how the session is driven; every runner reports the same observation.

use crate::host::{self, to_json, InvokeError};
use ish_harness::errors::Error;
use ish_harness::types::{
    AgentSessionOptions, AsyncFleetDrainRequest, ChatMessage, HostModelRequest, ModelResponse,
    SessionLoadRequest, SessionStartRequest, ToolCall,
};
use ish_harness::{
    Agent, AgentRunResponse, AgentSession, Cancellation, Fleet, FleetOptions, Persistence,
    PersistenceOptions, Sandbox, SandboxOptions, SecretMasker, SecretMaskerOptions, StreamEvent,
    Subagent, Tool,
};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// The longest any wait takes before the case fails.
const WAIT: Duration = Duration::from_secs(30);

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

/// What a function of the case does; `answer` when it names none.
const BEHAVIOURS: [&str; 7] = [
    "",
    "answer",
    "meet",
    "wait_for_cancel",
    "throw",
    "call_session",
    "hold",
];

/// What the functions of one agent saw.
#[derive(Default)]
struct Seen {
    calls: Vec<String>,
    events: Vec<Value>,
    policy: Vec<Value>,
    requests: Vec<HostModelRequest>,
    session_calls: Vec<Value>,
}

/// The functions of one agent and what they saw.
pub struct Observed {
    spec: Value,
    seen: Mutex<Seen>,
    /// The session the function of `call_session` calls.
    session: Mutex<Option<AgentSession>>,
    /// What stands for the case's `secret` wherever the model can see it.
    token: Mutex<String>,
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

/// The beginning the message of a refusal has to have; a case that states none for a refusal is an error, not a match.
fn refusal(stated: &Value) -> Case<&str> {
    stated["refusal"]
        .as_str()
        .ok_or_else(|| InvokeError::new("the case states no refusal for a refused session"))
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

impl Observed {
    pub fn new(spec: &Value) -> Arc<Self> {
        Arc::new(Self {
            spec: spec.clone(),
            seen: Mutex::default(),
            session: Mutex::default(),
            token: Mutex::default(),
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
        item: &Value,
        arguments: &Map<String, Value>,
        cancellation: &Cancellation,
    ) -> Result<String, Error> {
        let name = text(&item["name"]);
        let given = arguments.get("order").or_else(|| arguments.get("prompt"));
        let given = given.and_then(Value::as_str).unwrap_or_default();
        self.seen
            .lock()
            .unwrap()
            .calls
            .push(format!("{name} {given}"));
        let calls_file = self.spec["calls_file"].as_str(); // a session_entries case: run.py reads the calls there
        if let Some(path) = calls_file {
            let mut open = std::fs::OpenOptions::new();
            let noted = open.create(true).append(true).open(path);
            noted
                .and_then(|mut file| file.write_all(format!("{name} {given}\n").as_bytes()))
                .map_err(|error| host_failure(error.to_string()))?;
        }
        match text(&item["behaviour"]) {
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
            // outlasts the cancellation of its call, until run.py lets it go
            "hold" => {
                if !cancellation.wait(Some(WAIT.as_secs_f64()))? {
                    return Err(host_failure("the call was never cancelled"));
                }
                let release = format!("{}.release", calls_file.unwrap_or_default());
                let deadline = std::time::Instant::now() + WAIT;
                while !Path::new(&release).exists() {
                    if std::time::Instant::now() > deadline {
                        return Err(host_failure("the call was never released"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            "throw" => return Err(host_failure(format!("{name} failed on {given}"))),
            "call_session" => {
                let session = self.session.lock().unwrap().clone();
                let session = session.ok_or_else(|| host_failure("the case has no session"))?;
                for call in items(&item["session_calls"]) {
                    let answer = call_session(&session, call)?;
                    self.seen.lock().unwrap().session_calls.push(answer);
                }
            }
            _ => {}
        }
        let result = item["result"].as_str().map(str::to_string);
        Ok(result.unwrap_or_else(|| format!("{name} handled {given}")))
    }

    /// The arguments of a model's call; `$secret` is the token of the case's secret.
    fn given(&self, arguments: &Value) -> Map<String, Value> {
        let mut given = arguments.as_object().cloned().unwrap_or_default();
        for value in given.values_mut().filter(|value| *value == "$secret") {
            *value = json!(*self.token.lock().unwrap());
        }
        given
    }

    /// The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers.
    pub fn model(&self, request: HostModelRequest) -> Result<ModelResponse, Error> {
        let messages = serde_json::to_string(&request.messages)?;
        self.seen.lock().unwrap().requests.push(request);
        let entry = items(&self.spec["model"])
            .iter()
            .find(|entry| {
                messages.contains(text(&entry["match"]))
                    && messages.contains(text(&entry["requires"]))
            })
            .ok_or_else(|| host_failure("no model entry matches"))?;
        if let Some(failure) = entry["throw"].as_str() {
            return Err(host_failure(failure));
        }
        let calls = items(&entry["tool_calls"]).iter().map(|call| {
            ToolCall::new()
                .id(text(&call["id"]))
                .name(text(&call["name"]))
                .arguments(self.given(&call["arguments"]))
        });
        let mut answer = ModelResponse::new().tool_calls(calls);
        if let Some(tokens) = entry["prompt_tokens"].as_i64() {
            answer = answer.prompt_tokens(tokens);
        }
        Ok(match entry["content"].as_str() {
            Some(content) => answer.content(content),
            None => answer,
        })
    }

    fn decide(&self, request: &Value) -> Result<Value, Error> {
        self.seen.lock().unwrap().policy.push(json!({
            "action": request["action"], "target_tool": request["target_tool"], "payload": request["payload"],
        }));
        if let Some(failure) = self.spec["policy_throws"].as_str() {
            return Err(host_failure(failure));
        }
        let denied = items(&self.spec["policy_denies"]).contains(&request["payload"]);
        Ok(json!({"allowed": !denied, "reason": "denied by the policy"}))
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

    /// The function of a tool or subagent of the case.
    fn function(
        self: &Arc<Self>,
        item: &Value,
    ) -> impl Fn(Map<String, Value>, Cancellation) -> Result<String, Error> {
        let behaviour = text(&item["behaviour"]);
        assert!(
            BEHAVIOURS.contains(&behaviour),
            "unknown behaviour '{behaviour}' of {}",
            item["name"]
        );
        let (this, item) = (self.clone(), item.clone());
        move |arguments, cancellation| this.call(&item, &arguments, &cancellation)
    }

    pub fn tools(self: &Arc<Self>, tools: &Value) -> Vec<Tool> {
        items(tools)
            .iter()
            .map(|item| {
                let function = self.function(item);
                let tool = Tool::new(
                    text(&item["name"]),
                    text(&item["description"]),
                    "order: string",
                    function,
                );
                let mut tool = tool.requires_approval(item["requires_approval"] == true);
                if let Some(read_only) = item["read_only"].as_bool() {
                    tool = tool.read_only(read_only);
                }
                if let Some(mutates) = item["mutates"].as_bool() {
                    tool = tool.mutates(mutates);
                }
                if let Some(limit) = item["max_result_chars"].as_i64() {
                    tool = tool.max_result_chars(limit);
                }
                if item["secret_inputs"].is_array() {
                    tool = tool.secret_inputs(items(&item["secret_inputs"]).iter().map(text));
                }
                tool
            })
            .collect()
    }

    /// The agent of the case, built from public values only.
    fn agent(self: &Arc<Self>, store: Option<&Persistence>, tools: &Value) -> Agent {
        let spec = &self.spec;
        let subagents = items(&spec["subagents"]).iter().map(|item| {
            let function = self.function(item);
            Subagent::new(text(&item["name"]), text(&item["description"]), function)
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
        if !spec["policy_denies"].is_null() || !spec["policy_throws"].is_null() {
            let this = self.clone();
            agent = agent
                .policy_handler(move |request| this.decide(&request))
                .sanitize_literal_arguments(true);
        }
        if !spec["on_event"].is_null() {
            let this = self.clone();
            agent = agent.on_event(move |event| this.event(&event));
        }
        if let Some(limit) = spec["max_tool_result_chars"].as_i64() {
            agent = agent.max_tool_result_chars(limit);
        }
        // tools Rust runs itself, as descriptors
        if let Some(tools) = spec["operation_tools"].as_array() {
            agent = agent.context_tools(tools.iter().cloned());
        }
        if spec["persistence_hooks"] == true {
            // the crate exports no name for a hook's function type: a tool's function is one
            let hook = Tool::new("start_trace", "", "", |_, _| Ok(Value::Null));
            agent =
                agent.persistence_hooks(hook.function().map(|run| ("start_trace", run.clone())));
        }
        agent
    }

    /// The tool results of its own turn (after the last user message) each model request carried.
    fn results_read(&self) -> Case<Vec<Vec<String>>> {
        let seen = self.seen.lock().unwrap();
        let requests = seen.requests.iter().map(|request| {
            let last = request.messages.iter().rposition(|m| m.role == "user");
            tool_results(&request.messages[last.unwrap_or(0)..])
        });
        requests.collect()
    }

    /// What the functions saw: the calls in order, the policy requests, the tools offered with the first model request, the tool
    /// results the last one carried, and what the session answered a function that called it.
    fn report(&self) -> Case<Value> {
        let seen = self.seen.lock().unwrap();
        let mut offered: Vec<&str> = seen.requests.first().map_or_else(Vec::new, |request| {
            let names = request.tools.iter();
            names.map(|tool| text(&tool["function"]["name"])).collect()
        });
        offered.sort_unstable();
        let last = seen.requests.last();
        let results = last.map_or(Ok(Vec::new()), |last| tool_results(&last.messages))?;
        let event_types: Vec<&Value> = seen.events.iter().map(|event| &event["type"]).collect();
        Ok(json!({
            "calls": seen.calls, "policy": seen.policy, "offered": offered, "tool_results": results, "event_types": event_types,
            "session_calls": seen.session_calls,
        }))
    }
}

/// The text of every tool result among the messages.
fn tool_results(messages: &[ChatMessage]) -> Case<Vec<String>> {
    let results = messages.iter().filter(|message| message.role == "tool");
    results
        .map(|message| {
            let content = to_json(&message.content)?;
            let parts = items(&content).iter();
            Ok(parts.map(|part| text(&part["text"])).collect())
        })
        .collect()
}

/// What the session answers one call of a function that runs in its turn: a value, or the code of the error.
fn call_session(session: &AgentSession, call: &Value) -> Result<Value, Error> {
    let answered = match text(&call["call"]) {
        "config" => session.config().map(|options| {
            let options = options.iter();
            let options = options.map(|option| json!({"key": option.key, "value": option.value}));
            json!({"config": options.collect::<Vec<_>>()})
        }),
        "set_mode" => session
            .set_mode(text(&call["mode"]))
            .map(|mode| json!({"mode": mode})),
        "prompt" => session
            .prompt(text(&call["text"]))
            .map(|_| json!({"prompt": "started"})),
        other => return Err(host_failure(format!("unknown session call '{other}'"))),
    };
    Ok(answered.unwrap_or_else(|error| json!({"code": error.code()})))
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

/// What stops a running turn: a cancel or a close of its session.
type Stop = fn(&AgentSession) -> Result<(), Error>;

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

    /// One turn read to its end; each permission request is recorded and gets the next answer. A given `stop` is called
    /// while its function runs.
    fn turn(&mut self, prompt: &Value, stop: Option<Stop>) -> Case<Value> {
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
            if let Some(stop) = stop.filter(|_| event.event_type == "tool_start") {
                if !self.observed.started.reached(1) {
                    return Err(InvokeError::new("the function never started"));
                }
                stop(self.session)?;
            }
        }
        Ok(outcome(stream.result()))
    }

    /// The prompts one after the other.
    fn all(&mut self, prompts: &Value) -> Case<Vec<Value>> {
        let prompts = items(prompts).iter();
        prompts.map(|prompt| self.turn(prompt, None)).collect()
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
    let agent = observed.agent(Some(store), &spec["tools"]);
    let session = agent.start_session_with(session_options(spec))?;
    if spec["drop_agent"] == true {
        drop(agent); // the session alone keeps the agent's functions
    }
    *observed.session.lock().unwrap() = Some(session.clone());
    let mut turns = Turns::new(&observed, &session);
    let answered = turns.all(&spec["prompts"]);
    let permissions = std::mem::take(&mut turns.permissions);
    observed.session.lock().unwrap().take();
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
        let same_results = run.results_read()? == observed.results_read()?;
        let (run, seen) = (run.seen.lock().unwrap(), observed.seen.lock().unwrap());
        out["as_in_run"] = json!({
            "turns": runs == answered, "calls": run.calls == seen.calls, "policy": run.policy == seen.policy,
            "events": run.events == seen.events, "tool_results": same_results,
        });
    }
    Ok(out)
}

/// The first turn is stopped while its function runs, by a cancel or a close of the session (the drive's name); then the other prompts.
fn drive_stopped(spec: &Value, store: &Persistence) -> Case<Value> {
    let observed = Observed::new(spec);
    let session = observed
        .agent(Some(store), &spec["tools"])
        .start_session()?;
    let closes = spec["drive"] == "close";
    let stop: Stop = if closes {
        AgentSession::close
    } else {
        AgentSession::cancel
    };
    let mut turns = Turns::new(&observed, &session);
    let mut answered = Vec::new();
    for (index, prompt) in items(&spec["prompts"]).iter().enumerate() {
        answered.push(match turns.turn(prompt, (index == 0).then_some(stop)) {
            Err(InvokeError {
                code: Some(code), ..
            }) => json!({"code": code}),
            other => other?,
        });
    }
    let cancelled = !observed.calls().is_empty() && observed.cancelled.reached(1);
    if !closes {
        session.close()?;
    }
    Ok(with(
        observed.report()?,
        json!({"turns": answered, "permissions": [], "function_cancelled": cancelled}),
    ))
}

/// One turn whose model gives the function the token of the case's `secret`: the calls the function got, and the places that show the
/// secret or its token: the events of the turn, its permission requests, the log of the session, the file of the store and the model's
/// history.
fn drive_secret(spec: &Value, folder: &str) -> Case<Value> {
    let (observed, path) = (Observed::new(spec), Path::new(folder).join("sessions.db"));
    let (mut events, mut questions, mut log) = (String::new(), String::new(), String::new());
    let mut answers: VecDeque<&Value> = items(&spec["answers"]).iter().collect();
    let store = Persistence::new(PersistenceOptions::new().path(path.display().to_string()))?;
    let masker = SecretMasker::new(SecretMaskerOptions::new())?;
    let token = masker.register(text(&spec["secret"]))?;
    observed.token.lock().unwrap().clone_from(&token);
    let agent = observed
        .agent(Some(&store), &spec["tools"])
        .secret_masker(&masker);
    let session = agent.start_session_with(session_options(spec))?;
    let stream = session.prompt(text(&spec["prompts"][0]))?;
    while let Some(event) = stream.next()? {
        if event.event_type != "permission_requested" {
            events += &event.data.to_string();
            continue;
        }
        questions += &event.data.to_string();
        let answer = answers.pop_front().ok_or_else(|| {
            InvokeError::new("the case has no answer left for a permission request")
        })?;
        session.answer_permission(text(&event.data["request_id"]), text(answer))?;
    }
    let answered = outcome(stream.result());
    let stored = session.events()?;
    while let Some(entry) = stored.next()? {
        log += &Value::Object(entry.payload).to_string();
        if entry.kind == "turn_end".into() {
            break;
        }
    }
    stored.close()?;
    session.close()?;
    masker.close()?;
    store.close()?;
    let mut history = String::new();
    for request in &observed.seen.lock().unwrap().requests {
        history += &serde_json::to_string(&request.messages)
            .map_err(|error| InvokeError::new(error.to_string()))?;
    }
    // the store's files: a committed row is in the write-ahead log until a checkpoint moves it, so the log is read first
    let mut file = match std::fs::read(path.with_extension("db-wal")) {
        // only the log may be gone: the last connection to close removes it
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        read => read.map_err(io_failed)?,
    };
    file.extend(std::fs::read(&path).map_err(io_failed)?);
    let file = String::from_utf8_lossy(&file).into_owned();
    let places = [
        ("events", events),
        ("file", file),
        ("history", history),
        ("log", log),
        ("questions", questions),
    ];
    let shown = |text: &str| -> Vec<&str> {
        let places = places.iter().filter(|(_, content)| content.contains(text));
        places.map(|(place, _)| *place).collect()
    };
    let (secret_in, token_in) = (shown(text(&spec["secret"])), shown(&token));
    Ok(json!({
        "turn": answered, "calls": observed.calls(), "secret_in": secret_in, "token_in": token_in,
    }))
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
                scope.spawn(move || Turns::new(observed, session).turn(prompt, None))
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

/// A session started by the first of `agents` (each a list of tools) and loaded by every later one, each with a store of its own on
/// the same file; one prompt per agent.
fn drive_load(spec: &Value, path: &str) -> Case<Value> {
    let (mut turns, mut permissions, mut ids) = (Vec::new(), Vec::new(), Vec::<String>::new());
    let (mut calls, mut offered, mut results) = (Vec::new(), Vec::new(), Value::Null);
    let mut answers: VecDeque<Value> = items(&spec["answers"]).iter().cloned().collect();
    for (index, tools) in items(&spec["agents"]).iter().enumerate() {
        let observed = Observed::new(spec);
        let store = Persistence::new(PersistenceOptions::new().path(path))?;
        let agent = observed.agent(Some(&store), tools);
        let session = match ids.first() {
            None => agent.start_session_with(session_options(spec))?,
            Some(id) => agent.load_session(id)?,
        };
        ids.push(session.id()?);
        let mut driven = Turns::new(&observed, &session);
        driven.answers = std::mem::take(&mut answers);
        turns.push(driven.turn(&spec["prompts"][index], None)?);
        answers = driven.answers;
        permissions.extend(driven.permissions);
        session.close()?;
        store.close()?;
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

fn io_failed(error: std::io::Error) -> InvokeError {
    InvokeError::new(error.to_string())
}

/// The folder of the case's sandbox, with its `files`.
fn write_files(spec: &Value, folder: &str) -> Case<PathBuf> {
    let root = Path::new(folder).join("work");
    for (name, content) in spec["files"].as_object().into_iter().flatten() {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap_or(&root)).map_err(io_failed)?;
        std::fs::write(path, text(content)).map_err(io_failed)?;
    }
    Ok(root)
}

/// The text of each of the case's `files` now, null for one that is gone.
fn read_files(spec: &Value, root: &Path) -> Case<Value> {
    let mut files = Map::new();
    for name in spec["files"].as_object().into_iter().flat_map(Map::keys) {
        let content = match std::fs::read_to_string(root.join(name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
            content => content.map_err(io_failed)?.into(),
        };
        files.insert(name.clone(), content);
    }
    Ok(files.into())
}

/// A session started in the folder `cwd`, which is then removed; each of `loads` loads it, with a `cwd` or none, and prompts it or is
/// refused.
fn drive_moved_folder(spec: &Value, folder: &str) -> Case<Value> {
    let (observed, root) = (Observed::new(spec), write_files(spec, folder)?);
    let path = Path::new(folder).join("sessions.db").display().to_string();
    let store = Persistence::new(PersistenceOptions::new().path(path))?;
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir(root.display().to_string()))?;
    let agent = observed
        .agent(Some(&store), &spec["tools"])
        .sandbox(&sandbox);
    let options = AgentSessionOptions::new().cwd(text(&spec["cwd"]));
    let first = agent.start_session_with(SessionStartRequest::new().options(options))?;
    let started = first.id()?;
    first.close()?;
    let moved = root.join(text(&spec["cwd"]));
    std::fs::remove_dir_all(&moved).map_err(io_failed)?;
    let mut loads = Vec::new();
    for load in items(&spec["loads"]) {
        let loaded = match load["cwd"].as_str() {
            Some(cwd) => {
                agent.load_session_with(started.as_str(), SessionLoadRequest::new().cwd(cwd))
            }
            None => agent.load_session(started.as_str()),
        };
        match loaded {
            Err(error) => {
                let message = error.to_string();
                let says_why =
                    message.starts_with(refusal(load)?) && message.ends_with(text(&load["advice"]));
                loads.push(json!({"refused": error.code(), "message_as_expected": says_why}));
            }
            Ok(session) => {
                let same = session.id()? == started;
                let answered = Turns::new(&observed, &session).turn(&load["prompt"], None);
                session.close()?;
                loads.push(json!({"same_session": same, "turn": answered?, "files": read_files(spec, &root)?}));
            }
        }
    }
    sandbox.close()?;
    store.close()?;
    let requests = observed.seen.lock().unwrap().requests.len();
    Ok(json!({"loads": loads, "folder_came_back": moved.exists(), "model_requests": requests}))
}

/// An agent with a sandbox that holds `files`; for each of `cwds` a session with that folder and the prompt, or the refusal of its start.
fn drive_folders(spec: &Value, folder: &str) -> Case<Value> {
    let (observed, root) = (Observed::new(spec), write_files(spec, folder)?);
    let path = Path::new(folder).join("sessions.db").display().to_string();
    let store = Persistence::new(PersistenceOptions::new().path(path))?;
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir(root.display().to_string()))?;
    let agent = observed
        .agent(Some(&store), &spec["tools"])
        .sandbox(&sandbox);
    let mut sessions = Vec::new();
    for start in items(&spec["cwds"]) {
        let cwd = text(&start["cwd"]);
        let options = SessionStartRequest::new().options(AgentSessionOptions::new().cwd(cwd));
        match agent.start_session_with(options) {
            Err(error) => sessions.push(json!({
                "refused": error.code(), "message_as_expected": error.to_string().starts_with(refusal(start)?),
            })),
            Ok(session) => {
                let answered = Turns::new(&observed, &session).turn(&spec["prompts"][0], None);
                session.close()?;
                sessions.push(answered?);
            }
        }
    }
    sandbox.close()?;
    store.close()?;
    let files = read_files(spec, &root)?;
    let requests = observed.seen.lock().unwrap().requests.len();
    Ok(json!({
        "sessions": sessions, "files": files, "model_requests": requests, "tool_results": observed.report()?["tool_results"],
    }))
}

/// The case, driven as its `drive` says.
/// A turn launches a job of a fleet (the launch tool of `async_fleet.tool_definitions`). The job's function runs the same
/// agent with the job's `delegation` once while the session is open and once after it was closed; `job` is what the fleet
/// says of it.
fn drive_fleet_job(spec: &Value, store: &Persistence) -> Case<Value> {
    let observed = Observed::new(spec);
    let [turned, ran, closed] = [(); 3].map(|()| Arc::new(Latch::default()));
    // The launch tool, once listed: the job's agent carries it too, as every agent of this case does.
    let listed_tools = Arc::new(OnceLock::<Vec<Value>>::new());
    let worker = {
        let listed_tools = listed_tools.clone();
        let (observed, tools) = (observed.clone(), spec["tools"].clone());
        let (turned, ran, closed) = (turned.clone(), ran.clone(), closed.clone());
        move |args: Map<String, Value>, _cancel: Cancellation| -> Result<String, Error> {
            let delegation = args.get("delegation").cloned().unwrap_or(Value::Null);
            let run = |prompt: &str| -> Result<String, Error> {
                let agent = observed
                    .agent(None, &tools)
                    .context_tools(listed_tools.get().into_iter().flatten().cloned())
                    .name("worker")
                    .delegation(delegation.clone());
                Ok(agent.run(prompt)?.content)
            };
            if !turned.reached(1) {
                return Err(host_failure("the turn never ended"));
            }
            run("Get ready.")?;
            ran.arrive();
            if !closed.reached(1) {
                return Err(host_failure("the session was never closed"));
            }
            run(args.get("prompt").map_or("", text))
        }
    };
    let fleet = Fleet::new(
        [Subagent::new("worker", "Works", worker)],
        FleetOptions::new(),
    )?;
    let driven = (|| -> Case<Value> {
        let handle = ish_harness::conformance::handle_of_fleet(&fleet)?;
        let definitions = host::invoke("async_fleet.tool_definitions", json!({"handle": handle}))?;
        let launch = items(&definitions["tools"])
            .iter()
            .filter(|tool| tool["name"] == "launch_subagent");
        let launch = listed_tools.get_or_init(|| launch.cloned().collect());
        let agent = observed
            .agent(Some(store), &spec["tools"])
            .context_tools(launch.iter().cloned());
        let session = agent.start_session_with(session_options(spec))?;
        let mut turns = Turns::new(&observed, &session);
        let answered = turns.all(&spec["prompts"]);
        let permissions = std::mem::take(&mut turns.permissions);
        turned.arrive();
        if !ran.reached(1) {
            return Err(InvokeError::new("the job never ran"));
        }
        session.close()?;
        closed.arrive();
        fleet.drain_with(AsyncFleetDrainRequest::new().timeout_seconds(30.0))?;
        let listed = fleet.list()?;
        let job = listed.first().ok_or_else(|| InvokeError::new("no job"))?;
        let job = host::to_json(job)?;
        let closed_said = job["error"]
            .as_str()
            .is_some_and(|error| error.contains("the session that started this work is closed"));
        Ok(with(
            observed.report()?,
            json!({"turns": answered?, "permissions": permissions, "function_cancelled": false,
                "model_requests": observed.seen.lock().unwrap().requests.len(),
                "job": {"status": job["status"], "names_the_close": closed_said,
                    "prompt_tokens": job["usage"]["total"]["prompt_tokens"]}}),
        ))
    })();
    turned.arrive();
    closed.arrive();
    fleet.close()?;
    driven
}

fn drive(spec: &Value, folder: &str) -> Case<Value> {
    let path = Path::new(folder).join("sessions.db").display().to_string();
    let drive = match text(&spec["drive"]) {
        "load" => return drive_load(spec, &path),
        "folders" => return drive_folders(spec, folder),
        "secret" => return drive_secret(spec, folder),
        "moved_folder" => return drive_moved_folder(spec, folder),
        "fleet_job" => drive_fleet_job,
        "session" => drive_session,
        "cancel" | "close" => drive_stopped,
        "two_sessions" => drive_two_sessions,
        other => return Err(InvokeError::new(format!("unknown drive '{other}'"))),
    };
    let store = Persistence::new(PersistenceOptions::new().path(&path))?;
    let driven = drive(spec, &store);
    store.close()?;
    driven
}

/// The observation of a `session_functions` case; an agent the SDK or Rust refuses gives the refusal's code and whether its message begins
/// with the name of the case's `refused_member`.
pub fn results(case: &Value) -> Case<Value> {
    let (spec, folder) = (&case["session"], text(&case["storage_path"]));
    std::fs::create_dir_all(folder).map_err(|error| InvokeError::new(error.to_string()))?;
    match drive(spec, folder) {
        Err(InvokeError {
            message,
            code: Some(code),
            ..
        }) => {
            let member = spec["refused_member"].as_str();
            let named = member.is_some_and(|member| message.starts_with(&format!("{member}: ")));
            Ok(json!({"refused": code, "names_the_member": named}))
        }
        other => other,
    }
}

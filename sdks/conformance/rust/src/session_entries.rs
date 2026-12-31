//! The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).
//!
//! run.py is the client of all three (see session_entries.py). `http` prints the port of `Agent::serve_http` and serves until
//! standard input ends; `acp` is `Agent::serve_acp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of
//! answer each.

use crate::host::{self, InvokeError};
use crate::session_functions::Observed;
use ish_harness::errors::Error;
use ish_harness::types::{
    AgentSessionOptions, McpServerSpec, PromptPart, SessionAnswerPlanRequest,
    SessionAnswerQuestionRequest, SessionCompactRequest, SessionEnqueueRequest,
    SessionEventsRequest, SessionForkRequest, SessionHistoryRequest, SessionHttpServerOptions,
    SessionLoadRequest, SessionServeAcpRequest, SessionServeHttpRequest, SessionStartRequest,
    SessionUpdateQueuedRequest, SkillsRegisterRequest, SubagentDefinition, TurnStart,
};
use ish_harness::{
    Agent, AgentSession, AgentStream, Persistence, PersistenceOptions, Plan, Sandbox,
    SandboxOptions, SecretMasker, SecretMaskerOptions, SessionEventStream, Skills,
};
use serde_json::{json, Value};
use std::io::{BufRead, Read};

fn parts(given: &Value) -> Vec<PromptPart> {
    serde_json::from_value(given.clone()).expect("prompt parts")
}

fn servers(given: &Value) -> Vec<McpServerSpec> {
    serde_json::from_value(given.clone()).expect("MCP servers")
}

struct Calls {
    agent: Agent,
    session: Option<(AgentSession, SessionEventStream)>,
    turn: Option<AgentStream>,
    /// Runs the async forms of the handle's controls, for an agent with functions of its own.
    asynchronous: Option<tokio::runtime::Runtime>,
}

impl Calls {
    fn session(&self) -> &AgentSession {
        &self.session.as_ref().expect("a session was opened").0
    }

    /// A control of the handle, in its sync or its async form.
    fn control(&self, name: &str, call: &Value) -> Result<Value, Error> {
        let text = |member: &str| call[member].as_str().unwrap_or_default().to_string();
        let session = self.session();
        let later = self.asynchronous.as_ref();
        macro_rules! on {
            ($sync:ident, $async:ident $(, $argument:expr)*) => {
                match later {
                    Some(runtime) => runtime.block_on(session.$async($($argument),*)),
                    None => session.$sync($($argument),*),
                }
            };
        }
        match name {
            "cancel" => on!(cancel, cancel_async).map(|()| Value::Null),
            "answer_permission" => on!(
                answer_permission,
                answer_permission_async,
                text("request_id"),
                text("option_id")
            )
            .map(|()| Value::Null),
            "set_mode" => host::to_json(on!(set_mode, set_mode_async, text("mode"))?),
            "set_config" => {
                let (key, value) = (text("key"), text("value"));
                host::to_json(on!(set_config, set_config_async, key, value)?)
            }
            "config" => host::to_json(on!(config, config_async)?),
            "jobs" => host::to_json(on!(jobs, jobs_async)?),
            "rules" => host::to_json(on!(rules, rules_async)?),
            "delete_rule" => {
                on!(delete_rule, delete_rule_async, text("rule_id")).map(|()| Value::Null)
            }
            _ => host::to_json(on!(end_job, end_job_async, text("job_id"))?),
        }
    }

    fn opened(&mut self, session: AgentSession, after: i64) -> Result<Value, Error> {
        let events = session.events_with(SessionEventsRequest::new().after_sequence(after))?;
        let id = session.id()?;
        self.session = Some((session, events));
        Ok(json!(id))
    }

    fn run(&mut self, call: &Value) -> Result<Value, Error> {
        let text = |member: &str| call[member].as_str().unwrap_or_default().to_string();
        let name = text("do");
        match name.as_str() {
            "enqueue_parts" => {
                let session = self.session();
                let options = SessionEnqueueRequest::new().message_id(text("message_id"));
                return host::to_json(session.enqueue_with(parts(&call["parts"]), options)?);
            }
            "resend_queued" => {
                let session = self.session();
                let read = session.queue()?.messages.remove(0).parts;
                let mut edited = read.clone();
                edited[0].text = Some(text("text").to_string());
                let change = SessionUpdateQueuedRequest::new().parts(edited);
                let updated = session.update_queued_with(text("message_id"), change)?;
                return Ok(
                    json!({"queued": host::to_json(&read)?, "updated": host::to_json(&updated.parts)?}),
                );
            }
            "resend_restored" => {
                let session = self.session();
                let last = session.checkpoints()?.checkpoints.remove(0).checkpoint_id;
                let restored = session.restore_checkpoint(&last, "conversation")?;
                let prompt = restored.conversation.expect("the conversation").prompt;
                let turn = session.prompt_parts(prompt.clone())?;
                let mut started = Value::Null;
                while let Some(event) = turn.next()? {
                    if event.event_type == "turn_start" {
                        let data = host::to_json(&event.data)?;
                        let read: TurnStart = serde_json::from_value(data).expect("a turn_start");
                        started = host::to_json(&read.prompt)?;
                    }
                }
                return Ok(json!({"restored": host::to_json(&prompt)?, "started": started}));
            }
            "update_parts" => {
                let change = SessionUpdateQueuedRequest::new().parts(parts(&call["parts"]));
                let session = self.session();
                return host::to_json(session.update_queued_with(text("message_id"), change)?);
            }
            "prompt_parts" => {
                self.session().prompt_parts(parts(&call["parts"]))?;
                return Ok(Value::Null);
            }
            "typed_prompts" => {
                let session = self.agent.load_session(text("session_id"))?;
                let events = session.events_with(SessionEventsRequest::new().after_sequence(0))?;
                let stored = loop {
                    let event = events.next()?.expect("the log has a turn");
                    if event.kind == "turn_start".into() {
                        break host::to_json(&event.payload)?;
                    }
                };
                let read = |data: Value| -> Result<Value, Error> {
                    let turn: TurnStart = serde_json::from_value(data).expect("a turn_start");
                    host::to_json(&turn.prompt)
                };
                let answer =
                    json!({"stored": read(stored)?, "later": read(call["later"].clone())?});
                session.close()?;
                return Ok(answer);
            }
            "start" => {
                let mut options = AgentSessionOptions::new().cwd(text("cwd"));
                if let Some(interactive) = call["interactive"].as_bool() {
                    options = options.interactive(interactive);
                }
                if let Some(commands) = call["commands"].as_bool() {
                    options = options.commands(commands);
                }
                if let Some(read) = call["settings_files"].as_bool() {
                    options = options.settings_files(read);
                }
                if let Some(folders) = call["additional_folders"].as_array() {
                    let folders = folders.iter().filter_map(Value::as_str);
                    options = options.additional_folders(folders);
                }
                if !call["mcp_servers"].is_null() {
                    options = options.mcp_servers(servers(&call["mcp_servers"]));
                }
                let started = self
                    .agent
                    .start_session_with(SessionStartRequest::new().options(options))?;
                return self.opened(started, 0);
            }
            "load" => {
                let mut request = SessionLoadRequest::new();
                if !call["mcp_servers"].is_null() {
                    request = request.mcp_servers(servers(&call["mcp_servers"]));
                }
                let loaded = self.agent.load_session_with(text("session_id"), request)?;
                let after = call["after_sequence"].as_i64().unwrap_or_default();
                return self.opened(loaded, after);
            }
            "fork" => {
                let (source, _events) = self.session.take().expect("a session was opened");
                let mut at = SessionForkRequest::new();
                if let Some(checkpoint) = call["checkpoint_id"].as_str() {
                    at = at.checkpoint_id(checkpoint);
                }
                let copy = self.opened(source.fork_with(at)?, 0)?;
                source.close()?;
                return Ok(copy);
            }
            "turn_event" => {
                return host::to_json(self.turn.as_ref().expect("a turn was started").next()?)
            }
            _ => {}
        }
        let (session, events) = self.session.as_ref().expect("a session was opened");
        if matches!(
            name.as_str(),
            "cancel"
                | "answer_permission"
                | "set_mode"
                | "set_config"
                | "config"
                | "jobs"
                | "end_job"
                | "rules"
                | "delete_rule"
        ) {
            return self.control(&name, call);
        }
        match name.as_str() {
            "event" => host::to_json(events.next()?),
            "prompt" => {
                self.turn = Some(session.prompt(text("text"))?);
                Ok(Value::Null)
            }
            "answer_question" => {
                let mut answer = SessionAnswerQuestionRequest::new();
                if let Some(selected) = call["selected"].as_array() {
                    let selected = selected
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string);
                    answer = answer.selected(selected.collect::<Vec<_>>());
                }
                if let Some(words) = call["text"].as_str() {
                    answer = answer.text(words);
                }
                host::to_json(session.answer_question_with(text("request_id"), answer)?)
            }
            "answer_plan" => {
                let mut answer = SessionAnswerPlanRequest::new();
                if let Some(mode) = call["mode"].as_str() {
                    answer = answer.mode(mode);
                }
                if let Some(words) = call["text"].as_str() {
                    answer = answer.text(words);
                }
                host::to_json(session.answer_plan_with(
                    text("request_id"),
                    text("decision"),
                    answer,
                )?)
            }
            "restore_checkpoint" => {
                host::to_json(session.restore_checkpoint(text("checkpoint_id"), text("restore"))?)
            }
            "clear_checkpoint_files" => host::to_json(session.clear_checkpoint_files()?),
            "enqueue" => {
                let part = PromptPart::new().r#type("text").text(text("text"));
                let options = SessionEnqueueRequest::new()
                    .delivery(text("delivery"))
                    .message_id(text("message_id"));
                host::to_json(session.enqueue_with([part], options)?)
            }
            "add_folder" => host::to_json(session.register_folder(text("path"))?),
            "set_trust" => host::to_json(session.set_trust(
                text("path"),
                ish_harness::types::TrustDecision::from(text("decision")),
                text("content_hash"),
            )?),
            "set_title" => host::to_json(session.set_title(text("title"))?),
            "compact" => {
                let request = SessionCompactRequest::new().instructions(text("instructions"));
                host::to_json(session.compact_with(request)?)
            }
            "job_output" => host::to_json(session.job_output(text("job_id"))?),
            "history" => {
                let mut page = SessionHistoryRequest::new();
                if let Some(before) = call["before"].as_i64() {
                    page = page.before(before);
                }
                if let Some(limit) = call["limit"].as_i64() {
                    page = page.limit(limit);
                }
                host::to_json(session.history_with(page)?)
            }
            "search" => host::to_json(self.agent.search_sessions(text("query"))?),
            "close" => session.close().map(|()| Value::Null),
            other => panic!("unknown call {other}"),
        }
    }
}

fn auth_env_names(case: &Value) -> Vec<String> {
    let names = case["auth_env_names"].as_array().into_iter().flatten();
    names
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect()
}

pub fn run(case: &Value) -> Result<(), InvokeError> {
    let text = |member: &str| case[member].as_str().unwrap_or_default().to_string();
    let store = std::path::Path::new(&text("storage_path")).join("sessions.db");
    let functions = Observed::new(case);
    let mut agent = Agent::new()
        .name("conformance-session")
        .instructions("answer briefly")
        .persistence(&Persistence::new(
            PersistenceOptions::new().path(store.to_string_lossy()),
        )?)
        .sandbox(&Sandbox::new(
            SandboxOptions::new().root_dir(text("workspace")),
        )?)
        .plan(&Plan::new()?)
        .context_window_tokens(case["context_window_tokens"].as_i64().unwrap_or_default())
        .tools(functions.tools(&case["tools"]));
    if case["model"].is_null() {
        let mut config = json!({"provider": "openai_chat", "name": "gpt-4.1"});
        if case["keyless"].is_null() {
            config["base_url"] = json!(crate::env_str("ISH_CONFORMANCE_MOCK_URL"));
            config["api_key"] = json!("conformance-test-key");
        }
        agent = agent.model_config(config);
    } else {
        agent = agent.model_handler(move |request, _chunks| functions.model(request));
    }
    if let Some(chars) = case["max_tool_result_chars"].as_i64() {
        agent = agent.max_tool_result_chars(chars);
    }
    if let Some(secret) = case["secret"].as_str() {
        let masker = SecretMasker::new(SecretMaskerOptions::new())?;
        masker.register(secret)?;
        agent = agent.secret_masker(&masker);
    }
    if let Some(children) = case.get("subagent_definitions") {
        agent =
            agent.subagent_definitions(host::typed::<Vec<SubagentDefinition>>(children.clone())?);
    }
    if let Some(skills) = case["skills"].as_array() {
        let catalog = Skills::new()?;
        for skill in skills {
            let member = |name: &str| skill[name].as_str().unwrap_or_default().to_string();
            let described = SkillsRegisterRequest::new().description(member("description"));
            catalog.register_with(member("name"), member("content"), described)?;
        }
        agent = agent.skills(catalog);
    }
    match case["entry"].as_str() {
        Some("acp") => agent.serve_acp_with(
            SessionServeAcpRequest::new()
                .settings_files(case["settings_files"].as_bool().unwrap_or_default())
                .auth_env_names(auth_env_names(&case)),
        )?,
        Some("http") => {
            let options = SessionHttpServerOptions::new()
                .allow_session_cwd(true)
                .allow_stdio_mcp_servers(true)
                .auth_token("conformance");
            let server = agent.serve_http_with(SessionServeHttpRequest::new().options(options))?;
            println!("{}", json!({"port": server.address()?.port}));
            std::io::stdin()
                .read_to_end(&mut Vec::new())
                .map_err(|error| InvokeError::new(error.to_string()))?;
            server.close()?;
        }
        _ => {
            let mut calls = Calls {
                asynchronous: case.get("tools").map(|_| {
                    tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()
                        .expect("tokio runtime")
                }),
                agent,
                session: None,
                turn: None,
            };
            for line in std::io::stdin().lock().lines() {
                let line = line.map_err(|error| InvokeError::new(error.to_string()))?;
                let call = serde_json::from_str(&line)
                    .map_err(|error| InvokeError::new(error.to_string()))?;
                let answer = match calls.run(&call) {
                    Ok(value) => json!({ "ok": value }),
                    Err(error) => json!({"code": error.code(), "error": error.to_string()}),
                };
                println!("{answer}");
            }
        }
    }
    Ok(())
}

//! The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).
//!
//! run.py is the client of all three (see session_entries.py). `http` prints the port of `Agent::serve_http` and serves until
//! standard input ends; `acp` is `Agent::serve_acp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of
//! answer each.

use crate::host::{self, InvokeError};
use crate::session_functions::Observed;
use ish_harness::errors::Error;
use ish_harness::types::{
    AgentSessionOptions, SessionAnswerPlanRequest, SessionAnswerQuestionRequest,
    SessionCompactRequest, SessionEnqueueRequest, SessionEventsRequest, SessionForkRequest,
    SessionHistoryRequest, SessionHttpServerOptions, SessionServeAcpRequest,
    SessionServeHttpRequest, SessionStartRequest, SkillsRegisterRequest, TextPart,
};
use ish_harness::{
    Agent, AgentSession, AgentStream, Persistence, PersistenceOptions, Plan, Sandbox,
    SandboxOptions, SecretMasker, SecretMaskerOptions, SessionEventStream, Skills,
};
use serde_json::{json, Value};
use std::io::{BufRead, Read};

struct Calls {
    agent: Agent,
    session: Option<(AgentSession, SessionEventStream)>,
    turn: Option<AgentStream>,
}

impl Calls {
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
                let started = self
                    .agent
                    .start_session_with(SessionStartRequest::new().options(options))?;
                return self.opened(started, 0);
            }
            "load" => {
                let loaded = self.agent.load_session(text("session_id"))?;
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
        match name.as_str() {
            "event" => host::to_json(events.next()?),
            "prompt" => {
                self.turn = Some(session.prompt(text("text"))?);
                Ok(Value::Null)
            }
            "cancel" => session.cancel().map(|()| Value::Null),
            "answer_permission" => session
                .answer_permission(text("request_id"), text("option_id"))
                .map(|()| Value::Null),
            "set_mode" => host::to_json(session.set_mode(text("mode"))?),
            "set_config" => host::to_json(session.set_config(text("key"), text("value"))?),
            "answer_question" => {
                let selected = call["selected"].as_array().into_iter().flatten();
                let selected = selected.filter_map(Value::as_str).map(str::to_string);
                let answer =
                    SessionAnswerQuestionRequest::new().selected(selected.collect::<Vec<_>>());
                host::to_json(session.answer_question_with(text("request_id"), answer)?)
            }
            "answer_plan" => {
                let answer = SessionAnswerPlanRequest::new().mode(text("mode"));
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
                let part = TextPart::new().r#type("text").text(text("text"));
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
            "jobs" => host::to_json(session.jobs()?),
            "end_job" => host::to_json(session.end_job(text("job_id"))?),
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
                .settings_files(case["settings_files"].as_bool().unwrap_or_default()),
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

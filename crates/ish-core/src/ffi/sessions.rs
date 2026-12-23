//! `session.*` operations: long-lived agent sessions (`Agent.start_session` / `load_session`), their
//! event log, the ACP server on stdio and the session HTTP server.
//!
//! One [`SessionHost`] serves every session of an agent definition (the same definition and store
//! share one host while a session, an ACP server or an HTTP server of it is open). A session handle
//! (`agent_session_*`) is released by `handle.close`, which also closes the session in its host (its
//! stored log stays loadable). `session.prompt` returns an agent stream whose events are the turn's
//! events and whose result is the turn's run response; `session.events` returns a stream of the
//! full session log (`session_events_*`), read with `session.events.advance`.

use super::handles::UniversalHandleRegistry;
use super::{agent_definition, coded_error, coded_error_with_details, invalid_argument, stream};
use crate::engine::session::{
    EventCursor, FnSessionFactory, NoJobs, Session, SessionHost, SessionHostConfig, SessionStore,
    SupervisedJobs, TurnAgent, TurnBuild,
};
use crate::runner::ToolBackend;
use dashmap::DashMap;
use ish_data_plane::events::{
    kind, ConfigOption, ContentPart, CoreEvent, JobInfo, McpServerSpec, SessionOptions, UiError,
    UiErrorCode,
};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use tokio_util::sync::CancellationToken;

/// Prefix of a session handle.
pub(super) const SESSION_PREFIX: &str = "agent_session_";
/// Prefix of a session event stream handle (`session.events`).
pub(super) const EVENTS_PREFIX: &str = "session_events_";
/// Prefix of a session HTTP server handle (`session.serve_http`).
pub(super) const HTTP_PREFIX: &str = "session_http_";

/// The reasoning efforts of the `reasoning_effort` session option.
const EFFORTS: [&str; 9] = [
    "default", "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// The host of one agent definition: the session store, the factory and the resources (skill
/// catalogs, MCP transports) the definition's string members created.
struct HostEntry {
    host: SessionHost,
    closing: ClosingTokens,
    _resources: agent_definition::RunResources,
    /// Every handle the definition names stays open while a session or server of it lives, even when
    /// the SDK objects that own them are collected (`handle.release`): each turn resolves them again.
    _pins: super::handles::Pins,
}

struct SessionEntry {
    host: Arc<HostEntry>,
    session: Arc<Session>,
}

struct EventsEntry {
    cursor: tokio::sync::Mutex<EventCursor>,
    closed: CancellationToken,
    /// The session handle whose log this stream reads, and the session.
    session_handle: String,
    session: Arc<Session>,
    /// The session stays open while its log is read, even when its SDK object was collected
    /// (`handle.release`): it closes when this stream is closed or released. The stream itself ends
    /// once such a session can produce no more events ([`orphaned`]), so neither keeps the other.
    _pins: super::handles::Pins,
}

/// How often a waiting event stream of a released session looks again while a turn runs (the end of
/// a turn is the one change no pin or release reports).
const ORPHAN_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Resolves once the session `entry` reads can produce no more events: its handle was released (the
/// SDK object is gone, so no one can prompt it), nothing but event streams of its own keeps it open
/// (no HTTP server serving it, no operation running on it) and no turn is in progress. The stream
/// then ends after the events already logged, its consumer's loop ends, and closing or releasing
/// the stream closes the session. It wakes when a pin on the session drops or its release arrives
/// ([`super::handles::watch_pins`]), not on a timer: an idle reader of a held session sleeps.
async fn orphaned(entry: &EventsEntry) {
    let watch = super::handles::watch_pins(&entry.session_handle);
    loop {
        let changed = watch.changed().notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        super::test_pause::at("events.orphan_check", &entry.session_handle);
        if super::handles::release_pending(&entry.session_handle) {
            if entry.session.turn_running() {
                tokio::time::sleep(ORPHAN_POLL).await;
                continue;
            }
            let streams = event_streams()
                .iter()
                .filter(|stream| stream.session_handle == entry.session_handle)
                .count();
            if super::handles::pin_count(&entry.session_handle) <= streams
                && !entry.session.turn_running()
            {
                return;
            }
        }
        changed.await;
    }
}

struct HttpEntry {
    server: Mutex<Option<crate::session_http::SessionHttpServer>>,
    _host: Arc<HostEntry>,
    host: String,
    port: u16,
}

fn hosts() -> &'static Mutex<std::collections::HashMap<String, Weak<HostEntry>>> {
    static HOSTS: OnceLock<Mutex<std::collections::HashMap<String, Weak<HostEntry>>>> =
        OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

fn sessions() -> &'static DashMap<String, Arc<SessionEntry>> {
    static SESSIONS: OnceLock<DashMap<String, Arc<SessionEntry>>> = OnceLock::new();
    SESSIONS.get_or_init(DashMap::new)
}

fn event_streams() -> &'static DashMap<String, Arc<EventsEntry>> {
    static STREAMS: OnceLock<DashMap<String, Arc<EventsEntry>>> = OnceLock::new();
    STREAMS.get_or_init(DashMap::new)
}

fn http_servers() -> &'static DashMap<String, Arc<HttpEntry>> {
    static SERVERS: OnceLock<DashMap<String, Arc<HttpEntry>>> = OnceLock::new();
    SERVERS.get_or_init(DashMap::new)
}

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match op {
        "session.start" => start(args),
        "session.load" => load(args),
        "session.prompt" => prompt(args, false),
        "session.prompt_parts" => prompt(args, true),
        "session.events" => events(args),
        "session.events.advance" => events_advance(args),
        "session.cancel" => with_session(args, |session| {
            session.cancel();
            Ok(json!({}))
        }),
        "session.answer_permission" => answer_permission(args),
        "session.set_mode" => set_mode(args),
        "session.config" => with_session(args, |session| Ok(json!({"options": session.config()}))),
        "session.set_config" => set_config(args),
        "session.jobs" => with_session(args, |session| {
            Ok(json!({"jobs": session.jobs().iter().map(job_of).collect::<Vec<_>>()}))
        }),
        "session.end_job" => end_job(args),
        "session.serve_acp" => serve_acp(args),
        "session.serve_http" => serve_http(args),
        "session.http.address" => http_address(args),
        _ => return None,
    })
}

// --- errors ------------------------------------------------------------------------------------

fn ui_error(error: UiError) -> String {
    let details = if error.details.is_null() {
        json!({})
    } else {
        error.details.clone()
    };
    coded_error_with_details(error.code.as_str(), error.message, details)
}

fn invalid_request(message: impl std::fmt::Display) -> String {
    ui_error(UiError::invalid_request(message.to_string()))
}

fn string_field<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value),
        _ => Err(invalid_argument(format!(
            "{name} is required (a non-empty string)"
        ))),
    }
}

// --- the host of an agent definition -----------------------------------------------------------

/// The members of an agent definition a session cannot serve: they need a host callback that lives
/// as long as a run, not as long as a session.
fn refuse_host_members(prepared: &Value) -> Result<(), String> {
    let object = prepared
        .as_object()
        .ok_or_else(|| invalid_argument("agent must be an object (the agent definition)"))?;
    let present = |key: &str| match object.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(members)) => !members.is_empty(),
        Some(_) => true,
    };
    for key in ["workflows", "host_subagents", "registered_tools"] {
        if present(key) {
            return Err(invalid_request(format!(
                "a session cannot serve {key}: they run in the host, and a session outlives a call"
            )));
        }
    }
    for tool in object
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if tool
            .get("operation")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            return Err(invalid_request(format!(
                "tool '{name}' is a host function: a session serves only tools that name a Rust operation"
            )));
        }
    }
    Ok(())
}

fn store_path_of(prepared: &Value) -> PathBuf {
    prepared
        .get("persistence_handle")
        .and_then(Value::as_str)
        .and_then(super::persistence::db_path_of)
        .unwrap_or_else(crate::engine::session::default_store_path)
}

fn host_of(agent: &Value) -> Result<Arc<HostEntry>, String> {
    if !agent.is_object() {
        return Err(invalid_argument(
            "agent must be an object (the agent definition)",
        ));
    }
    // Taken first, so a host that fails to start drops them on its way out.
    let pins = super::handles::Pins::of(agent);
    let mut prepared = agent_definition::prepare_agent_request(agent)?;
    refuse_host_members(&prepared)?;
    let path = store_path_of(&prepared);
    let key = format!("{}|{}", path.display(), agent);
    if let Some(found) = hosts().lock().get(&key).and_then(Weak::upgrade) {
        return Ok(found);
    }
    let resources = agent_definition::RunResources::acquire(&mut prepared)?;
    let store = SessionStore::open(&path)
        .map_err(|error| format!("cannot open the session store {}: {error}", path.display()))?;
    let model_name = prepared
        .pointer("/model/name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let provider = crate::models::config::resolve_provider(
        prepared.pointer("/model/provider").and_then(Value::as_str),
        &model_name,
        prepared.pointer("/model/base_url").and_then(Value::as_str),
    )
    .unwrap_or("openai_chat");
    let auth_env_names: Vec<String> = crate::models::config::api_key_env_names(provider)
        .iter()
        .map(|name| name.to_string())
        .collect();
    let registry: &'static UniversalHandleRegistry = super::global_registry();
    let job_controllers = sandbox_job_controllers(&prepared, registry);
    let closing = ClosingTokens::default();
    let turn_closing = closing.clone();
    let mut factory = FnSessionFactory::new(move |build: &TurnBuild<'_>| {
        build_turn(&prepared, registry, &turn_closing, build)
    });
    factory.options = vec![
        ConfigOption {
            key: "model".into(),
            name: "Model".into(),
            description: "The model the session's turns call.".into(),
            value_type: "string".into(),
            value: json!(model_name),
            allowed_values: Vec::new(),
        },
        ConfigOption {
            key: "reasoning_effort".into(),
            name: "Reasoning effort".into(),
            description: "How much the model reasons before it answers.".into(),
            value_type: "enum".into(),
            value: json!("default"),
            allowed_values: EFFORTS.iter().map(|effort| json!(effort)).collect(),
        },
    ];
    factory.auth_env_names = auth_env_names;
    // The session's background jobs are the ones its turns' `bash` calls start under the agent's sandboxes'
    // job supervisors: listed, ended and, after a restart, taken over through them.
    let jobs: Arc<dyn crate::engine::session::JobHost> = if cfg!(any(unix, windows)) {
        let supervised = SupervisedJobs::new();
        for controller in &job_controllers {
            supervised.attach(controller);
        }
        supervised
    } else {
        Arc::new(NoJobs)
    };
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: Arc::new(factory),
        jobs,
    });
    let entry = Arc::new(HostEntry {
        host,
        closing,
        _resources: resources,
        _pins: pins,
    });
    let mut map = hosts().lock();
    map.retain(|_, host| host.strong_count() > 0);
    map.insert(key, Arc::downgrade(&entry));
    Ok(entry)
}

/// The job controllers of the sandboxes the agent's tools use (each sandbox handle named in the definition).
fn sandbox_job_controllers(
    prepared: &Value,
    reg: &UniversalHandleRegistry,
) -> Vec<ish_caps::jobs::JobController> {
    fn walk(value: &Value, handles: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, item) in map {
                    if matches!(key.as_str(), "handle" | "sandbox_handle") {
                        if let Some(handle) = item.as_str() {
                            handles.push(handle.to_string());
                        }
                    }
                    walk(item, handles);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, handles)),
            _ => {}
        }
    }
    let mut handles = Vec::new();
    walk(prepared, &mut handles);
    handles.sort();
    handles.dedup();
    handles
        .iter()
        .filter_map(|handle| reg.sandboxes.get(handle).and_then(|s| s.job_controller()))
        .collect()
}

/// The agent one turn runs: the definition with the session's model and reasoning effort.
fn build_turn(
    prepared: &Value,
    reg: &UniversalHandleRegistry,
    closing: &ClosingTokens,
    build: &TurnBuild<'_>,
) -> Result<TurnAgent, UiError> {
    build_turn_agent(prepared, reg, closing, build).map_err(|message| {
        let code = super::stable_error_code(&message);
        let text = message
            .strip_prefix(super::CODED_ERROR_PREFIX)
            .and_then(|rest| rest.split_once(':').map(|(_, text)| text.to_string()))
            .unwrap_or(message);
        match code {
            Some("auth_required") => UiError::new(UiErrorCode::AuthRequired, text),
            _ => UiError::invalid_request(text),
        }
    })
}

fn build_turn_agent(
    prepared: &Value,
    reg: &UniversalHandleRegistry,
    closing: &ClosingTokens,
    build: &TurnBuild<'_>,
) -> Result<TurnAgent, String> {
    let mut request = prepared.clone();
    if let Some(object) = request.as_object_mut() {
        let model = object
            .entry("model")
            .or_insert_with(|| json!({}))
            .as_object_mut();
        if let Some(model) = model {
            if let Some(Value::String(name)) = build.config.get("model") {
                if !name.is_empty() {
                    model.insert("name".into(), json!(name));
                }
            }
            if let Some(Value::String(effort)) = build.config.get("reasoning_effort") {
                if effort != "default" {
                    model.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
    }
    let normalized = super::normalize_agent_request(&request)?;
    let planned = super::plan_agent_run(&normalized, reg)?;
    if planned.host_subagents.is_some() {
        return Err(invalid_request(
            "a session cannot serve host subagents: they run in the host",
        ));
    }
    let args = &planned.request;
    let model_cfg = args.get("model").cloned().unwrap_or_else(|| json!({}));
    let skill_catalog_handle = args
        .get("skill_catalog_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find_map(|tool| {
                    if tool.get("operation").and_then(Value::as_str) == Some("skills.activate") {
                        tool.pointer("/base_payload/handle").and_then(Value::as_str)
                    } else {
                        tool.get("requires_skill")
                            .and_then(Value::as_str)
                            .and_then(|_| tool.get("skill_catalog_handle").and_then(Value::as_str))
                    }
                })
        });
    let skill_catalog = skill_catalog_handle
        .map(|handle| {
            reg.skills
                .get(handle)
                .map(|catalog| catalog.clone())
                .ok_or_else(|| format!("Invalid skill catalog handle: {handle}"))
        })
        .transpose()?;
    let tool_list = args
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    super::validate_unique_tool_names(tool_list)?;
    // The output-folder reader's name reaches the sandbox tools before they are built.
    let named_reader = super::name_output_reader(args, reg);
    let args = named_reader.as_ref().unwrap_or(args);
    let tool_list = args
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let approved: Vec<Value> = args
        .get("approved_actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut tools: Vec<Arc<dyn ToolBackend>> = Vec::new();
    for tool in tool_list {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            return Err(invalid_argument(
                "Each agent tool requires a non-empty 'name' field",
            ));
        }
        let operation = tool.get("operation").and_then(Value::as_str).unwrap_or("");
        if operation.is_empty() {
            return Err(invalid_request(format!(
                "tool '{name}' is a host function: a session serves only tools that name a Rust operation"
            )));
        }
        if matches!(operation, "agent.run" | "workflow.run_step") {
            return Err(
                "agent.run and workflow.run_step cannot recursively invoke themselves as tools"
                    .to_string(),
            );
        }
        let skill_gate = tool
            .get("requires_skill")
            .and_then(Value::as_str)
            .map(|skill_name| {
                let catalog = skill_catalog
                    .as_ref()
                    .ok_or_else(|| format!("Tool '{name}' requires a skill catalog"))?;
                if catalog.get(skill_name).is_none() {
                    return Err(format!(
                        "Tool '{name}' references unknown skill '{skill_name}'"
                    ));
                }
                Ok((catalog.clone(), skill_name.to_string()))
            })
            .transpose()?;
        tools.push(super::json_operation_tool_with_skill_gate(
            tool, &approved, skill_gate,
        )?);
    }
    super::mount_output_readers(args, reg, &mut tools);
    let agent_name = args
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(super::DEFAULT_AGENT_NAME)
        .to_string();
    let mut config = crate::runner::RunnerConfig::from_json(&args.to_string());
    config.agent_name = agent_name;
    // Closing the session stops a pending answer of its policy engine: the engine's handler may be
    // the one closing it, and the close then need not wait for it.
    config.data_plane_access_control =
        super::host_ops::kept_policy_engine(args, reg, closing_token(closing, build.session_id));
    super::configure_agent_handles(args, reg, &mut config)?;
    let model = crate::models::model_backend_from_config(
        &model_cfg,
        args.get("timeout").and_then(Value::as_f64),
    )?;
    if let Some(definitions) = args.get("subagents") {
        let max_depth = args
            .get("max_depth")
            .and_then(Value::as_i64)
            .unwrap_or(super::DEFAULT_MAX_DELEGATION_DEPTH);
        let pass_by_reference = args
            .get("pass_by_reference")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(dispatch) = crate::engine::subagents::build_dispatch_tool(
            definitions,
            &model,
            &tools,
            &config,
            0,
            Vec::new(),
            max_depth,
            pass_by_reference,
            0,
        )? {
            if tools.iter().any(|tool| tool.name() == "task") {
                return Err(crate::engine::subagents::MIXED_SUBAGENTS_ERROR.into());
            }
            tools.push(dispatch);
        }
    }
    Ok(TurnAgent {
        model,
        tools,
        config,
        system_prompt: Some(super::prepare_agent_system_prompt(args)),
    })
}

// --- session operations ------------------------------------------------------------------------

fn session_handle(args: &Value) -> Result<(&str, Arc<SessionEntry>), String> {
    let handle = string_field(args, "handle")?;
    match sessions().get(handle) {
        Some(entry) => Ok((handle, entry.clone())),
        None => Err(invalid_argument(format!(
            "Invalid agent session handle '{handle}' (closed or never opened)"
        ))),
    }
}

fn with_session(
    args: &Value,
    action: impl FnOnce(&Arc<Session>) -> Result<Value, String>,
) -> Result<Value, String> {
    let (_, entry) = session_handle(args)?;
    action(&entry.session)
}

/// The closing tokens of one host's sessions, by session id: each is cancelled when the session it
/// is for is closed through a handle, and the host requests of that session's turns stop waiting
/// (see [`build_turn_agent`]). A session id names one live session of a host, not of the process
/// (two hosts on one store can each have it live), and a session loaded again after it closed is
/// another session: a token belongs to the session it was made for.
type ClosingTokens = Arc<DashMap<String, (Weak<Session>, CancellationToken)>>;

/// The closing token of the live session `id` of the host that owns `closing`.
fn closing_token(closing: &ClosingTokens, id: &str) -> Option<CancellationToken> {
    let entry = closing.get(id)?;
    let (session, token) = entry.value();
    session
        .upgrade()
        .is_some_and(|session| !session.is_closed())
        .then(|| token.clone())
}

/// For a test: the closing token a turn of the session open under `handle` is given now.
#[cfg(test)]
pub(super) fn closing_token_of(handle: &str) -> Option<CancellationToken> {
    let entry = sessions().get(handle)?.clone();
    closing_token(&entry.host.closing, entry.session.id())
}

fn opened(host: Arc<HostEntry>, session: Arc<Session>, last_sequence: u64) -> Value {
    let id = session.id().to_string();
    {
        let mut token = host
            .closing
            .entry(id.clone())
            .or_insert_with(|| (Weak::new(), CancellationToken::new()));
        if !std::ptr::eq(token.0.as_ptr(), Arc::as_ptr(&session)) {
            *token = (Arc::downgrade(&session), CancellationToken::new());
        }
    }
    let handle = super::next_handle("agent_session");
    sessions().insert(handle.clone(), Arc::new(SessionEntry { host, session }));
    json!({"handle": handle, "session_id": id, "last_sequence": last_sequence})
}

fn start(args: &Value) -> Result<Value, String> {
    let agent = args
        .get("agent")
        .ok_or_else(|| invalid_argument("agent is required (the agent definition)"))?;
    let options: SessionOptions = match args.get("options") {
        None | Some(Value::Null) => SessionOptions::default(),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| invalid_request(format!("invalid session options: {error}")))?,
    };
    let host = host_of(agent)?;
    let session = super::run_on_shared_ffi_runtime_no_enter({
        let host = host.host.clone();
        async move { host.start_session(options).await }
    })?
    .map_err(ui_error)?;
    let last = session.last_sequence();
    Ok(opened(host, session, last))
}

fn load(args: &Value) -> Result<Value, String> {
    let agent = args
        .get("agent")
        .ok_or_else(|| invalid_argument("agent is required (the agent definition)"))?;
    let id = string_field(args, "session_id")?.to_string();
    let servers: Option<Vec<McpServerSpec>> = match args.get("mcp_servers") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value(value.clone())
                .map_err(|error| invalid_request(format!("invalid mcp_servers: {error}")))?,
        ),
    };
    let host = host_of(agent)?;
    let loaded = super::run_on_shared_ffi_runtime_no_enter({
        let host = host.host.clone();
        async move { host.load_session(&id, servers).await }
    })?
    .map_err(ui_error)?;
    Ok(opened(host, loaded.session, loaded.last_sequence))
}

/// The stream event a session event is to an agent stream: `event_type` is the kind, `data` the payload.
fn stream_event(event: &CoreEvent) -> Value {
    let tool_call_id = event
        .payload
        .get("tool_call_id")
        .or_else(|| {
            event
                .kind
                .starts_with("tool_")
                .then(|| event.payload.get("id"))
                .flatten()
        })
        .and_then(Value::as_str);
    let mut value = json!({
        "event_type": event.kind,
        "data": event.payload,
        "event_id": event.event_id,
        "session_id": event.session_id,
        "sequence": event.sequence,
    });
    if let Some(id) = tool_call_id {
        value["tool_call_id"] = json!(id);
    }
    value
}

fn prompt(args: &Value, parts: bool) -> Result<Value, String> {
    let (_, entry) = session_handle(args)?;
    let content: Vec<ContentPart> = if parts {
        let value = args
            .get("parts")
            .filter(|value| value.is_array())
            .ok_or_else(|| invalid_argument("parts is required (an array of content parts)"))?;
        serde_json::from_value(value.clone())
            .map_err(|error| invalid_request(format!("invalid content part: {error}")))?
    } else {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_argument("text is required (a string)"))?;
        vec![ContentPart::Text {
            text: text.to_string(),
        }]
    };
    let session = entry.session.clone();
    // The turn keeps its session open until its stream was read to the end, or closed or released: a
    // session whose SDK object was collected (`handle.release`) while its stream is read closes then.
    // Held until the reader saw the end, not until the turn ended, so how fast an SDK reads cannot
    // close the session under a reader that has not reached the end yet.
    let pins = super::handles::Pins::of(&json!({ "handle": args.get("handle") }));
    // The thread that reads the turn starts first: with none, the prompt fails before the session
    // records anything. It is given its work once there is a turn.
    let (work, given) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
    super::spawn_thread("ish-session-prompt", move || {
        if let Ok(read_turn) = given.recv() {
            read_turn();
        }
    })?;
    let turn =
        super::run_on_shared_ffi_runtime_no_enter(async move { session.prompt(content).await })?
            .map_err(ui_error)?;
    let (handle, agent_stream) = stream::open_attached();
    let stream_closed = CancellationToken::new();
    agent_stream.link_cancellation(stream_closed.clone());
    let mut cursor = turn.into_cursor();
    let _ = work.send(Box::new(move || {
        let runtime = super::shared_ffi_runtime().handle().clone();
        let mut pins = Some(pins);
        let mut outcome: Option<Result<Value, String>> = None;
        loop {
            let next = if pins.is_some() {
                runtime.block_on(async {
                    tokio::select! {
                        event = cursor.next() => Some(event),
                        () = stream_closed.cancelled() => None,
                    }
                })
            } else {
                Some(runtime.block_on(cursor.next()))
            };
            let Some(next) = next else {
                // Nobody reads the turn any more: it no longer keeps its session open.
                pins = None;
                continue;
            };
            let Some(event) = next else {
                break;
            };
            if event.kind == kind::TURN_END {
                outcome = Some(turn_outcome(&event.payload));
            }
            if agent_stream.is_closed() {
                pins = None;
                if outcome.is_some() {
                    break;
                }
                continue;
            }
            agent_stream.push(stream_event(&event));
            if outcome.is_some() {
                break;
            }
        }
        let outcome = outcome.unwrap_or_else(|| {
            Err(coded_error(
                "stream_cancelled",
                "the session closed before the turn ended",
            ))
        });
        agent_stream.record_outcome(&outcome);
        agent_stream.finish_and_wait_drained();
        drop(pins);
    }));
    Ok(json!({"stream": handle}))
}

/// A turn's outcome as the run response of an agent stream (`agent.stream.result`), or its failure.
fn turn_outcome(payload: &Value) -> Result<Value, String> {
    let reason = payload
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let message = payload.get("message").and_then(Value::as_str);
    let stop = match reason {
        "end_turn" | "length_error" | "max_turns" | "cancelled" | "refusal" | "empty_final" => {
            reason
        }
        "context_overflow" => {
            return Err(ui_error(UiError::new(
                UiErrorCode::ContextOverflow,
                message.unwrap_or("the conversation no longer fits the model's context window"),
            )))
        }
        "interrupted" => {
            return Err(ui_error(
                UiError::new(
                    UiErrorCode::Interrupted,
                    message.unwrap_or("the turn was interrupted"),
                )
                .with_details(json!({"stop_reason": "interrupted"})),
            ))
        }
        _ => {
            return Err(ui_error(UiError::new(
                UiErrorCode::ModelFailure,
                message.unwrap_or("the model call failed"),
            )))
        }
    };
    let mut response = json!({
        "trace_id": "",
        "content": "",
        "history": [],
        "tool_calls_count": 0,
        "duration_ms": 0,
        "total_tokens": 0,
        "prompt_tokens": 0,
        "completion_tokens": 0,
        "reasoning_tokens": 0,
        "total_cost_usd": 0.0,
        "cost_estimate_complete": true,
        "verification": {
            "status": "not_configured",
            "structured_output_configured": false,
            "structured_output_validated": false,
            "expected_artifacts": [],
            "missing_artifacts": [],
        },
        "warnings": [],
        "background_jobs": [],
    });
    let object = response.as_object_mut().expect("object");
    if let Some(result) = payload.get("result").and_then(Value::as_object) {
        for (key, value) in result {
            if key == "jobs" {
                let jobs: Vec<JobInfo> = serde_json::from_value(value.clone()).unwrap_or_default();
                object.insert(
                    "background_jobs".into(),
                    Value::Array(jobs.iter().map(job_of).collect()),
                );
            } else if !value.is_null() {
                object.insert(key.clone(), value.clone());
            }
        }
    }
    object.insert("stop_reason".into(), json!(stop));
    Ok(response)
}

/// A job as the run result type `Job` reports it. The session's own job record has no call, run,
/// process group or log; its `id` is the `job_id` of the session's job events.
fn job_of(info: &JobInfo) -> Value {
    let tracking = match info.tracking.as_deref() {
        Some(known @ ("subreaper" | "session" | "job_object" | "process_group")) => known,
        _ => {
            if cfg!(target_os = "linux") {
                "subreaper"
            } else if cfg!(target_os = "macos") {
                "session"
            } else if cfg!(windows) {
                "job_object"
            } else {
                "process_group"
            }
        }
    };
    json!({
        "id": info.job_id,
        "call_id": "",
        "run_id": null,
        "pid": info.pid.max(0),
        "pgid": null,
        "command": info.command,
        "started_at": info.started_at.max(0),
        "state": info.state,
        "exit_code": info.exit_code,
        "signal": null,
        "tracking": tracking,
        "unattributed": true,
        "log_path": info.log_path,
    })
}

fn events(args: &Value) -> Result<Value, String> {
    let (_, entry) = session_handle(args)?;
    let after =
        match args.get("after_sequence") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64().ok_or_else(|| {
                invalid_argument("after_sequence must be a non-negative integer")
            })?),
        };
    let cursor = entry.session.events(after);
    let handle = format!("{EVENTS_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let session_handle = string_field(args, "handle")?.to_string();
    event_streams().insert(
        handle.clone(),
        Arc::new(EventsEntry {
            cursor: tokio::sync::Mutex::new(cursor),
            closed: CancellationToken::new(),
            _pins: super::handles::Pins::of(&json!({ "handle": session_handle })),
            session_handle,
            session: entry.session.clone(),
        }),
    );
    Ok(json!({"stream": handle}))
}

fn events_advance(args: &Value) -> Result<Value, String> {
    let handle = string_field(args, "stream")?;
    let entry = event_streams()
        .get(handle)
        .map(|entry| entry.clone())
        .ok_or_else(|| coded_error("stream_closed", "the stream is closed"))?;
    // A pull made under a call's token ends when that token fires.
    let cancellation = super::call_cancellation().unwrap_or_default();
    let event = super::run_on_shared_ffi_runtime_no_enter(async move {
        let mut cursor = entry.cursor.lock().await;
        // The events already logged come first: the cursor reads them without waiting.
        tokio::select! {
            biased;
            event = cursor.next() => Ok(event),
            () = entry.closed.cancelled() => Ok(None),
            () = orphaned(&entry) => Ok(None),
            () = cancellation.cancelled() => Err("operation cancelled".to_owned()),
        }
    })??;
    match event {
        Some(event) => {
            Ok(json!({"event": serde_json::to_value(&event).map_err(|e| e.to_string())?}))
        }
        None => Ok(json!({"event": null})),
    }
}

fn answer_permission(args: &Value) -> Result<Value, String> {
    let request_id = string_field(args, "request_id")?.to_string();
    let option_id = string_field(args, "option_id")?.to_string();
    with_session(args, |session| {
        session
            .answer_permission(&request_id, &option_id)
            .map_err(ui_error)?;
        Ok(json!({}))
    })
}

fn set_mode(args: &Value) -> Result<Value, String> {
    let mode = string_field(args, "mode")?.to_string();
    with_session(args, |session| {
        session.set_mode(&mode).map_err(ui_error)?;
        Ok(json!({"mode": session.mode().as_str()}))
    })
}

fn set_config(args: &Value) -> Result<Value, String> {
    let key = string_field(args, "key")?.to_string();
    let value = args
        .get("value")
        .cloned()
        .ok_or_else(|| invalid_argument("value is required"))?;
    with_session(args, |session| {
        let option = session.set_config(&key, value).map_err(ui_error)?;
        Ok(json!({"option": option}))
    })
}

fn end_job(args: &Value) -> Result<Value, String> {
    let job_id = string_field(args, "job_id")?.to_string();
    with_session(args, |session| {
        let ended = session.end_job(&job_id).map_err(ui_error)?;
        Ok(json!({
            "job_id": ended.job_id,
            "exit_code": ended.exit_code,
            "signal": ended.signal,
        }))
    })
}

// --- servers -----------------------------------------------------------------------------------

fn serve_acp(args: &Value) -> Result<Value, String> {
    let agent = args
        .get("agent")
        .ok_or_else(|| invalid_argument("agent is required (the agent definition)"))?;
    let extra: Vec<String> = match args.get("auth_env_names") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| {
                name.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid_argument("auth_env_names must be an array of strings"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(invalid_argument(
                "auth_env_names must be an array of strings",
            ))
        }
    };
    let host = host_of(agent)?;
    let mut config = crate::engine::acp::AcpServerConfig::new(host.host.clone());
    config.add_auth_env_names(extra);
    let served = super::run_on_shared_ffi_runtime_no_enter(async move {
        let _keep = host;
        crate::engine::acp::serve_acp_stdio(config).await
    })?;
    served.map_err(|error| format!("the ACP server failed: {error}"))?;
    Ok(json!({}))
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn serve_http(args: &Value) -> Result<Value, String> {
    let agent = args
        .get("agent")
        .ok_or_else(|| invalid_argument("agent is required (the agent definition)"))?;
    let options = match args.get("options") {
        None | Some(Value::Null) => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return Err(invalid_argument("options must be an object")),
    };
    let mut server_options = crate::session_http::SessionHttpOptions::default();
    for (key, value) in options.as_object().into_iter().flatten() {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "host" => {
                server_options.host = value
                    .as_str()
                    .ok_or_else(|| invalid_argument("host must be a string"))?
                    .to_string()
            }
            "port" => {
                server_options.port = value
                    .as_u64()
                    .and_then(|port| u16::try_from(port).ok())
                    .ok_or_else(|| invalid_argument("port must be an integer from 0 to 65535"))?
            }
            "auth_token" => {
                let token = value
                    .as_str()
                    .ok_or_else(|| invalid_argument("auth_token must be a string"))?;
                if token.trim().is_empty() {
                    return Err(invalid_argument(
                        "auth_token must not be empty (leave it unset to serve without a token)",
                    ));
                }
                server_options.auth_token = Some(token.to_string())
            }
            "max_body_bytes" => {
                server_options.max_body_bytes = value
                    .as_u64()
                    .and_then(|bytes| usize::try_from(bytes).ok())
                    .ok_or_else(|| {
                        invalid_argument("max_body_bytes must be a non-negative integer")
                    })?
            }
            "request_timeout_seconds" => {
                let seconds = value
                    .as_f64()
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.1)
                    .ok_or_else(|| {
                        invalid_argument("request_timeout_seconds must be a number of at least 0.1")
                    })?;
                server_options.head_timeout = std::time::Duration::from_secs_f64(seconds);
            }
            "max_connections" => {
                server_options.max_connections = value
                    .as_u64()
                    .and_then(|count| usize::try_from(count).ok())
                    .filter(|count| *count >= 2)
                    .ok_or_else(|| {
                        invalid_argument("max_connections must be an integer of at least 2")
                    })?
            }
            "keepalive_seconds" => {
                let seconds = value
                    .as_f64()
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                    .ok_or_else(|| {
                        invalid_argument("keepalive_seconds must be a non-negative number")
                    })?;
                if seconds > 0.0 {
                    server_options.keepalive_interval = std::time::Duration::from_secs_f64(seconds);
                }
            }
            other => {
                return Err(invalid_request(format!(
                    "the session HTTP server has no option '{other}'"
                )))
            }
        }
    }
    if !is_loopback(&server_options.host)
        && server_options
            .auth_token
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err(invalid_request(
            "binding beyond loopback needs an auth_token",
        ));
    }
    let host = host_of(agent)?;
    let api = crate::engine::http_api::SessionApi::new(
        host.host.clone(),
        crate::engine::http_api::ApiPolicy {
            allow_agent_options: false,
            legacy_session_routes: false,
        },
    );
    let server = super::run_on_shared_ffi_runtime_no_enter(async move {
        crate::session_http::start(api, server_options).await
    })?
    .map_err(invalid_request)?;
    let address = server.address();
    let host_text = address.ip().to_string();
    let port = address.port();
    let handle = format!("{HTTP_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let answer = address_answer(&host_text, port, Some(&handle));
    http_servers().insert(
        handle,
        Arc::new(HttpEntry {
            server: Mutex::new(Some(server)),
            _host: host,
            host: host_text,
            port,
        }),
    );
    Ok(answer)
}

fn address_answer(host: &str, port: u16, handle: Option<&str>) -> Value {
    let url_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let mut answer = Map::new();
    if let Some(handle) = handle {
        answer.insert("handle".into(), json!(handle));
    }
    answer.insert("host".into(), json!(host));
    answer.insert("port".into(), json!(port));
    answer.insert("url".into(), json!(format!("http://{url_host}:{port}")));
    Value::Object(answer)
}

fn http_address(args: &Value) -> Result<Value, String> {
    let handle = string_field(args, "handle")?;
    let entry = http_servers()
        .get(handle)
        .map(|entry| entry.clone())
        .ok_or_else(|| {
            invalid_argument(format!(
                "Invalid agent HTTP server handle '{handle}' (closed or never opened)"
            ))
        })?;
    Ok(address_answer(&entry.host, entry.port, None))
}

// --- handle.close ------------------------------------------------------------------------------

/// Whether a session, session event stream or session HTTP server handle is open.
pub(super) fn is_open(handle: &str) -> bool {
    sessions().contains_key(handle)
        || event_streams().contains_key(handle)
        || http_servers().contains_key(handle)
}

/// `handle.close` of a session, session event stream or session HTTP server handle. False when the
/// handle is unknown or already released.
pub(super) fn close_handle(handle: &str) -> bool {
    if handle.starts_with(SESSION_PREFIX) {
        let Some((_, entry)) = sessions().remove(handle) else {
            return false;
        };
        let closing = entry
            .host
            .closing
            .remove_if(entry.session.id(), |_, (session, _)| {
                std::ptr::eq(session.as_ptr(), Arc::as_ptr(&entry.session))
            });
        if let Some((_, (_, closing))) = closing {
            closing.cancel();
        }
        let session = entry.session.clone();
        let _ = super::run_on_shared_ffi_runtime_no_enter(async move { session.close().await });
        return true;
    }
    if handle.starts_with(EVENTS_PREFIX) {
        return match event_streams().remove(handle) {
            Some((_, entry)) => {
                entry.closed.cancel();
                true
            }
            None => false,
        };
    }
    if handle.starts_with(HTTP_PREFIX) {
        let Some((_, entry)) = http_servers().remove(handle) else {
            return false;
        };
        if let Some(server) = entry.server.lock().take() {
            let _ = super::run_on_shared_ffi_runtime_no_enter(async move { server.close().await });
        }
        return true;
    }
    false
}

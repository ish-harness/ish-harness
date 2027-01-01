//! `session.*` operations: long-lived agent sessions (`Agent.start_session` / `load_session`), their
//! event log, the ACP server on stdio and the session HTTP server.
//!
//! One [`SessionHost`] serves every session of an agent definition (the same definition and store
//! share one host while a session, an ACP server or an HTTP server of it is open). A session handle
//! (`agent_session_*`) is released by `handle.close`, which also closes the session in its host when
//! no other handle has it open (its stored log stays loadable). `session.prompt` returns an agent stream whose events are the turn's
//! events and whose result is the turn's run response; `session.events` returns a stream of the
//! full session log (`session_events_*`), read with `session.events.advance`.

use super::agent_host::{self, AgentHost, TurnHost};
use super::agent_request::{context_handle, skill_handle};
use super::handles::UniversalHandleRegistry;
use super::{
    agent_definition, coded_error, coded_error_with_details, completion, invalid_argument, loops,
    stream,
};
use crate::engine::session::commands::{SkillInfo, WorkspaceCommands};
use crate::engine::session::features::Features;
use crate::engine::session::{
    CommandPlaces, EventCursor, FnSessionFactory, LoadOptions, NoJobs, Session, SessionFiles,
    SessionHost, SessionHostConfig, SessionStore, SupervisedJobs, TurnAgent, TurnBuild, TurnHooks,
};
use crate::sandbox::LocalSandbox;
use dashmap::DashMap;
use ish_data_plane::events::{
    kind, ConfigOption, ContentPart, CoreEvent, JobInfo, McpServerSpec, SessionOptions, UiError,
    UiErrorCode,
};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tokio_util::sync::CancellationToken;

mod trajectory;

/// Prefix of a session handle.
pub(super) const SESSION_PREFIX: &str = "agent_session_";
/// Prefix of a session event stream handle (`session.events`).
pub(super) const EVENTS_PREFIX: &str = "session_events_";
/// Prefix of a session HTTP server handle (`session.serve_http`).
pub(super) const HTTP_PREFIX: &str = "session_http_";

/// The host of one agent definition: the session store, the factory and the resources (skill
/// catalogs, MCP transports) the definition's string members created.
pub(super) struct HostEntry {
    host: SessionHost,
    definition: Definition,
    _resources: agent_definition::RunResources,
    /// Every handle the definition names stays open while a session or server of it lives, even when
    /// the SDK objects that own them are collected (`handle.release`): each turn resolves them again.
    _pins: super::handles::Pins,
}

pub(super) struct SessionEntry {
    pub(super) host: Arc<HostEntry>,
    pub(super) session: Arc<Session>,
    /// The SDK handle owns the session: an HTTP server does not close it when it closes or when the
    /// session is idle.
    /// The handle's hold on its session, given up when the handle is closed (or dropped).
    hold: parking_lot::Mutex<Option<crate::engine::session::SessionHold>>,
}

/// The log a stream reads, and the event it answered last (a pull that does not name it in `after` gets it again).
struct EventLog {
    cursor: EventCursor,
    last: Option<CoreEvent>,
    /// The `sequence` `last` was answered with, which a pull names in `after` once its caller has the
    /// event; 0 before the first. The event's own sequence, but for the reader's report of a failed
    /// read: that repeats the sequence of the event before it, so it is named by the next number and
    /// is not taken as delivered until a pull names that.
    named: u64,
    /// The `named` of the event answered before `last`, 0 for none.
    before: u64,
}

struct EventsEntry {
    log: tokio::sync::Mutex<EventLog>,
    closed: CancellationToken,
    /// The session handle whose log this stream reads, and the session.
    session_handle: String,
    session: Arc<Session>,
    /// The session stays open while its log is read, even when its SDK object was collected
    /// (`handle.release`): it closes when this stream is closed or released. The stream itself ends
    /// once such a session can produce no more events ([`orphaned`]), so neither keeps the other.
    _pins: super::handles::Pins,
}

/// Resolves once the session `entry` reads can produce no more events: its handle was released (the
/// SDK object is gone, so no one can prompt it), nothing but event streams of its own keeps it open
/// (no HTTP server serving it, no operation running on it) and no turn is in progress. The stream
/// then ends after the events already logged, its consumer's loop ends, and closing or releasing
/// the stream closes the session.
///
/// It looks only when that may have changed: a pin of the handle dropped, its release arrived
/// ([`super::handles::watch_pins`]), or a turn ended; never on a timer.
async fn orphaned(entry: &EventsEntry) {
    let watch = super::handles::watch_pins(&entry.session_handle);
    loop {
        let pins_changed = watch.changed().notified();
        let turn_over = entry.session.turn_over().notified();
        tokio::pin!(pins_changed, turn_over);
        // registered before the look, so a change during it is not missed
        pins_changed.as_mut().enable();
        turn_over.as_mut().enable();
        super::test_pause::at("events.orphan_check", &entry.session_handle);
        if !entry.session.turn_running() && super::handles::release_pending(&entry.session_handle) {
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
        tokio::select! {
            () = pins_changed => {}
            () = turn_over => {}
        }
    }
}

struct HttpEntry {
    server: Mutex<Option<crate::session_http::SessionHttpServer>>,
    _host: Arc<HostEntry>,
    host: String,
    port: u16,
}

/// The agent's skills and context store, as its handles have them when a command asks.
struct AgentWorkspace(Arc<Value>);

impl WorkspaceCommands for AgentWorkspace {
    fn skills(&self) -> Vec<SkillInfo> {
        let catalog = skill_handle(&self.0).and_then(|handle| {
            let found = super::global_registry().skills.get(handle)?;
            Some(found.clone())
        });
        let skills = catalog.map(|catalog| catalog.list()).unwrap_or_default();
        let info = |(name, description)| SkillInfo { name, description };
        skills.into_iter().map(info).collect()
    }

    fn context(&self) -> Vec<(String, Value)> {
        let store = context_handle(&self.0).and_then(|handle| {
            let found = super::global_registry().contexts.get(handle)?;
            Some(found.clone())
        });
        let entries = store.map(|store| store.list()).unwrap_or_default();
        let entry = entries.into_iter().map(|entry| (entry.key, entry.value));
        entry.collect()
    }
}

/// What the turns of an agent's sessions are built from.
struct Definition {
    prepared: Arc<Value>,
    features: Features,
    options: Vec<ConfigOption>,
    /// The definition's model is a cascade: its sessions have no `model` option.
    cascade: bool,
    model_api: String,
    auth_env_names: Vec<String>,
    places: CommandPlaces,
    tools_root: Option<Result<PathBuf, String>>,
    secret_env_names: Vec<String>,
}

impl Definition {
    /// Builds the turns, with the functions of the host in `functions`.
    fn factory(&self, functions: Option<Arc<AgentHost>>) -> FnSessionFactory {
        let handle = functions.as_ref().map(|host| host.handle().to_string());
        let functions_model =
            matches!(&functions, Some(host) if host.has(completion::HANDLER_MODEL));
        // The host's own model handler signs in on its own.
        let auth_env_names = match &functions {
            Some(host) if host.has(completion::HANDLER_MODEL) => Vec::new(),
            _ => self.auth_env_names.clone(),
        };
        let features = self.features;
        let prepared = self.prepared.clone();
        let mut factory = FnSessionFactory::new(move |build: &TurnBuild<'_>| {
            build_turn(
                &prepared,
                features,
                super::global_registry(),
                functions.as_ref(),
                build,
            )
        });
        let prepared = self.prepared.clone();
        factory.secrets = Arc::new(move || crate::models::config::secrets_in(&prepared));
        factory.workspace = Arc::new(AgentWorkspace(self.prepared.clone()));
        factory.options = self.options.clone();
        factory.fixed_model = self.cascade.then(|| {
            "the agent's model is a cascade: its members are set in the agent's definition".into()
        });
        let (prepared, api) = (self.prepared.clone(), self.model_api.clone());
        let host_model = functions_model;
        factory.model_reader = Some(Arc::new(move |chosen: &str| {
            read_model(&prepared, &api, chosen, host_model).map_err(super::plain_text)
        }));
        factory.places = self.places.clone();
        factory.auth_env_names = auth_env_names;
        // an agent without a name keeps its rules with the other agents without one
        factory.rules_owner = self.prepared["name"].as_str().map(str::to_string);
        factory.functions = handle;
        factory.files = session_files(&self.prepared, super::global_registry());
        factory.tools_root = self.tools_root.clone();
        factory.secret_env_names = self.secret_env_names.clone();
        let prepared = self.prepared.clone();
        factory.folder = Some(Arc::new(move |cwd: &str| {
            session_folder(&prepared, super::global_registry(), cwd).map_err(|reason| {
                UiError::new(UiErrorCode::InvalidArgument, super::plain_text(reason))
            })
        }));
        factory
    }
}

impl HostEntry {
    /// The host of the definition's sessions; those opened through it call `functions`.
    pub(super) fn host(&self) -> &SessionHost {
        &self.host
    }

    pub(super) fn serving(&self, functions: Option<Arc<AgentHost>>) -> SessionHost {
        self.host
            .with_factory(Arc::new(self.definition.factory(functions)))
    }

    /// For a session that no function of the host serves; refused when the definition needs one.
    pub(super) fn without_functions(&self) -> Result<SessionHost, String> {
        check_host_members(&self.definition.prepared, None)?;
        Ok(self.serving(None))
    }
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
        "session.jobs" => with_session(args, |session| Ok(json!({"jobs": session.jobs()}))),
        "session.end_job" => end_job(args),
        "session.trajectory" => trajectory::export(args),
        "session.serve_acp" => serve_acp(args),
        "session.serve_http" => serve_http(args),
        "session.http.address" => http_address(args),
        _ => return super::session_ops::dispatch(op, args),
    })
}

// --- errors ------------------------------------------------------------------------------------

pub(super) fn ui_error(error: UiError) -> String {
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

pub(super) fn string_field<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value),
        _ => Err(invalid_argument(format!(
            "{name} is required (a non-empty string)"
        ))),
    }
}

// --- the host of an agent definition -----------------------------------------------------------

/// Refuse, naming it, a member of an agent definition no session can serve: a persistence object of the
/// host (a session keeps its own log in its store), and a function of the host when the request names
/// no way to call it.
fn check_host_members(prepared: &Value, functions: Option<&AgentHost>) -> Result<(), String> {
    let present = |key: &str| match prepared.get(key) {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(members)) => !members.is_empty(),
        Some(_) => true,
    };
    if present("host_persistence") {
        return Err(invalid_argument(
            "persistence_hooks: a session cannot be kept through the hooks of a persistence object; \
             it keeps its own log (leave them out, or name a store with persistence)",
        ));
    }
    let unserved = |member: &str| {
        invalid_argument(format!(
            "{member}: it runs in the host, and the request names no agent_host that serves it"
        ))
    };
    if functions.is_none() {
        for key in ["workflows", "host_subagents", "registered_tools"] {
            if present(key) {
                return Err(unserved(key));
            }
        }
        let host_tool = prepared
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|tool| {
                tool.get("operation")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            });
        if let Some(tool) = host_tool {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            return Err(unserved(&format!("tools: tool '{name}'")));
        }
    }
    let host_draft = prepared
        .pointer("/speculative_draft_model/host")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if host_draft && !functions.is_some_and(|host| host.has(completion::HANDLER_DRAFT_MODEL)) {
        return Err(unserved("speculative_draft_model"));
    }
    Ok(())
}

/// The file of the agent's session store. A persistence handle that is not open, or that keeps its records
/// in PostgreSQL, is refused: the sessions would otherwise be written to the default store, not the one the
/// agent names.
fn store_path_of(prepared: &Value) -> Result<PathBuf, String> {
    let handle = prepared.get("persistence_handle").and_then(Value::as_str);
    let registry = super::global_registry();
    if handle.is_some_and(|handle| !registry.persistence.contains_key(handle)) {
        return Err(crate::ffi::invalid_argument("Invalid persistence handle"));
    }
    if handle.is_some_and(super::persistence::is_postgres_handle) {
        return Err(crate::ffi::invalid_argument(
            "persistence: sessions of the Session API are kept in SQLite, not in PostgreSQL; name a \
             SQLite persistence or leave persistence out",
        ));
    }
    Ok(handle
        .and_then(super::persistence::db_path_of)
        .unwrap_or_else(crate::engine::session::default_store_path))
}

/// A session's agent is read again for every turn, so what belongs to one run would apply again each time:
/// an approval meant for one call would never be used up.
fn refuse_per_run_members(agent: &Value) -> Result<(), String> {
    let held = agent_definition::AgentRunRequest::PER_RUN_MEMBERS
        .iter()
        .find(|member| agent.get(**member).is_some_and(|value| !value.is_null()));
    match held {
        Some(member) => Err(super::invalid_argument(format!(
            "{member} belongs to one run: a session's agent cannot hold it"
        ))),
        None => Ok(()),
    }
}

pub(super) fn host_of(
    agent: &Value,
    functions: Option<&AgentHost>,
    to_open: bool,
) -> Result<Arc<HostEntry>, String> {
    if !agent.is_object() {
        return Err(invalid_argument(
            "agent must be an object (the agent definition)",
        ));
    }
    // Taken first, so a host that fails to start drops them on its way out.
    let pins = super::handles::Pins::of(agent);
    let host_model = functions.is_some_and(|host| host.has(completion::HANDLER_MODEL));
    let agent = &super::request_walk::agent(agent.clone())?;
    // A session that is opened or served is refused what a run refuses, then and not at its first turn. One that
    // is listed, searched or deleted runs nothing: only the definition's form is read.
    if to_open {
        refuse_per_run_members(agent)?;
        agent_definition::checked_agent(agent, host_model)?;
    }
    let mut prepared = agent_definition::prepare_agent_request_for(agent, host_model)?;
    check_host_members(&prepared, functions)?;
    let path = store_path_of(&prepared)?;
    let key = format!("{}|{}", path.display(), agent);
    if let Some(found) = hosts().lock().get(&key).and_then(Weak::upgrade) {
        return Ok(found);
    }
    let resources = agent_definition::RunResources::acquire(&mut prepared)?;
    let store = SessionStore::open(&path)
        .map_err(|error| format!("cannot open the session store {}: {error}", path.display()))?;
    let named = prepared["model"].as_object().map_or("", named_model);
    // An agent without a model is run with the default one: that is the value the option has and takes.
    let model_name = match named {
        "" if !host_model && prepared.pointer("/model/providers").is_none() => "gpt-4o-mini",
        named => named,
    }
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
    let sandboxes = agent_sandboxes(&prepared, registry);
    let folders = sandboxes.iter().map(|sandbox| sandbox.root_dir.clone());
    let places = CommandPlaces {
        folders: folders.collect(),
        ..CommandPlaces::default()
    };
    let job_controllers = sandbox_job_controllers(&prepared, registry);
    let separate = separate_sandboxes(&prepared, registry);
    // The one folder the agent's file tools work in, for the rules and the settings files.
    let mut roots: Vec<PathBuf> = sandboxes
        .iter()
        .map(|s| std::path::absolute(&s.root_dir).unwrap_or_else(|_| s.root_dir.clone()))
        .collect();
    roots.dedup();
    let tools_root = match roots.len() {
        0 => None,
        1 => roots.pop().map(Ok),
        _ => Some(Err(crate::ffi::invalid_argument(
            "the agent's sandboxes work in different folders",
        ))),
    };
    let secret_env_names = sandboxes.iter().flat_map(|s| s.secret_env_vars.clone());
    let secret_env_names: Vec<String> = secret_env_names.collect();
    let features = features_of(&prepared, registry);
    let cascade = !host_model
        && prepared
            .pointer("/model/providers")
            .is_some_and(Value::is_array);
    let mut options = vec![ConfigOption::effort(&configured_effort(&prepared))];
    if !cascade {
        let model = ConfigOption::model("The model the session's turns call.", &model_name, vec![]);
        options.insert(0, model);
    }
    options.extend(features.options());
    let definition = Definition {
        prepared: Arc::new(prepared),
        features,
        options,
        cascade,
        model_api: provider.to_string(),
        auth_env_names,
        places,
        tools_root,
        secret_env_names,
    };
    // The session's background jobs are the ones its turns' `bash` calls start under the agent's sandboxes'
    // job supervisors: listed, ended and, after a restart, taken over through them.
    let jobs: Arc<dyn crate::engine::session::JobHost> = if cfg!(any(unix, windows)) {
        let supervised = SupervisedJobs::new();
        for controller in &job_controllers {
            supervised.attach(controller);
        }
        if separate.is_empty() {
            supervised
        } else {
            crate::engine::session::SandboxJobs::new(supervised, separate)
        }
    } else {
        Arc::new(NoJobs)
    };
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: Arc::new(definition.factory(None)),
        jobs,
    });
    let entry = Arc::new(HostEntry {
        host,
        definition,
        _resources: resources,
        _pins: pins,
    });
    let mut map = hosts().lock();
    map.retain(|_, host| host.strong_count() > 0);
    map.insert(key, Arc::downgrade(&entry));
    Ok(entry)
}

/// The sandbox handles an agent definition names, its own tools' first.
fn sandbox_handles(prepared: &Value) -> Vec<String> {
    fn walk(value: &Value, handles: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, item) in map {
                    if matches!(key.as_str(), "handle" | "sandbox_handle") {
                        if let Some(handle) = item.as_str().map(str::to_string) {
                            if !handles.contains(&handle) {
                                handles.push(handle);
                            }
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
    walk(&prepared["tools"], &mut handles);
    walk(prepared, &mut handles);
    handles
}

/// The job supervisors of the agent's sandboxes.
fn sandbox_job_controllers(
    prepared: &Value,
    reg: &UniversalHandleRegistry,
) -> Vec<ish_caps::jobs::JobController> {
    agent_sandboxes(prepared, reg)
        .iter()
        .filter_map(|sandbox| sandbox.job_controller())
        .collect()
}

/// The sandboxes the agent's tools use.
fn agent_sandboxes(prepared: &Value, reg: &UniversalHandleRegistry) -> Vec<LocalSandbox> {
    sandbox_handles(prepared)
        .iter()
        .filter_map(|handle| reg.sandboxes.get(handle)?.local().cloned())
        .collect()
}

/// The agent's sandboxes that are not folders of this machine.
fn separate_sandboxes(
    prepared: &Value,
    reg: &UniversalHandleRegistry,
) -> Vec<crate::caps::backend::SeparateSandbox> {
    sandbox_handles(prepared)
        .iter()
        .filter_map(|handle| reg.sandboxes.get(handle)?.separate().cloned())
        .collect()
}

/// Where the files are that the agent's tools change.
fn session_files(prepared: &Value, reg: &UniversalHandleRegistry) -> SessionFiles {
    let separate = separate_sandboxes(prepared, reg);
    let is_open = |handle: &String| reg.sandboxes.contains_key(handle);
    let all = sandbox_handles(prepared)
        .iter()
        .filter(|handle| is_open(handle))
        .count();
    match separate.as_slice() {
        [] => SessionFiles::Machine,
        [only] if all == 1 => SessionFiles::Sandbox(only.clone()),
        _ if all == separate.len() => SessionFiles::Several(separate),
        _ => SessionFiles::Several(Vec::new()),
    }
}

/// The folder a session works in when it asks for `cwd`: an absolute path. A relative one starts at
/// the root of the agent's first sandbox. It must be a folder of every sandbox of the agent; an agent without one takes any
/// existing folder.
fn session_folder(
    prepared: &Value,
    reg: &UniversalHandleRegistry,
    cwd: &str,
) -> Result<String, String> {
    let separate = separate_sandboxes(prepared, reg);
    if let Some(first) = separate.first() {
        let folder = first.session_folder(cwd)?;
        for sandbox in &separate[1..] {
            sandbox.session_folder(&folder)?;
        }
        if !sandbox_job_controllers(prepared, reg).is_empty() {
            return Err(crate::ffi::invalid_argument("an agent whose sandboxes are partly folders of this machine and partly not takes no cwd"));
        }
        return Ok(folder);
    }
    let mut sandboxes = sandbox_handles(prepared)
        .into_iter()
        .filter_map(|handle| reg.sandboxes.get(&handle)?.local().cloned());
    let folder = match sandboxes.next() {
        Some(sandbox) => sandbox.with_working_dir(cwd)?.working_dir().to_path_buf(),
        None => ish_data_plane::paths::canonicalize(cwd)
            .ok()
            .filter(|folder| folder.is_dir())
            .ok_or_else(|| {
                crate::ffi::invalid_argument(format!("cwd '{cwd}' is not an existing folder"))
            })?,
    };
    let folder = folder.to_string_lossy().into_owned();
    for sandbox in sandboxes {
        sandbox.with_working_dir(&folder)?;
    }
    // An absolute path stays as it was given: a client finds its sessions by it.
    Ok(if std::path::Path::new(cwd).is_absolute() {
        cwd.to_string()
    } else {
        folder
    })
}

/// Has the sandbox tools of a turn, its subagents' included, work for `session`, and in `folder` when it has one.
fn work_in(value: &mut Value, session: &str, folder: Option<&str>) {
    match value {
        Value::Object(map) => {
            let file_tool = map
                .get("operation")
                .and_then(Value::as_str)
                .is_some_and(super::sandbox_fs::works_in_folder);
            if let Some(Value::Object(base)) = map.get_mut("base_payload").filter(|_| file_tool) {
                if let Some(folder) = folder {
                    base.insert(super::sandbox_fs::WORKING_DIR.into(), json!(folder));
                }
                base.insert(super::sandbox_fs::OF_SESSION.into(), json!(session));
            }
            map.values_mut()
                .for_each(|item| work_in(item, session, folder));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| work_in(item, session, folder)),
        _ => {}
    }
}

/// The features the agent was built with, which are on until a session switches one off. Read-only mode mounts none.
fn features_of(prepared: &Value, reg: &UniversalHandleRegistry) -> Features {
    if super::agent_request::read_only_run(prepared, reg) {
        return Features::default();
    }
    let named = |key: &str| {
        let handle = prepared.get(key).and_then(Value::as_str);
        handle.is_some_and(|handle| !handle.is_empty())
    };
    let any = |key: &str| {
        let list = prepared.get(key).and_then(Value::as_array);
        list.is_some_and(|list| !list.is_empty())
    };
    let toggled = prepared.pointer("/tool_toggles/subagents") == Some(&json!(true))
        && super::agent_request::workspace_sandbox(prepared).is_some();
    Features {
        planner: named("plan_handle").then_some(true),
        subagents: (any("subagents") || any("host_subagents") || toggled).then_some(true),
        skills: named("skill_catalog_handle").then_some(true),
    }
}

/// Takes what is switched off out of the definition.
fn switch_off(request: &mut serde_json::Map<String, Value>, features: Features) {
    if features.planner == Some(false) {
        request.remove("plan_handle");
    }
    if features.skills == Some(false) {
        request.remove("skill_catalog_handle");
        request.remove(agent_definition::SKILL_WARNINGS);
    }
    if features.subagents == Some(false) {
        request.remove("subagents");
        request.remove("host_subagents");
        if let Some(Value::Object(toggles)) = request.get_mut("tool_toggles") {
            toggles.remove("subagents");
        }
    }
}

/// The agent one turn runs: the definition with the session's model, reasoning effort and features.
fn build_turn(
    prepared: &Value,
    features: Features,
    reg: &UniversalHandleRegistry,
    functions: Option<&Arc<AgentHost>>,
    build: &TurnBuild<'_>,
) -> Result<TurnAgent, UiError> {
    let mut refused_model = false;
    let built = build_turn_agent(
        prepared,
        features,
        reg,
        functions,
        build,
        &mut refused_model,
    );
    built.map_err(|message| {
        let message = super::plain_text(message);
        match refused_model {
            true => UiError::new(UiErrorCode::InvalidArgument, message),
            false => UiError::invalid_request(message),
        }
    })
}

/// The reasoning effort the agent's requests carry: the agent's own member, else the one of its
/// model configuration (of every member of a cascade). `default`: none, or members that differ.
fn configured_effort(prepared: &Value) -> String {
    let text = |value: &Value| {
        value
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .filter(|effort| !effort.is_empty())
            .map(str::to_string)
    };
    let model = || {
        let model = prepared.get("model")?;
        let Some(members) = model.get("providers").and_then(Value::as_array) else {
            return text(model);
        };
        let first = members.first().and_then(text);
        first.filter(|first| members.iter().all(|m| text(m).as_ref() == Some(first)))
    };
    text(prepared)
        .or_else(model)
        .unwrap_or_else(|| "default".into())
}

/// Puts the effort a client chose on `request` in the place of the definition's; `default`
/// leaves the model's own, with none sent.
fn set_effort(request: &mut serde_json::Map<String, Value>, effort: &str) {
    request.remove("reasoning_effort");
    let set = |config: &mut serde_json::Map<String, Value>| {
        if effort == "default" {
            config.remove("reasoning_effort");
        } else {
            config.insert("reasoning_effort".into(), json!(effort));
        }
    };
    let Some(model) = request.get_mut("model").and_then(Value::as_object_mut) else {
        return;
    };
    // A cascade has it on its members: beside them nothing is read.
    match model.get_mut("providers").and_then(Value::as_array_mut) {
        Some(members) => members
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .for_each(set),
        None => set(model),
    }
}

/// The model a configuration names.
fn named_model(config: &serde_json::Map<String, Value>) -> &str {
    let text = |key: &str| config.get(key).and_then(Value::as_str);
    text("model").or_else(|| text("name")).unwrap_or("")
}

/// The provider a configuration's model is called at.
fn provider_of(config: &serde_json::Map<String, Value>) -> Result<&'static str, String> {
    let text = |key: &str| config.get(key).and_then(Value::as_str);
    let name = Some(named_model(config)).filter(|name| !name.is_empty());
    crate::models::config::resolve_provider(
        text("provider"),
        name.unwrap_or("gpt-4o-mini"),
        text("base_url"),
    )
}

/// The first part of a provider's name: `openai_chat` and `openai_responses` are two wires of one provider.
fn family(provider: &str) -> &str {
    provider.split('_').next().unwrap_or_default()
}

/// Puts the model a session has, `chosen`, on the definition's configuration `config`. The definition says where the
/// model is called, the session only which model there: the provider, the endpoint and the key never change. A name
/// is one of the definition's provider, whatever it looks like. A prefix of that provider is taken (`openai:` keeps
/// the definition's wire, `openai_chat:` and `openai_responses:` say the wire); a prefix of another one is refused.
/// A host model provider gets the string as written: what it names is the host's to say.
fn choose_model(
    config: &mut serde_json::Map<String, Value>,
    chosen: &str,
    host_model: bool,
) -> Result<(), String> {
    if chosen.is_empty() || chosen == named_model(config) {
        return Ok(());
    }
    if host_model {
        if config.contains_key("model") {
            config.insert("model".into(), json!(chosen));
        }
        config.insert("name".into(), json!(chosen));
        return Ok(());
    }
    if config.contains_key("providers") {
        return Ok(());
    }
    let read = agent_definition::model_configuration(chosen)?;
    let own = provider_of(config)?;
    let new = match read["provider"].as_str() {
        None => own,
        Some(other) if family(other) != family(own) => {
            return Err(format!(
                "model '{chosen}' is of another provider than the agent's ({}): a session's model is one of the \
                 agent's provider",
                family(own)
            ));
        }
        Some(_) if chosen.starts_with("openai:") => own,
        Some(wire) => crate::models::config::resolve_provider(Some(wire), chosen, None)?,
    };
    config.remove("model");
    config.insert("name".into(), read["name"].clone());
    config.insert("provider".into(), json!(new));
    Ok(())
}

/// The API and the name of the model a turn calls with the session's model `chosen`, or why it names none.
fn read_model(
    prepared: &Value,
    api: &str,
    chosen: &str,
    host_model: bool,
) -> Result<(String, String), String> {
    let mut config = prepared["model"].as_object().cloned().unwrap_or_default();
    choose_model(&mut config, chosen, host_model)?;
    let name = match named_model(&config) {
        "" => chosen,
        name => name,
    };
    let api = if host_model {
        config
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(api)
    } else if config.contains_key("providers") {
        api
    } else {
        provider_of(&config)?
    };
    Ok((api.to_string(), name.to_string()))
}

fn build_turn_agent(
    prepared: &Value,
    features: Features,
    reg: &UniversalHandleRegistry,
    functions: Option<&Arc<AgentHost>>,
    build: &TurnBuild<'_>,
    refused_model: &mut bool,
) -> Result<TurnAgent, String> {
    let mut request = prepared.clone();
    if let Some(object) = request.as_object_mut() {
        switch_off(object, features.set_by(build.config));
        let model = object
            .entry("model")
            .or_insert_with(|| json!({}))
            .as_object_mut();
        if let Some(model) = model {
            if let Some(Value::String(name)) = build.config.get("model") {
                let host_model = functions.is_some_and(|host| host.has(completion::HANDLER_MODEL));
                choose_model(model, name, host_model)?;
            }
        }
        // The session's value is the definition's until the client sets another.
        if let Some(Value::String(effort)) = build.config.get("effort") {
            if *effort != configured_effort(prepared) {
                set_effort(object, effort);
            }
        }
    }
    let mut normalized = super::normalize_agent_request(&request)?;
    // Looked up again: the folder may be gone since the session was opened.
    let folder = build.cwd.map(|cwd| session_folder(prepared, reg, cwd));
    let mut folder = folder.transpose()?;
    if let (Some(name), Some(sandbox)) = (&mut folder, separate_sandboxes(prepared, reg).first()) {
        *name = sandbox.inside(name)?;
    }
    // For the plan, whose prompt names the folder and has its instruction files; the tools get it below.
    if let (Some(folder), Some(request)) = (&folder, normalized.as_object_mut()) {
        request.insert(super::sandbox_fs::WORKING_DIR.into(), json!(folder));
    }
    let planned = super::plan_agent_run(&normalized, reg)?;
    // The output-folder reader's name reaches the sandbox tools before they are built.
    let args = &planned.request;
    let named_reader = super::name_output_reader(args, reg);
    let mut args = named_reader.unwrap_or_else(|| args.clone());
    work_in(&mut args, build.session_id, folder.as_deref());
    let args = &args;
    let turn = functions.map(|host| Arc::new(host.turn(build.cancel.clone())));
    let policy = turn
        .as_ref()
        .and_then(host_policy)
        // Closing the session stops a pending answer of its policy engine: the engine's handler may be
        // the one closing it, and the close then need not wait for it. The token is the session's own,
        // so a handle of an earlier open of the same id cannot stop this one's.
        .or_else(|| super::host_ops::kept_policy_engine(args, reg, Some(build.closing.clone())));
    let calls = turn.as_ref().map(host_calls).unwrap_or_default();
    let mut parts = super::agent_parts(&planned, args, reg, &calls, policy, refused_model)?;
    let mut system_prompt = super::prepare_agent_system_prompt(args);
    let added = super::agent_request::added_instructions(args, reg, build.folders)?;
    parts.config.startup_warnings.extend(added.warnings);
    for text in added.texts {
        system_prompt.push_str(crate::engine::presets::SYSTEM_PROMPT_SEPARATOR);
        system_prompt.push_str(&text);
    }
    Ok(TurnAgent {
        model: parts.model,
        tools: parts.tools,
        config: parts.config,
        system_prompt: Some(system_prompt),
        host: turn.map(|turn| Arc::new(TurnFunctions(turn)) as Arc<dyn TurnHooks>),
    })
}

/// The policy handler of the host, when its agent has one: asked as in a run.
fn host_policy(
    turn: &Arc<TurnHost>,
) -> Option<Arc<dyn crate::permissions::DataPlaneAccessControl>> {
    turn.agent()
        .has(completion::HANDLER_POLICY_DECISION)
        .then(|| {
            Arc::new(super::DecisionAccessControl(
                super::CJsonDataPlaneAccessControl {
                    callback: completion::policy_decision_trampoline,
                    release: completion::json_result_release,
                    user_data: turn.run_ptr(),
                    _keep: Some(turn.clone()),
                },
            )) as Arc<dyn crate::permissions::DataPlaneAccessControl>
        })
}

/// The callbacks one turn reaches the host's functions by: those of a run in completion mode.
fn host_calls(turn: &Arc<TurnHost>) -> super::HostCalls {
    let has = |bit: u32| turn.agent().has(bit);
    super::HostCalls {
        tools: Some((
            completion::tool_trampoline,
            completion::tool_trampoline_release,
            turn.tool_ptr(),
        )),
        lifecycle: has(completion::HANDLER_LIFECYCLE).then(|| {
            (
                completion::lifecycle_trampoline as super::IshLifecycleCallback,
                completion::json_result_release as super::IshLifecycleResultFreeCallback,
                turn.run_ptr(),
            )
        }),
        model: has(completion::HANDLER_MODEL).then(|| {
            (
                completion::model_trampoline as super::IshModelCallCallback,
                completion::json_result_release as super::IshModelResultFreeCallback,
                turn.run_ptr(),
            )
        }),
        extras: super::HostRunExtras {
            staged_tools: has(completion::HANDLER_TOOL_STAGES),
            draft_model: has(completion::HANDLER_DRAFT_MODEL).then(|| {
                (
                    completion::draft_model_trampoline as super::IshModelCallCallback,
                    completion::json_result_release as super::IshModelResultFreeCallback,
                    turn.run_ptr(),
                )
            }),
        },
        keep: Some(turn.clone()),
    }
}

/// The host's part in a turn of a session.
struct TurnFunctions(Arc<TurnHost>);

/// The failure text `error` as the payload of a session's `error` event.
fn failure_payload(error: String) -> Value {
    let envelope = super::error_envelope(error);
    json!({
        "code": envelope["code"],
        "message": envelope["error"],
        "details": envelope["details"],
    })
}

impl TurnHooks for TurnFunctions {
    fn event(&self, event: &crate::types::StreamEvent) {
        if let Ok(event) = serde_json::to_value(event) {
            self.0.event(&event);
        }
    }

    fn failure(&self) -> Option<Value> {
        let message = self.0.failure()?;
        Some(failure_payload(format!(
            "{}{message}",
            completion::STREAM_HANDLER_FAILED_PREFIX
        )))
    }

    /// A failure of a host function carries the mark that names its callback in a run's envelope: the
    /// envelope's text, code and details are the session's.
    fn error_payload(&self, payload: Value) -> Value {
        failure_payload(format!("{}{payload}", super::TYPED_RUNNER_ERROR_PREFIX))
    }

    fn finish(&self) {
        self.0.close();
    }
}

// --- session operations ------------------------------------------------------------------------

pub(super) fn session_handle(args: &Value) -> Result<(&str, Arc<SessionEntry>), String> {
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

/// Whether `session` is open and its agent works in the sandbox `sandbox`.
pub(super) fn works_in(session: &str, sandbox: &str) -> bool {
    let open: Vec<_> = hosts().lock().values().filter_map(Weak::upgrade).collect();
    open.iter().any(|entry| {
        entry.host.session(session).is_ok()
            && sandbox_handles(&entry.definition.prepared)
                .iter()
                .any(|handle| handle == sandbox)
    })
}

/// Test probe: the session behind a handle.
#[cfg(test)]
pub(super) fn session_of(handle: &str) -> Option<Arc<Session>> {
    sessions().get(handle).map(|entry| entry.session.clone())
}

/// For a test: the closing token a turn of the session open under `handle` is given now.
#[cfg(test)]
pub(super) fn closing_token_of(handle: &str) -> Option<CancellationToken> {
    session_of(handle)
        .filter(|session| !session.is_closed())
        .map(|session| session.closing().clone())
}

/// What `answer` names is served by the functions of `session`, also once the handle it was made with is
/// closed.
fn serve_through(session: &Session, answer: &Value) {
    if let Some(functions) = session.functions() {
        super::uses::record(&[functions], &answer.to_string());
    }
}

pub(super) fn opened(
    host: Arc<HostEntry>,
    session: Arc<Session>,
    hold: crate::engine::session::SessionHold,
    last_sequence: u64,
) -> Value {
    let id = session.id().to_string();
    let handle = super::next_handle("agent_session");
    // A session that was already live calls the functions it was opened with, whatever the load named.
    serve_through(&session, &json!({ "handle": handle }));
    sessions().insert(
        handle.clone(),
        Arc::new(SessionEntry {
            host,
            hold: parking_lot::Mutex::new(Some(hold)),
            session,
        }),
    );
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
    let functions = agent_host::named(args)?;
    let host = host_of(agent, functions.as_deref(), true)?;
    #[cfg(test)]
    let name = agent["name"].as_str().unwrap_or_default().to_string();
    open_owned(async move {
        let session = host
            .serving(functions)
            .start_session(options)
            .await
            .map_err(ui_error)?;
        let last = session.last_sequence();
        let hold = session.hold();
        let value = opened(host, session, hold, last);
        #[cfg(test)]
        after_open(&name, &value);
        Ok(value)
    })
}

/// Run an open that registers its handle itself, as the last thing it does: a call cancelled
/// after that would leave a live session nobody has, so its handle is closed.
pub(super) fn open_owned(
    open: impl std::future::Future<Output = Result<Value, String>> + Send + 'static,
) -> Result<Value, String> {
    super::run_owned_on_shared_ffi_runtime(open, |opened| {
        if let Some(handle) = opened.ok().as_ref().and_then(|v| v["handle"].as_str()) {
            close_handle(handle);
        }
    })?
}

#[cfg(test)]
pub(super) type OpenHook = Box<dyn Fn(&Value) + Send + Sync>;

/// Test probe: what runs when an open of the agent named so has registered its handle.
#[cfg(test)]
pub(super) fn open_hooks() -> &'static DashMap<String, OpenHook> {
    static HOOKS: OnceLock<DashMap<String, OpenHook>> = OnceLock::new();
    HOOKS.get_or_init(DashMap::new)
}

#[cfg(test)]
fn after_open(name: &str, value: &Value) {
    if let Some(hook) = open_hooks().get(name) {
        hook(value);
    }
}

fn load(args: &Value) -> Result<Value, String> {
    let agent = args
        .get("agent")
        .ok_or_else(|| invalid_argument("agent is required (the agent definition)"))?;
    let id = string_field(args, "session_id")?.to_string();
    let cwd: Option<String> = match args.get("cwd") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value(value.clone())
                .map_err(|error| invalid_request(format!("invalid cwd: {error}")))?,
        ),
    };
    let servers: Option<Vec<McpServerSpec>> = match args.get("mcp_servers") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value(value.clone())
                .map_err(|error| invalid_request(format!("invalid mcp_servers: {error}")))?,
        ),
    };
    let mut settings = args.as_object().cloned().unwrap_or_default();
    settings.retain(|name, _| {
        !["agent", "agent_host", "session_id", "cwd", "mcp_servers"].contains(&name.as_str())
    });
    let settings = serde_json::from_value(Value::Object(settings))
        .map_err(|error| invalid_request(format!("invalid session options: {error}")))?;
    let options = LoadOptions {
        cwd,
        mcp_servers: servers,
        settings,
    };
    let functions = agent_host::named(args)?;
    let host = host_of(agent, functions.as_deref(), true)?;
    #[cfg(test)]
    let name = agent["name"].as_str().unwrap_or_default().to_string();
    open_owned(async move {
        let loaded = host
            .serving(functions)
            .load_session_held(&id, options)
            .await
            .map_err(ui_error)?;
        // The hold was taken by the load, under the lock a close of the session takes: a handle
        // whose close runs meanwhile sees this one and leaves the session open.
        let hold = loaded.hold.unwrap_or_else(|| loaded.session.hold());
        let value = opened(host, loaded.session, hold, loaded.last_sequence);
        #[cfg(test)]
        after_open(&name, &value);
        Ok(value)
    })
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
        ish_engine::session::prompt_parts(value).map_err(ui_error)?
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
    // The turn's events reach the stream a moment after they are logged: how far this has come, and
    // whether there is more.
    let mut cursor = turn.into_cursor();
    let delivered = Arc::new(AtomicU64::new(0));
    let (handle, agent_stream) = {
        let (session, delivered) = (Arc::downgrade(&entry.session), delivered.clone());
        stream::open_attached(move || {
            let logged = session
                .upgrade()
                .map_or(0, |session| session.last_sequence());
            logged > delivered.load(Ordering::SeqCst)
        })
    };
    serve_through(&entry.session, &json!({ "stream": handle }));
    let stream_closed = CancellationToken::new();
    agent_stream.link_cancellation(stream_closed.clone());
    let _ = work.send(Box::new(move || {
        let runtime = super::shared_ffi_runtime().handle().clone();
        let mut pins = Some(pins);
        let mut outcome: Option<Result<Value, String>> = None;
        // The reader's own report that the log could not be read; it is no stored event.
        let mut unread: Option<String> = None;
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
            if event.kind == kind::ERROR && event.event_id.is_empty() {
                let text = |name| event.payload[name].as_str().unwrap_or_default();
                unread = Some(coded_error(text("code"), text("message")));
            }
            if agent_stream.is_closed() {
                pins = None;
            } else {
                agent_stream.push(stream_event(&event));
            }
            delivered.store(event.sequence, Ordering::SeqCst);
            agent_stream.delivered();
            if outcome.is_some() {
                break;
            }
        }
        let outcome = outcome.unwrap_or_else(|| {
            // No end of the turn in the log: the store refused an event (the log ended there and
            // the turn was stopped) or could not be read, or the session closed first.
            Err(match cursor.session().log_failure() {
                Some(failure) => coded_error(
                    "invalid_request",
                    format!("session store: {failure}; the turn was stopped"),
                ),
                None => unread.unwrap_or_else(|| {
                    coded_error(
                        "stream_cancelled",
                        "the session closed before the turn ended",
                    )
                }),
            })
        });
        agent_stream.record_outcome(&outcome);
        agent_stream.finish_and_wait_drained();
        drop(pins);
    }));
    Ok(json!({"stream": handle}))
}

/// A turn's outcome as the run response of an agent stream (`agent.stream.result`), or its failure.
pub(super) fn turn_outcome(payload: &Value) -> Result<Value, String> {
    let reason = payload
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let message = payload.get("message").and_then(Value::as_str);
    // The run's own error: the code and details a plain `agent.run` fails with.
    if let Some(error) = payload.get("error").filter(|error| error.is_object()) {
        return Err(coded_error_with_details(
            error["code"].as_str().unwrap_or("model_failure"),
            message.unwrap_or("the turn failed"),
            match &error["details"] {
                Value::Null => json!({}),
                details => details.clone(),
            },
        ));
    }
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
            log: tokio::sync::Mutex::new(EventLog {
                cursor,
                last: None,
                named: 0,
                before: 0,
            }),
            closed: CancellationToken::new(),
            _pins: super::handles::Pins::of(&json!({ "handle": session_handle })),
            session_handle,
            session: entry.session.clone(),
        }),
    );
    serve_through(&entry.session, &json!({ "stream": handle }));
    Ok(json!({"stream": handle}))
}

/// The `sequence` a session event stream answered last.
#[cfg(test)]
pub(super) fn answered(handle: &str) -> u64 {
    let entry = event_streams().get(handle).map(|entry| entry.clone());
    entry.map_or(0, |entry| {
        let log = entry.log.try_lock();
        log.map_or(0, |log| log.named)
    })
}

pub(super) fn cursor_live(handle: &str) -> bool {
    handle.starts_with(EVENTS_PREFIX) && event_streams().contains_key(handle)
}

fn events_advance(args: &Value) -> Result<Value, String> {
    let handle = string_field(args, "stream")?;
    let after = super::stream::after_field(args)?;
    let entry = event_streams()
        .get(handle)
        .map(|entry| entry.clone())
        .ok_or_else(|| coded_error("stream_closed", "the stream is closed"))?;
    // A pull made under a call's token ends when that token fires. The event taken last is kept with the cursor until a pull
    // names it in `after`, so an answer that reached nobody is given again.
    let cancellation = super::call_cancellation().unwrap_or_default();
    let (blocked, handle) = (loops::current(), handle.to_owned());
    let event = super::with_call_cancellation(None, || {
        super::run_on_shared_ffi_runtime_no_enter(async move {
            // Before the end the events already logged: the cursor reads them without waiting.
            let pull = async {
                let mut log = entry.log.lock().await;
                let last = log.named;
                if after > last {
                    return Err(super::stream::after_unknown(after));
                }
                if after < last {
                    if after != log.before {
                        return Err(super::stream::after_passed(after, last));
                    }
                    return Ok(log.last.clone().map(|event| (event, last)));
                }
                let (reader, taken) = (entry.clone(), log.cursor.position());
                let _waiting =
                    loops::wait(blocked, &[&handle], loops::Until::Answered, move || {
                        reader.closed.is_cancelled() || reader.session.last_sequence() > taken
                    });
                let event = log.cursor.next().await;
                if let Some(event) = &event {
                    log.before = last;
                    log.named = if event.event_id.is_empty() {
                        last + 1
                    } else {
                        event.sequence
                    };
                    log.last = Some(event.clone());
                }
                super::test_pause::at("session.events.taken", &handle);
                let named = log.named;
                Ok(event.map(|event| (event, named)))
            };
            tokio::select! {
                biased;
                () = cancellation.cancelled() => Err("operation cancelled".to_owned()),
                event = pull => event,
                () = entry.closed.cancelled() => Ok(None),
                () = orphaned(&entry) => Ok(None),
            }
        })
    })??;
    match event {
        Some((event, sequence)) => {
            let event = serde_json::to_value(&event).map_err(|e| e.to_string())?;
            Ok(json!({"event": event, "sequence": sequence}))
        }
        None => Ok(json!({"event": null, "sequence": super::stream::named(after)})),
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
        let session = session.clone();
        let ended =
            super::run_on_shared_ffi_runtime_no_enter(
                async move { session.end_job(&job_id).await },
            )?
            .map_err(ui_error)?;
        Ok(json!({
            "job_id": ended.job_id,
            "exit_code": ended.exit_code,
            "signal": ended.signal,
        }))
    })
}

// --- servers -----------------------------------------------------------------------------------

fn serve_acp(args: &Value) -> Result<Value, String> {
    serve_acp_over(args, tokio::io::stdin(), tokio::io::stdout())
}

/// `session.serve_acp` over the given streams. Every argument is checked before the first byte is read.
pub(super) fn serve_acp_over(
    args: &Value,
    reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) -> Result<Value, String> {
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
    let settings_files = match args.get("settings_files") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err(invalid_argument("settings_files must be a boolean")),
    };
    let functions = agent_host::named(args)?;
    let host = host_of(agent, functions.as_deref(), true)?;
    let served = super::run_on_shared_ffi_runtime_no_enter(async move {
        serve_acp_on(host, functions, extra, settings_files, reader, writer).await
    })?;
    served.map_err(|error| format!("the ACP server failed: {error}"))?;
    Ok(json!({}))
}

/// Serve ACP until the client leaves; then the sessions it opened are closed (not the ones an SDK
/// handle holds), so that the store's sessions can be opened again as soon as the call returned.
pub(super) async fn serve_acp_on(
    host: Arc<HostEntry>,
    functions: Option<Arc<AgentHost>>,
    auth_env_names: Vec<String>,
    settings_files: bool,
    reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) -> Result<(), crate::engine::acp::AcpError> {
    let mut config = crate::engine::acp::AcpServerConfig::new(host.serving(functions));
    config.add_auth_env_names(auth_env_names);
    config.settings_files = settings_files;
    config.close_sessions = Some(crate::engine::http_api::SESSION_CLOSE_DEADLINE);
    crate::engine::acp::serve_acp(reader, writer, config).await
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// The upper bound of a time option of `serve_http`.
fn check_http_seconds(name: &str, seconds: f64) -> Result<(), String> {
    let max = crate::session_http::MAX_TIMEOUT_SECONDS;
    if seconds > max {
        return Err(invalid_argument(format!("{name} must be at most {max}")));
    }
    Ok(())
}

/// The interval of a positive `keepalive_seconds`: at least 1 ms, as on the agent server (no
/// interval would be a busy loop).
pub(super) fn keepalive_interval(seconds: f64) -> std::time::Duration {
    std::time::Duration::from_secs_f64(seconds).max(std::time::Duration::from_millis(1))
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
    let mut limits = crate::engine::http_api::ClientLimits::default();
    let mut webhook = super::webhook::PermissionWebhook::default();
    let flag = |key: &str, value: &Value| {
        value
            .as_bool()
            .ok_or_else(|| invalid_argument(format!("{key} must be a boolean")))
    };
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
                ish_data_plane::protocols::check_http_auth_token(token)
                    .map_err(|problem| invalid_argument(format!("auth_token {problem}")))?;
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
                check_http_seconds("request_timeout_seconds", seconds)?;
                server_options.head_timeout = std::time::Duration::from_secs_f64(seconds);
            }
            "max_connections" => {
                server_options.max_connections = super::server_host::max_connections(value)?
            }
            "keepalive_seconds" => {
                let seconds = value
                    .as_f64()
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                    .ok_or_else(|| {
                        invalid_argument("keepalive_seconds must be a non-negative number")
                    })?;
                check_http_seconds("keepalive_seconds", seconds)?;
                if seconds > 0.0 {
                    server_options.keepalive_interval = keepalive_interval(seconds);
                }
            }
            "max_sessions" => {
                limits.max_sessions = value
                    .as_u64()
                    .and_then(|count| usize::try_from(count).ok())
                    .filter(|count| *count >= 1)
                    .ok_or_else(|| {
                        invalid_argument("max_sessions must be an integer of at least 1")
                    })?
            }
            "session_idle_seconds" => {
                let seconds = value
                    .as_f64()
                    .filter(|seconds| (0.0..=crate::session_http::MAX_TIMEOUT_SECONDS).contains(seconds))
                    .ok_or_else(|| {
                        invalid_argument(
                            "session_idle_seconds must be a number from 0 to 86400 (a day); 0 never expires",
                        )
                    })?;
                limits.idle_timeout =
                    (seconds > 0.0).then(|| std::time::Duration::from_secs_f64(seconds));
            }
            "allow_stdio_mcp_servers" => {
                limits.allow_stdio_mcp_servers = flag(key, value)?;
                limits.allow_trust = limits.allow_stdio_mcp_servers;
            }
            "allow_unconfined" => limits.allow_unconfined = flag(key, value)?,
            "allow_session_delete" => limits.allow_session_delete = flag(key, value)?,
            "allow_private_mcp_servers" => limits.allow_private_mcp_servers = flag(key, value)?,
            "allow_session_cwd" => limits.allow_cwd = flag(key, value)?,
            key if webhook.set(key, value)? => {}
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
    let notice = webhook.notice()?;
    let functions = agent_host::named(args)?;
    let host = host_of(agent, functions.as_deref(), true)?;
    let mut api = crate::engine::http_api::SessionApi::new(
        host.serving(functions),
        crate::engine::http_api::ApiPolicy {
            allow_agent_options: false,
        },
        limits,
    );
    if let Some(notice) = &notice {
        api = api.with_request_notice(notice.sender());
    }
    let server = super::run_on_shared_ffi_runtime_no_enter(async move {
        crate::session_http::start(api, server_options).await
    })?
    .map_err(invalid_request)?;
    let address = server.address();
    let host_text = address.ip().to_string();
    let port = address.port();
    let handle = format!("{HTTP_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let answer = address_answer(&host_text, port, Some(&handle));
    if let Some(notice) = &notice {
        notice.serve_at(answer["url"].as_str().unwrap_or_default());
    }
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

/// `handle.close` of a session, session event stream or session HTTP server handle. False when the
/// handle is unknown or already released.
pub(super) fn close_handle(handle: &str) -> bool {
    detach_handle(handle).map(|wait| wait()).is_some()
}

/// Takes the handle out of its table and starts its close; the result waits for the close. `None`
/// when the handle is unknown or already released.
pub(super) fn detach_handle(handle: &str) -> Option<Box<dyn FnOnce() + Send>> {
    if handle.starts_with(SESSION_PREFIX) {
        let (_, entry) = sessions().remove(handle)?;
        // A session opened under several handles (a load of a live session) closes with its last:
        // this handle gives up its hold, and the session closes unless another handle holds it.
        // That is looked at under the lock a load takes its hold under, so a handle being taken
        // right now is not handed a closed session.
        drop(entry.hold.lock().take());
        // The close runs on a task of its own: a call cancelled while it waits (an operation tool of a
        // cancelled turn) stops waiting, and the session still closes.
        let session = entry.session.clone();
        let session_of_close = session.clone();
        // The entry goes with the task: its host outlives a close this call does not wait for.
        let close = super::shared_ffi_runtime().spawn(async move {
            let closed = session.close_unless_held().await;
            drop(entry);
            closed
        });
        let (session, name) = (session_of_close, handle.to_owned());
        return Some(Box::new(move || {
            // Another handle keeps the session open: this close waits for no turn.
            let blocked = match session.is_held() {
                true => 0,
                false => loops::current(),
            };
            let _waiting = loops::wait(blocked, &[&name], loops::Until::Cancelled, move || {
                session.close_finished()
            });
            super::wait_for_close(close);
        }));
    }
    if handle.starts_with(EVENTS_PREFIX) {
        let (_, entry) = event_streams().remove(handle)?;
        super::foreign_stream::forget(handle);
        entry.closed.cancel();
        return Some(Box::new(|| {}));
    }
    if handle.starts_with(HTTP_PREFIX) {
        let (_, entry) = http_servers().remove(handle)?;
        let server = entry.server.lock().take();
        // On a task of its own, as a session's close above.
        let close = server
            .map(|server| super::shared_ffi_runtime().spawn(async move { server.close().await }));
        let name = handle.to_owned();
        return Some(Box::new(move || {
            if let Some(close) = close {
                let blocked = loops::current();
                let _waiting = loops::wait(blocked, &[&name], loops::Until::Cancelled, || false);
                super::wait_for_close(close);
            }
        }));
    }
    None
}

#[cfg(test)]
#[path = "session_model_option_tests.rs"]
mod model_option_tests;

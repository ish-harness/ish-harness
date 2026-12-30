//! `ish code serve-acp`: the engine's ACP server (`ish_engine::acp`) over a session factory that builds the
//! `coding` preset's agent for each turn. Modes, config options, cancel, `session/load` and permission requests
//! (`ask` mode) are the session runtime's; this file only says how a turn's agent is made.

use crate::agent::{create_coding_agent, first_context, CodingAgentOptions};
use crate::cli::{agent_options, Options};
use crate::commands::FolderCommands;
use crate::config::{validate_effort, RawFlags, RunSettings};
use crate::container::{Container, Wanted};
use crate::model::build_model;
use crate::terminal::Shared;
use ish_caps::confine::SandboxMode;
use ish_data_plane::events::{
    ConfigOption, McpServerSpec, Mode, SandboxLimit, SessionSettings, UiError, UiErrorCode,
};
use ish_engine::acp::{serve_acp, AcpError, AcpServerConfig};
use ish_engine::session::commands::WorkspaceCommands;
use ish_engine::session::features::{folders_skills, Features};
use ish_engine::session::{
    sandbox_option, CommandPlaces, SandboxJobs, SessionContext, SessionFactory, SessionFiles,
    SessionHost, SessionHostConfig, SessionStore, SignIn, SupervisedJobs, TurnAgent, TurnBuild,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

/// How the process environment is read (a test passes its own).
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

struct CodingSessionFactory {
    options: Options,
    env: EnvFn,
    /// The job controller every session's `bash` calls run under, followed by the host's job host.
    jobs: Option<ish_caps::jobs::JobController>,
    /// Where the sessions' commands and file tools work, when a container was asked for as the server started.
    container: Option<Container>,
    /// The mode every new session starts in: `--mode`.
    mode: Mode,
    /// The model every turn uses in place of the provider model the settings name (tests).
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    /// Where the folder of each open session lay when it opened.
    folders: std::sync::Mutex<std::collections::HashMap<String, PathBuf>>,
    /// The key the last turn was built with, which may come from the credential store.
    turn_key: std::sync::Mutex<Option<crate::credentials::Secret>>,
    /// What the turns share when the sessions are the terminal's.
    terminal: Option<Shared>,
    /// True once the key was had ahead of the turns. Until then each ask tries again: a key may be stored meanwhile.
    asked: std::sync::Mutex<bool>,
}

/// The `--mode` a server's sessions start in.
fn start_mode(options: &Options) -> Result<Mode, String> {
    Mode::parse(options.mode.trim())
        .ok_or_else(|| crate::agent::unsupported_mode(&options.mode, true))
}

fn invalid(message: impl Into<String>) -> UiError {
    UiError::new(UiErrorCode::InvalidRequest, message.into())
}

impl CodingSessionFactory {
    fn settings(
        &self,
        config: &std::collections::BTreeMap<String, Value>,
    ) -> Result<RunSettings, UiError> {
        let mut flags: RawFlags = self.options.flags.clone();
        let started = self.started().map(|settings| settings.model);
        let mut other_model = false;
        if let Some(model) = config
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            other_model = started.is_some_and(|started| started != model);
            flags.model = Some(model.to_string());
        }
        if let Some(effort) = config.get("effort").and_then(Value::as_str) {
            flags.effort = Some(effort.to_string());
        }
        let env = Arc::clone(&self.env);
        // Validate non-auth configuration first so invalid options report `invalid_request`
        // rather than `auth_required`.
        let checked = RunSettings::resolve(
            &flags,
            &move |name| env(name),
            std::path::Path::new("/"),
            false,
        )
        .map_err(invalid)?;
        // the variables the key is read from
        let variables: Vec<String> = match checked.api_key_env {
            Some(name) => vec![name],
            None => ish_models::config::api_key_env_names(checked.provider_api.provider())
                .iter()
                .map(|name| name.to_string())
                .collect(),
        };
        let env = Arc::clone(&self.env);
        let settings = RunSettings::resolve(
            &flags,
            &move |name| env(name),
            std::path::Path::new("/"),
            true,
        )
        .map_err(|message| {
            UiError::new(UiErrorCode::AuthRequired, message).with_details(
                json!({"variables": variables, "auth_methods": [crate::login::TERMINAL_METHOD]}),
            )
        })?;
        Ok(if other_model {
            settings.for_other_model()
        } else {
            settings
        })
    }

    /// The settings the server was started with, before any session changed one; no key.
    fn started(&self) -> Option<RunSettings> {
        RunSettings::resolve(
            &self.options.flags,
            &|name| (self.env)(name),
            std::path::Path::new("/"),
            false,
        )
        .ok()
    }

    /// The models a session can be switched to: the one the server started with, then those of
    /// `--models` / `ISH_MODELS` (of the same provider). A stored session keeps its model while
    /// it is one of these, and else gets the server's: it may be another provider's.
    fn model_option(&self, current: Option<&RunSettings>) -> Option<ConfigOption> {
        let settings = current?;
        let mut values = vec![json!(settings.model)];
        for model in &settings.models {
            if !values.contains(&json!(model)) {
                values.push(json!(model));
            }
        }
        Some(ConfigOption::model(
            "Model of the next turn",
            &settings.model,
            values,
        ))
    }
}

impl CodingSessionFactory {
    /// The features as the flags have them.
    fn features(&self) -> Features {
        Features {
            planner: Some(self.options.planner),
            subagents: Some(self.options.subagents),
            skills: Some(self.options.skills),
        }
    }

    /// What `--sandbox` or `ISH_SANDBOX` says for a session that chose nothing. Where the settings cannot be read no
    /// turn runs.
    fn sandbox(&self, settings: Option<&RunSettings>) -> SandboxMode {
        settings.map_or(SandboxMode::Workspace, |settings| {
            crate::cli::sandbox_mode(&self.options, settings)
        })
    }

    fn named_folder(&self, cwd: Option<&str>) -> PathBuf {
        cwd.map_or_else(|| self.options.workspace.clone(), PathBuf::from)
    }

    /// The folder session `id` works in, where it lay when the session opened. Refused when something else, such as
    /// a link a command made, has taken its place.
    fn settled_folder(&self, id: &str, cwd: Option<&str>) -> Result<PathBuf, UiError> {
        let settled = self.folders.lock().unwrap().get(id).cloned();
        let folder = settled.unwrap_or_else(|| ish_caps::confine::settled(&self.named_folder(cwd)));
        let now = ish_caps::confine::settled(&folder);
        if now != folder {
            return Err(invalid(format!(
                "the session's folder {} is no longer the folder it was: it leads to {}",
                folder.display(),
                now.display()
            )));
        }
        Ok(folder)
    }
}

/// The mode a turn's agent is built in: the session itself does the rest of its mode.
fn agent_mode(mode: Mode) -> &'static str {
    if mode == Mode::Readonly {
        "readonly"
    } else {
        "auto"
    }
}

impl SessionFactory for CodingSessionFactory {
    /// Reads the key before the session's MCP servers start: what was read is kept out of the
    /// environment a server gets, whatever variable has a copy of it. A key that cannot be read
    /// is the turn's error, not the session's.
    fn admit(
        &self,
        _agent: Option<&Value>,
        cwd: Option<&str>,
        servers: &[McpServerSpec],
    ) -> Result<Option<String>, UiError> {
        if servers.iter().any(|server| server.transport == "stdio") {
            let _ = RunSettings::resolve(
                &self.options.flags,
                &|name| (self.env)(name),
                std::path::Path::new("/"),
                true,
            );
        }
        match (&self.container, cwd) {
            (Some(container), cwd) => {
                let folder = std::path::absolute(self.named_folder(cwd));
                let folder = folder.map_err(|error| invalid(error.to_string()))?;
                let folder = container
                    .sandbox()
                    .session_folder(&folder.to_string_lossy());
                folder
                    .map(Some)
                    .map_err(|reason| UiError::new(UiErrorCode::InvalidArgument, reason))
            }
            (None, cwd) => Ok(cwd.map(str::to_string)),
        }
    }

    fn admit_folder(&self, path: &str) -> Result<(), UiError> {
        let Some(container) = &self.container else {
            return Ok(());
        };
        let folder = container.sandbox().session_folder(path);
        folder
            .map(drop)
            .map_err(|reason| UiError::new(UiErrorCode::InvalidArgument, reason))
    }

    fn files(&self) -> SessionFiles {
        match &self.container {
            Some(container) => SessionFiles::Sandbox(container.sandbox().clone()),
            None => SessionFiles::Machine,
        }
    }

    /// [`crate::config::known_secrets`] with the key the last turn used. Before the
    /// first turn that is the one it would use, from the credential store when no variable has it:
    /// a title or a waiting message may hold the key before any turn runs.
    fn secrets(&self) -> Vec<String> {
        // a second session that opens meanwhile waits for the answer
        ish_engine::blocking::off_the_worker(|| {
            let mut asked = self.asked.lock().unwrap_or_else(|held| held.into_inner());
            if *asked {
                return;
            }
            // a store that cannot be read is the first turn's error
            if let Ok(settings) = self.settings(&Default::default()) {
                self.turn_key
                    .lock()
                    .unwrap_or_else(|held| held.into_inner())
                    .get_or_insert(settings.api_key);
                *asked = true;
            }
        });
        let turn_key = self
            .turn_key
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .as_ref()
            .map(|key| key.to_string());
        let base_url = self.started().map(|settings| settings.base_url);
        crate::config::known_secrets(
            &self.options.flags,
            &*self.env,
            &base_url.unwrap_or_default(),
            turn_key.as_deref(),
        )
    }

    fn sign_in(&self) -> Option<Arc<dyn SignIn>> {
        Some(Arc::new(crate::login::CodeSignIn {
            options: self.options.clone(),
            env: Arc::clone(&self.env),
        }))
    }

    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        let current = self.started();
        let sandbox = context
            .sandbox
            .unwrap_or_else(|| self.sandbox(current.as_ref()));
        let mut options: Vec<ConfigOption> =
            self.model_option(current.as_ref()).into_iter().collect();
        let effort = current.and_then(|s| s.effort);
        options.push(ConfigOption::effort(effort.as_deref().unwrap_or("default")));
        options.push(sandbox_option(sandbox));
        options.extend(self.features().options());
        options
    }

    fn called_model(&self, _context: &SessionContext, model: &str) -> Option<(String, String)> {
        let api = self.started()?.provider_api;
        Some((api.provider().to_string(), model.to_string()))
    }

    /// The settings files are read, and hold unless a flag or a variable says otherwise.
    fn default_settings(&self) -> SessionSettings {
        SessionSettings {
            settings_files: true,
            ..SessionSettings::default()
        }
    }

    /// Without `--models` the list is the model the server started with alone.
    fn takes_file_model(&self) -> bool {
        true
    }

    fn given(&self, key: &str) -> bool {
        let set = |name: &str| (self.env)(name).is_some_and(|value| !value.is_empty());
        match key {
            "mode" => self.options.mode_given,
            "sandbox" => self.options.flags.sandbox.is_some() || set("ISH_SANDBOX"),
            "models" => !self.options.flags.models.is_empty() || set("ISH_MODELS"),
            "model" => {
                self.options.flags.model.is_some()
                    || ["ISH_MODEL", "OPENAI_MODEL", "AZURE_AI_MODEL"]
                        .into_iter()
                        .any(set)
            }
            "effort" => self.options.flags.effort.is_some() || set("ISH_EFFORT"),
            "planner" => self.options.planner,
            "subagents" => self.options.subagents,
            "skills" => self.options.skills,
            _ => false,
        }
    }

    fn tools_root(&self, cwd: Option<&str>) -> Result<Option<PathBuf>, String> {
        let workspace = || self.options.workspace.clone();
        let root = cwd.map(PathBuf::from).unwrap_or_else(workspace);
        std::path::absolute(&root)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let settings = self.settings(build.config)?;
        *self
            .turn_key
            .lock()
            .unwrap_or_else(|held| held.into_inner()) = Some(settings.api_key.clone());
        if let Some(effort) = settings.effort.as_deref() {
            validate_effort(settings.provider_api, effort).map_err(invalid)?;
        }
        let workspace = self.settled_folder(build.session_id, build.cwd)?;
        // The session wraps the tools itself (mode availability and the `ask` permission pause), so the agent is
        // built as `auto`, or `readonly` which mounts only `read`, `grep` and `glob`.
        let mut options: CodingAgentOptions = agent_options(&self.options, &settings);
        options.mode = agent_mode(build.mode).into();
        let features = self.features().set_by(build.config);
        options.planner = features.planner == Some(true);
        options.subagents = features.subagents == Some(true);
        options.skills = features.skills == Some(true);
        options.session_outputs = Some(build.outputs.clone());
        options.job_controller = self.jobs.clone();
        options.added_folders = build.folders.iter().map(PathBuf::from).collect();
        // Those of a container are confined there. On this machine the session confines its commands itself, as it
        // says at each of them.
        options.container = match &self.container {
            Some(container) => {
                let folder = self.named_folder(build.cwd);
                Some(container.in_folder(&folder).map_err(invalid)?)
            }
            None => None,
        };
        options.sandbox = match &options.container {
            Some(container) => container.mode,
            None => SandboxMode::Off,
        };
        options.confined_by_session = options.container.is_none();
        let model = self.model.clone().unwrap_or_else(|| build_model(&settings));
        let shared = self.terminal.clone().unwrap_or_default();
        options.output_dir = shared.output_dir;
        let agent = create_coding_agent(model, &workspace, options).map_err(invalid)?;
        if let Some(terminal) = &self.terminal {
            *terminal
                .sandbox
                .lock()
                .unwrap_or_else(|held| held.into_inner()) = Some(Arc::clone(agent.sandbox()));
        }
        let runner = agent.runner();
        let mut tools: Vec<_> = runner.tools.values().cloned().collect();
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        Ok(TurnAgent {
            model: Arc::clone(&runner.model),
            tools,
            config: runner.config.clone(),
            system_prompt: Some(agent.system_prompt().to_string()),
            host: None,
        })
    }

    fn command_places(&self, context: &SessionContext) -> CommandPlaces {
        let settings = self.started();
        let folders = match context.cwd {
            Some(_) => Vec::new(),
            None => vec![self.options.workspace.clone()],
        };
        CommandPlaces {
            folders,
            own: settings
                .as_ref()
                .map(|settings| crate::cli::own_folders(&self.options, settings))
                .unwrap_or_default(),
            sandbox: self.sandbox(settings.as_ref()),
        }
    }

    /// Each turn's agent starts with a new context store, so what a new one holds is what there is.
    fn workspace(&self, context: &SessionContext) -> Arc<dyn WorkspaceCommands> {
        let folder = context.cwd.as_ref().map(PathBuf::from);
        let folder = folder.unwrap_or_else(|| self.options.workspace.clone());
        let folder = folder.canonicalize().unwrap_or(folder);
        let mode = agent_mode(context.mode.unwrap_or(self.mode));
        // A read-only turn has no tool to activate one with.
        // (The session leaves them out while its option `skills` is off.)
        let added = context.folders.iter().map(PathBuf::from);
        let folders: Vec<PathBuf> = std::iter::once(folder.clone()).chain(added).collect();
        let skills = (mode != "readonly").then(|| folders_skills(&folders));
        Arc::new(FolderCommands {
            context: first_context(&folder.to_string_lossy(), mode),
            skills: skills.unwrap_or_default(),
        })
    }

    fn auth_env_names(&self) -> Vec<String> {
        crate::config::auth_env_names(&self.options.flags, &*self.env)
    }

    fn agent_info(&self) -> (String, String) {
        ("ish-code".into(), env!("CARGO_PKG_VERSION").into())
    }

    fn default_mode(&self) -> Mode {
        self.mode
    }

    fn end_jobs_on_close(&self) -> bool {
        !matches!(
            self.options.flags.isolated,
            Some(crate::config::IsolatedFlag::Force | crate::config::IsolatedFlag::Detect)
        )
    }

    fn session_opened(&self, id: &str, cwd: Option<&str>) {
        let folder = ish_caps::confine::settled(&self.named_folder(cwd));
        self.folders.lock().unwrap().insert(id.to_owned(), folder);
    }

    /// Removes the temporary folder the closed session's commands used, unless its background jobs outlive it.
    fn session_closed(&self, id: &str) {
        self.folders.lock().unwrap().remove(id);
        if self.end_jobs_on_close() {
            if let Err(error) = ish_caps::LocalSandbox::remove_session_temp_dir(id) {
                eprintln!(
                    "ish code: could not remove the temporary folder of session {id}: {error}"
                );
            }
        }
    }
}

/// Where the host's job controller keeps background logs: in ish's per-user temp folder, so users who share
/// a temp folder never share (or block) it.
fn jobs_dir() -> std::path::PathBuf {
    ish_caps::user_temp_dir("code-jobs")
}

/// The container the sessions work in: what the flag or the variable says, else the user's settings file, as they are
/// when the server starts. A session of a server without one is refused while the file asks for one.
fn container(
    options: &Options,
    env: &EnvFn,
    store: &SessionStore,
) -> Result<Option<Container>, String> {
    let root = std::path::Path::new("/");
    let settings = RunSettings::resolve(&options.flags, &|name| env(name), root, false)?;
    let of_file = || {
        let folder = store.path().and_then(std::path::Path::parent)?;
        // One that cannot be read ends the start of every session, with the reason.
        let read = ish_engine::settings::file::load_user(&folder.join("settings.json"));
        let asked = read.ok()??.settings.container?;
        Wanted::of(Some(asked.mode), asked.image).ok()?
    };
    let wanted = match settings.sandbox {
        Some(_) => settings.container.clone(),
        None => of_file(),
    };
    let private = || {
        let mut private = crate::container::private(options, &settings);
        private.extend(
            store
                .path()
                .and_then(std::path::Path::parent)
                .map(PathBuf::from),
        );
        private
    };
    wanted
        .map(|wanted| Container::of_sessions(&wanted, &private()))
        .transpose()
}

pub(crate) fn host(
    options: &Options,
    env: EnvFn,
    store: SessionStore,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    terminal: Option<Shared>,
) -> Result<SessionHost, String> {
    let mode = start_mode(options)?;
    // One job controller for every session of this host: the host lists and ends each session's background
    // jobs through it and, after a restart, takes over the ones a session recorded.
    let isolated = matches!(
        options.flags.isolated,
        Some(crate::config::IsolatedFlag::Force | crate::config::IsolatedFlag::Detect)
    );
    let controller =
        ish_caps::jobs::JobController::new(ish_caps::jobs::JobsConfig::new(jobs_dir(), isolated));
    let jobs = SupervisedJobs::new();
    jobs.attach(&controller);
    let container = container(options, &env, &store)?;
    let notice = container.as_ref().map(|container| container.notice.clone());
    match &terminal {
        // It says what holds for its session.
        Some(shared) => {
            if let Some(notice) = notice {
                let _ = shared.container.set(notice);
            }
        }
        None => {
            let lines = match notice {
                Some(notice) => crate::container::start_lines(notice, users_programs(&store)),
                None => sandbox_at_start(options, &env).into_iter().collect(),
            };
            for line in lines {
                eprintln!("ish code: {line}");
            }
        }
    }
    let jobs: Arc<dyn ish_engine::session::JobHost> = match &container {
        Some(container) => SandboxJobs::new(jobs, vec![container.sandbox().clone()]),
        None => jobs,
    };
    Ok(SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: Arc::new(CodingSessionFactory {
            folders: Default::default(),
            options: options.clone(),
            env,
            jobs: Some(controller),
            container,
            mode,
            model,
            turn_key: Default::default(),
            terminal,
            asked: Default::default(),
        }),
        jobs,
    }))
}

/// What the user's own settings file starts on this machine for every session. (One that cannot be read ends the start of
/// each, with the reason.)
fn users_programs(store: &SessionStore) -> Vec<String> {
    let folder = store.path().and_then(std::path::Path::parent);
    let read =
        folder.map(|folder| ish_engine::settings::file::load_user(&folder.join("settings.json")));
    match read {
        Some(Ok(Some(file))) => ish_engine::session::programs_here(&file.settings),
        _ => Vec::new(),
    }
}

/// What a server says as it starts, before it has a session: how the commands of a session are confined for which
/// nothing that counts more says otherwise.
fn sandbox_at_start(options: &Options, env: &EnvFn) -> Option<String> {
    let root = std::path::Path::new("/");
    let settings = RunSettings::resolve(&options.flags, &|name| env(name), root, false).ok()?;
    let mode = crate::cli::sandbox_mode(options, &settings);
    let others = match settings.sandbox {
        Some(_) => "the client chooses",
        None => "the client or a settings file chooses",
    };
    let setting = crate::agent::SANDBOX_SETTING;
    let limits = ish_caps::confine::limits_in(&[], &[]);
    sandbox_line(
        mode,
        &format!("{setting}, unless {others} another"),
        &limits,
    )
}

/// How commands under `mode` are confined on this machine, or that they run without the sandbox they were to have;
/// `setting` is what changes it, `limits` what stays open. `None`: they are not to be confined.
pub(crate) fn sandbox_line(
    mode: SandboxMode,
    setting: &str,
    limits: &[SandboxLimit],
) -> Option<String> {
    let (_, warning) = ish_caps::confine::for_mode(mode, "");
    warning
        .map(|warning| format!("warning: {warning}"))
        .or_else(|| ish_caps::confine::notice(mode, setting, limits))
}

/// The store of the sessions, in the config folder or else the user's data folder; the user's settings file and the
/// answers about trust are kept beside it.
pub(crate) fn open_store(
    options: &Options,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SessionStore, String> {
    // `SessionStore::open` creates the folder itself, readable by its owner only.
    let path = match crate::config::config_dir(&options.flags, env) {
        Some(dir) => dir.join("sessions.db"),
        None => ish_engine::session::default_store_path(),
    };
    let store =
        SessionStore::open(&path).map_err(|e| format!("session store {}: {e}", path.display()))?;
    for warning in store.warnings() {
        eprintln!("ish code: warning: {}", warning.message);
    }
    Ok(store)
}

/// How long closing the sessions may take once the client has left. All sessions close at the same
/// time, each within [`CLOSE_LIMIT`](ish_engine::session::CLOSE_LIMIT). Past this the server returns
/// anyway.
pub(crate) const CLOSE_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(ish_engine::session::CLOSE_LIMIT.as_secs() + 2);

/// Serves ACP until the client disconnects, then closes every session it opened: their background
/// jobs end (unless the sandbox is isolated, where they outlive the session) and their MCP servers
/// stop. The logs stay, so a later `session/load` opens them again, until the user deletes the
/// session: ish deletes none on its own.
async fn serve_on<R, W>(
    reader: R,
    writer: W,
    options: &Options,
    env: EnvFn,
    store: SessionStore,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    stop: &CancellationToken,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let host = host(options, Arc::clone(&env), store, model, None)?;
    serve_host(reader, writer, host, env, CLOSE_DEADLINE, stop).await
}

/// Closes the sessions of `host`.
pub(crate) async fn close(host: &SessionHost, deadline: std::time::Duration) {
    if tokio::time::timeout(deadline, host.shutdown())
        .await
        .is_err()
    {
        eprintln!(
            "ish code: sessions were still closing after {} s; \
             a background job of theirs may still run",
            deadline.as_secs_f64()
        );
    }
}

/// [`serve_on`] over `host`, whose sessions get `close_deadline` to close after the client left or `stop` was cancelled.
async fn serve_host<R, W>(
    reader: R,
    writer: W,
    host: SessionHost,
    env: EnvFn,
    close_deadline: std::time::Duration,
    stop: &CancellationToken,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let config =
        AcpServerConfig::new(host.clone()).with_env_lookup(Arc::new(move |name| env(name)));
    let served = crate::headless::until_stopped(stop, serve_acp(reader, writer, config))
        .await
        .unwrap_or(Ok(()));
    close(&host, close_deadline).await;
    served.map_err(|e| e.to_string())
}

/// Serves ACP on stdin and stdout until the client disconnects or a signal says to end; `Ok(true)` for a signal.
pub async fn serve_stdio(options: &Options) -> Result<bool, String> {
    let env: EnvFn = Arc::new(|name| std::env::var(name).ok());
    let store = open_store(options, &*env)?;
    let stop = CancellationToken::new();
    let interrupted = crate::headless::stop_on_signal(stop.clone());
    serve_on(
        tokio::io::stdin(),
        tokio::io::stdout(),
        options,
        env,
        store,
        None,
        &stop,
    )
    .await?;
    Ok(interrupted.load(std::sync::atomic::Ordering::SeqCst))
}

/// Serves ACP on the given streams with an in-memory session store (tests drive this).
pub async fn serve<R, W>(
    reader: R,
    writer: W,
    options: &Options,
    env: EnvFn,
) -> Result<(), AcpError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let store = SessionStore::open_in_memory().expect("in-memory session store");
    let stop = CancellationToken::new();
    serve_on(reader, writer, options, env, store, None, &stop)
        .await
        .map_err(|message| AcpError::Io(std::io::Error::other(message)))
}

/// Serves ACP on the given streams as `serve-acp` does (the session store of the config folder, else
/// the default one), with `model` answering every turn (tests drive this).
pub async fn serve_with_model<R, W>(
    reader: R,
    writer: W,
    options: &Options,
    env: EnvFn,
    model: Arc<dyn ish_models::ModelBackend>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let store = open_store(options, &*env)?;
    let stop = CancellationToken::new();
    serve_on(reader, writer, options, env, store, Some(model), &stop).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session's folder is looked up when it opens: a link put in its place later is not followed.
    #[cfg(unix)]
    #[test]
    fn a_session_works_in_the_folder_it_was_opened_in() {
        let factory = CodingSessionFactory {
            asked: Default::default(),
            options: crate::cli::parse_options_from(["serve-acp".to_string()].into_iter()).unwrap(),
            env: Arc::new(|_| None),
            jobs: None,
            container: None,
            mode: Mode::Auto,
            model: None,
            folders: Default::default(),
            terminal: None,
            turn_key: Default::default(),
        };
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap();
        for name in ["work", "other"] {
            std::fs::create_dir(at.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(at.join("work"), at.join("named")).unwrap();
        let named = at.join("named");
        let cwd = named.to_str();
        factory.session_opened("one", cwd);
        // The name leads elsewhere now, the folder is still there.
        std::fs::remove_file(&named).unwrap();
        std::os::unix::fs::symlink(at.join("other"), &named).unwrap();
        assert_eq!(factory.settled_folder("one", cwd).unwrap(), at.join("work"));
        std::fs::rename(at.join("work"), at.join("moved")).unwrap();
        std::os::unix::fs::symlink(at.join("other"), at.join("work")).unwrap();
        let error = factory.settled_folder("one", cwd).unwrap_err();
        assert!(error.message.contains("no longer the folder"), "{error:?}");
        // Opened again, it is what the name says then.
        factory.session_closed("one");
        factory.session_opened("one", cwd);
        assert_eq!(
            factory.settled_folder("one", cwd).unwrap(),
            at.join("other")
        );
    }

    /// The session host says where a session works when it opens, when it moves, and when it is loaded again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sessions_folder_is_settled_before_its_first_turn() {
        let factory = Arc::new(CodingSessionFactory {
            asked: Default::default(),
            options: crate::cli::parse_options_from(["serve-acp".to_string()].into_iter()).unwrap(),
            env: Arc::new(|_| None),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            folders: Default::default(),
            terminal: None,
            turn_key: Default::default(),
        });
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap();
        for name in ["one", "two"] {
            std::fs::create_dir(at.join(name)).unwrap();
            std::os::unix::fs::symlink(at.join(name), at.join(format!("to-{name}"))).unwrap();
        }
        let named = |name: &str| Some(at.join(name).to_str().unwrap().to_owned());
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: factory.clone(),
            jobs: Arc::new(ish_engine::session::NoJobs),
        });
        let session = host
            .start_session(ish_data_plane::events::SessionOptions {
                cwd: named("to-one"),
                ..Default::default()
            })
            .await
            .unwrap();
        let id = session.id().to_owned();
        let settled = || factory.folders.lock().unwrap().get(&id).cloned();
        assert_eq!(settled(), Some(at.join("one")));
        let moved = ish_engine::session::LoadOptions {
            cwd: named("to-two"),
            ..Default::default()
        };
        host.load_session_with(&id, moved).await.unwrap();
        assert_eq!(settled(), Some(at.join("two")));
        session.close().await;
        assert_eq!(settled(), None);
        host.load_session(&id, None).await.unwrap();
        assert_eq!(settled(), Some(at.join("two")));
    }

    /// A closed session leaves no temporary folder of its commands, unless its background jobs go on in it.
    #[test]
    fn a_closed_session_has_its_temporary_folder_removed() {
        for (args, kept) in [
            (&["serve-acp"][..], false),
            (&["serve-acp", "--isolated=force"], true),
        ] {
            let args = args.iter().map(|arg| arg.to_string());
            let factory = CodingSessionFactory {
                asked: Default::default(),
                folders: Default::default(),
                terminal: None,
                turn_key: Default::default(),
                options: crate::cli::parse_options_from(args).unwrap(),
                env: Arc::new(|_| None),
                container: None,
                jobs: None,
                mode: Mode::Auto,
                model: None,
            };
            let dir = tempfile::tempdir().unwrap();
            let id = format!("test-close-{}-{kept}", std::process::id());
            let sandbox = ish_caps::LocalSandbox::new(dir.path().to_str().unwrap())
                .with_session_output_dir(&id);
            let folder = sandbox.output_folder().unwrap();
            std::fs::create_dir(folder.join("tmp")).unwrap();
            std::fs::write(folder.join("bash-1.out"), "x").unwrap();
            factory.session_closed(&id);
            assert_eq!(folder.join("tmp").exists(), kept);
            assert!(folder.join("bash-1.out").exists());
            ish_caps::LocalSandbox::remove_session_output_dir(&id).unwrap();
        }
    }
    use crate::cli::parse_options_from;

    fn env_of(pairs: &[(&str, &str)]) -> EnvFn {
        let map: std::collections::BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Arc::new(move |name| map.get(name).cloned())
    }

    /// The jobs folder is this user's own: `<temp>/ish-<uid>/code-jobs` on Unix (the effective uid),
    /// `<temp>/ish-code-jobs` on Windows, whose temp folder is per-user.
    #[test]
    fn the_jobs_folder_is_in_the_per_user_temp_folder() {
        #[cfg(unix)]
        let expected = std::env::temp_dir()
            .join(format!("ish-{}", unsafe { libc::geteuid() }))
            .join("code-jobs");
        #[cfg(windows)]
        let expected = std::env::temp_dir().join("ish-code-jobs");
        assert_eq!(jobs_dir(), expected);
    }

    /// A job host whose jobs of one session never end (until the test lets go).
    struct StuckJobs {
        stuck: std::sync::Mutex<Option<String>>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl ish_engine::session::JobHost for StuckJobs {
        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ish_engine::session::JobNotice> {
            tokio::sync::broadcast::channel(1).1
        }
        fn list(&self, _session_id: &str) -> Vec<ish_data_plane::events::JobInfo> {
            Vec::new()
        }
        fn end(
            &self,
            _session_id: &str,
            job_id: &str,
        ) -> Result<ish_engine::session::JobEnd, UiError> {
            Err(invalid(format!("unknown job '{job_id}'")))
        }
        fn end_all(
            &self,
            session_id: &str,
            _within: std::time::Duration,
        ) -> ish_engine::session::JobsEnded {
            if self.stuck.lock().unwrap().as_deref() == Some(session_id) {
                let (released, changed) = &*self.release;
                let mut done = released.lock().unwrap();
                while !*done {
                    done = changed.wait(done).unwrap();
                }
            }
            Default::default()
        }
        fn adopt(
            &self,
            _session_id: &str,
            recorded: &[ish_engine::session::JobRecord],
        ) -> Vec<ish_engine::session::JobRecord> {
            recorded.to_vec()
        }
    }

    /// Lets the stuck close go when the test ends, however it ends.
    struct Release(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

    impl Drop for Release {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }
    }

    struct NoTurns;

    impl SessionFactory for NoTurns {
        fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            Err(invalid("no turn runs in this test"))
        }
    }

    /// The client left and one session cannot finish closing: the others are closed and the
    /// server returns when the deadline passes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_disconnect_closes_the_sessions_within_the_deadline() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let _release = Release(release.clone());
        let jobs = Arc::new(StuckJobs {
            stuck: std::sync::Mutex::new(None),
            release,
        });
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: Arc::new(NoTurns),
            jobs: jobs.clone(),
        });
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_read, server_write) = tokio::io::split(server);
        let (served_host, env) = (host.clone(), env_of(&[]));
        let serving = tokio::spawn(async move {
            let stop = CancellationToken::new();
            let limit = std::time::Duration::from_secs(2);
            serve_host(server_read, server_write, served_host, env, limit, &stop).await
        });
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(client_read).lines();
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let mut sessions = Vec::new();
        for id in 0..7 {
            let request = if id == 0 {
                json!({"jsonrpc": "2.0", "id": id, "method": "initialize",
                       "params": {"protocolVersion": 1, "clientCapabilities": {}}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "method": "session/new",
                       "params": {"cwd": cwd, "mcpServers": []}})
            };
            client_write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let answer = loop {
                let line = tokio::time::timeout(WAIT, lines.next_line())
                    .await
                    .expect("the server answers")
                    .unwrap()
                    .expect("the server is connected");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == json!(id) {
                    break message;
                }
            };
            if let Some(session) = answer["result"]["sessionId"].as_str() {
                sessions.push(session.to_string());
            }
        }
        assert_eq!(sessions.len(), 6);
        *jobs.stuck.lock().unwrap() = Some(sessions[0].clone());
        client_write.shutdown().await.unwrap();
        drop(client_write);
        let started = std::time::Instant::now();
        tokio::time::timeout(WAIT, serving)
            .await
            .expect("the server returns although a session is still closing")
            .expect("server task")
            .expect("the server ends without an error");
        assert!(started.elapsed() >= std::time::Duration::from_secs(2));
        for session in &sessions[1..] {
            assert_eq!(
                host.summary(session).unwrap().closed_reason.as_deref(),
                Some("closed"),
                "{session} was left open"
            );
        }
        assert_eq!(host.summary(&sessions[0]).unwrap().closed_reason, None);
    }

    /// `--config-dir` (and the default store's folder) is created readable by its owner only.
    #[cfg(unix)]
    #[test]
    fn the_session_store_folder_is_created_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "ish-acp-store-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = root.join("config");
        let options = parse_options_from(
            ["serve-acp", "--config-dir", &dir.to_string_lossy()]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap();
        open_store(&options, &|_| None).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(mode, 0o700, "{mode:o}");
    }

    #[test]
    fn a_session_knows_the_keys_in_the_environment_and_the_one_its_turn_used() {
        let arguments = ["serve-acp", "--api-key-env", "MY_KEY"];
        let options = parse_options_from(arguments.into_iter().map(str::to_string)).unwrap();
        let factory = CodingSessionFactory {
            options,
            env: env_of(&[
                ("MY_KEY", "key-of-this-agent-1"),
                ("OPENAI_API_KEY", "key-of-the-provider-2"),
            ]),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            folders: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        let known = factory.secrets();
        for key in ["key-of-this-agent-1", "key-of-the-provider-2"] {
            assert!(known.iter().any(|known| known == key), "{key}");
        }
        // as a turn leaves it that took its key from the credential store
        let stored = crate::credentials::Secret::new("key-from-the-store-3".into());
        *factory.turn_key.lock().unwrap() = Some(stored);
        assert!(factory.secrets().contains(&"key-from-the-store-3".into()));
    }

    #[test]
    fn a_session_knows_the_key_of_the_credential_store_before_its_first_turn() {
        let dir = std::env::temp_dir().join(format!("ish-acp-key-{}", std::process::id()));
        let store = crate::credentials::Credentials::of(Some(&dir), &|_| None);
        let arguments = ["serve-acp", "--config-dir", &dir.to_string_lossy()];
        let options = parse_options_from(arguments.into_iter().map(str::to_string)).unwrap();
        let factory = CodingSessionFactory {
            folders: Default::default(),
            options,
            env: env_of(&[]),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        let key = "key-from-the-store-3".to_string();
        let settings = factory.started().unwrap();
        store
            .store(settings.provider_api.provider(), &settings.base_url, &key)
            .unwrap();
        let known = factory.secrets();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(known.contains(&key));
    }

    #[test]
    fn a_credential_store_that_cannot_be_read_is_asked_again_until_it_gives_the_key() {
        let dir = std::env::temp_dir().join(format!("ish-acp-unread-{}", std::process::id()));
        // a folder in the place of the key file
        std::fs::create_dir_all(dir.join("credentials.json")).unwrap();
        let arguments = ["serve-acp", "--config-dir", &dir.to_string_lossy()];
        let options = parse_options_from(arguments.into_iter().map(str::to_string)).unwrap();
        // this variable is read each time the store is
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();
        let factory = CodingSessionFactory {
            folders: Default::default(),
            options,
            env: Arc::new(move |name| match name {
                "HOME" => Some("/nowhere".into()),
                "ISH_CREDENTIAL_STORE" => {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some("file".into())
                }
                _ => None,
            }),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        assert!(factory.secrets().is_empty());
        assert!(factory.secrets().is_empty());
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
        // the turn asks for itself, and says why it has no key
        let error = factory.settings(&Default::default()).unwrap_err();
        assert!(error.message.contains("credentials.json"), "{error:?}");
        // the store is mended and a key stored: it is known without a turn
        std::fs::remove_dir(dir.join("credentials.json")).unwrap();
        let key = "key-stored-later-4".to_string();
        let settings = factory.started().unwrap();
        crate::credentials::Credentials::of(Some(&dir), &|_| None)
            .store(settings.provider_api.provider(), &settings.base_url, &key)
            .unwrap();
        assert!(factory.secrets().contains(&key));
        let read = reads.load(std::sync::atomic::Ordering::SeqCst);
        // and once had, it is not asked for again
        assert!(factory.secrets().contains(&key));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), read);
    }

    #[test]
    fn auth_env_names_includes_provider_defaults_and_custom_env() {
        let options = parse_options_from(
            [
                "serve-acp",
                "--provider-api",
                "anthropic",
                "--api-key-env",
                "MY_KEY",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .unwrap();
        let factory = CodingSessionFactory {
            folders: Default::default(),
            options,
            env: env_of(&[]),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        let names = factory.auth_env_names();
        assert!(names.iter().any(|n| n == "ANTHROPIC_API_KEY"), "{names:?}");
        assert!(names.iter().any(|n| n == "MY_KEY"), "{names:?}");

        let default_options =
            parse_options_from(["serve-acp"].into_iter().map(str::to_string)).unwrap();
        let default_factory = CodingSessionFactory {
            folders: Default::default(),
            options: default_options,
            env: env_of(&[("ISH_API_KEY_ENV", "ENV_CUSTOM_KEY")]),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        let default_names = default_factory.auth_env_names();
        assert!(
            default_names.iter().any(|n| n == "OPENAI_API_KEY"),
            "{default_names:?}"
        );
        assert!(
            default_names.iter().any(|n| n == "ENV_CUSTOM_KEY"),
            "{default_names:?}"
        );
    }

    /// The user starts a container and is told which of their programs it does not hold.
    #[test]
    fn a_start_in_a_container_names_the_users_servers_and_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(&dir.path().join("sessions.db")).unwrap();
        assert!(users_programs(&store).is_empty());
        let settings = json!({
            "mcp_servers": [
                {"name": "deploy", "command": "deploy"},
                {"name": "wiki", "url": "https://wiki.example/mcp"}
            ],
            "hooks": [{"id": "tidy", "event": "turn_end", "command": ["tidy", "words"]}]
        });
        std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
        let lines = crate::container::start_lines("in a container".into(), users_programs(&store));
        let expected = [
            "in a container",
            "sandbox: MCP server 'deploy' runs on this machine, not in the sandbox",
            "sandbox: MCP server 'wiki' is called from this machine, not from the sandbox",
            "sandbox: hook 'tidy' (turn_end) runs on this machine, not in the sandbox",
        ];
        assert_eq!(lines, expected);
    }

    /// A server has no session yet: what it says as it starts holds only while nothing that counts more differs.
    #[test]
    fn a_server_says_what_may_change_the_sandbox_it_starts_with() {
        let said = |args: &[&str]| {
            let args = ["serve-acp"].iter().chain(args).map(|arg| arg.to_string());
            sandbox_at_start(&parse_options_from(args).unwrap(), &env_of(&[]))
        };
        assert_eq!(said(&["--sandbox", "off"]), None);
        if !ish_caps::confine::status().files {
            let line = said(&[]).unwrap();
            assert!(line.starts_with("warning: sandbox: not_enforced"), "{line}");
            return;
        }
        let line = said(&[]).unwrap();
        assert!(line.starts_with("sandbox: workspace:"), "{line}");
        assert!(line.ends_with("unless the client or a settings file chooses another"));
        let line = said(&["--sandbox", "workspace_network"]).unwrap();
        assert!(line.starts_with("sandbox: workspace_network:"), "{line}");
        assert!(line.ends_with("unless the client chooses another"));
    }

    /// Planner, subagents and skills are options of the session; what a flag or a variable says counts before the
    /// settings files.
    #[test]
    fn features_are_switched_per_session_and_flags_count_before_the_files() {
        let dir = std::env::temp_dir().join(format!("ish-acp-features-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_str().unwrap();
        let factory = |args: &[&str], env: &[(&'static str, &'static str)]| {
            let args = ["serve-acp"].iter().chain(args).map(|arg| arg.to_string());
            CodingSessionFactory {
                folders: Default::default(),
                terminal: None,
                options: parse_options_from(args).unwrap(),
                env: env_of(env),
                container: None,
                jobs: None,
                mode: Mode::Auto,
                model: None,
                turn_key: Default::default(),
                asked: Default::default(),
            }
        };
        let key = [("OPENAI_API_KEY", "fake-key-for-the-test")];
        let plain = factory(&[], &key);
        assert!(plain.default_settings().settings_files);
        let values = |factory: &CodingSessionFactory| {
            let all = factory.config_options(&SessionContext::default());
            let feature = |key: &str| all.iter().find(|o| o.key == key).unwrap().value.clone();
            json!([feature("planner"), feature("subagents"), feature("skills")])
        };
        assert_eq!(values(&plain), json!([false, false, false]));
        let tools = |config: Value| {
            let config = serde_json::from_value(config).unwrap();
            let build = TurnBuild {
                cwd: Some(cwd),
                ..TurnBuild::new("features-test", Mode::Auto, &config)
            };
            let agent = plain.build_turn(&build).unwrap();
            let names = agent.tools.iter().map(|tool| tool.name().to_string());
            names.collect::<std::collections::BTreeSet<_>>()
        };
        let off = tools(json!({}));
        let on = tools(json!({"planner": true, "subagents": true}));
        let added: Vec<_> = on.difference(&off).map(String::as_str).collect();
        assert!(
            added.contains(&"task") && added.contains(&"update_plan"),
            "{added:?}"
        );
        let native = factory(&["--provider-api", "anthropic", "--model", "m"], &[]);
        let called = native.called_model(&SessionContext::default(), "chosen");
        assert_eq!(called, Some(("anthropic".into(), "chosen".into())));
        let keys = ["mode", "model", "models", "effort", "sandbox", "planner"];
        for key in keys {
            assert!(!plain.given(key), "{key}");
        }
        let given = factory(
            &["--mode", "ask", "--planner", "--model", "m"],
            &[
                ("ISH_EFFORT", "low"),
                ("ISH_SANDBOX", "off"),
                ("ISH_MODELS", "a,b"),
            ],
        );
        for key in keys {
            assert!(given.given(key), "{key}");
        }
        let flags = factory(&["--sandbox", "off", "--models", "a"], &[]);
        assert!(flags.given("sandbox") && flags.given("models"));
        assert!(factory(&[], &[("OPENAI_MODEL", "m")]).given("model"));
        assert_eq!(values(&given), json!([true, false, false]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_reports_invalid_request_on_bad_effort_not_auth_required() {
        let options = parse_options_from(
            ["serve-acp", "--provider-api", "anthropic"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap();
        let factory = CodingSessionFactory {
            folders: Default::default(),
            options,
            env: env_of(&[]),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        let mut bad_effort = std::collections::BTreeMap::new();
        bad_effort.insert("effort".into(), json!("extreme"));
        let err = factory.settings(&bad_effort).unwrap_err();
        assert_eq!(err.code, UiErrorCode::InvalidRequest);

        let empty = std::collections::BTreeMap::new();
        let auth_err = factory.settings(&empty).unwrap_err();
        assert_eq!(auth_err.code, UiErrorCode::AuthRequired);
        assert_eq!(
            auth_err.details,
            json!({"variables": ["ANTHROPIC_API_KEY"], "auth_methods": ["ish-code-login"]})
        );
    }

    /// A readonly session builds a new agent for each turn: a path stored in turn 1 is readable in
    /// turn 2.
    #[tokio::test]
    async fn a_readonly_session_reads_in_turn_two_an_output_stored_in_turn_one() {
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let workspace = std::env::temp_dir().join(format!("ish-acp-ws-{unique}"));
        std::fs::create_dir_all(&workspace).unwrap();
        let wide: Vec<String> = (1..=150)
            .map(|i| format!("wide {i:03} {}", "y".repeat(300)))
            .collect();
        std::fs::write(workspace.join("wide.txt"), wide.join("\n") + "\n").unwrap();
        let options = parse_options_from(["serve-acp"].into_iter().map(str::to_string)).unwrap();
        let factory = CodingSessionFactory {
            folders: Default::default(),
            options,
            env: env_of(&[("OPENAI_API_KEY", "fake-key-for-the-test")]),
            container: None,
            jobs: None,
            mode: Mode::Auto,
            model: None,
            turn_key: Default::default(),
            terminal: None,
            asked: Default::default(),
        };
        let session_id = format!("acp-test-{unique}");
        let config = std::collections::BTreeMap::new();
        let cwd = workspace.to_string_lossy().into_owned();
        let turn = || {
            factory
                .build_turn(&TurnBuild {
                    session_id: &session_id,
                    mode: Mode::Readonly,
                    config: &config,
                    cwd: Some(&cwd),
                    ..TurnBuild::new(&session_id, Mode::Readonly, &config)
                })
                .unwrap()
        };
        let tool = |agent: &TurnAgent, name: &str| {
            agent
                .tools
                .iter()
                .find(|t| t.name() == name)
                .unwrap()
                .clone()
        };
        let first = turn();
        let capped = tool(&first, "grep")
            .call(json!({"pattern": "wide", "path": "wide.txt"}))
            .await
            .unwrap();
        let path = capped
            .split("full output: ")
            .nth(1)
            .and_then(|rest| rest.split(" — use").next())
            .unwrap_or_else(|| panic!("no stored path in: {capped}"))
            .to_string();
        let second = turn();
        let text = tool(&second, "read")
            .call(json!({"path": path}))
            .await
            .unwrap_or_else(|e| panic!("turn 2 could not read {path}: {e}"));
        assert!(text.contains("wide 100"), "{text}");
        let folder = std::path::Path::new(&path).parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(folder);
        let _ = std::fs::remove_dir_all(workspace);
    }
}

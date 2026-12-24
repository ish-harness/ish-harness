//! A session whose commands and files are in a sandbox apart from this machine: what `session.info` says of it, the one
//! value its `sandbox` option has, and its folders, which stay as they were when its sandbox was made.

use super::in_force::InForce;
use super::store::SessionState;
use super::user_hooks::HookEntry;
use super::{Session, SessionFiles};
use crate::settings::file::SettingsFile;
use crate::settings::resolve::Server;
use ish_data_plane::events::{
    ConfigOption, FolderPresence, ForkedFiles, McpServerSpec, NetworkConfinement, SandboxMode,
    SandboxState, UiError, WorkspaceFolder,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What the first message of a fork starts with when the files of the session it was copied from are not there.
pub(super) const FORK_NOTE: &str = "[This conversation was copied from another session. The files and processes of that \
     session's sandbox were not: this session has a new sandbox, with the folders of the user's machine that it was \
     given. Look before you rely on a file from earlier.]";

impl SessionFiles {
    /// What confines the commands of `session` when all of them run in sandboxes apart; else `None`, and the session's
    /// options say.
    pub(super) fn confinement(&self, session: Option<&str>) -> Option<SandboxState> {
        let sandboxes = match self {
            SessionFiles::Machine => return None,
            SessionFiles::Sandbox(sandbox) => std::slice::from_ref(sandbox),
            SessionFiles::Several(sandboxes) => sandboxes,
        };
        let mut states = sandboxes.iter().map(|sandbox| sandbox.confinement(session));
        let mut state = states.next()?;
        for other in states {
            if other.network == NetworkConfinement::Allowed {
                state.network = other.network;
                if state.mode == SandboxMode::Container {
                    state.mode = SandboxMode::ContainerNetwork;
                }
            }
            state.write_roots.extend(other.write_roots);
            state.limits.extend(other.limits);
        }
        state.write_roots.sort();
        state.write_roots.dedup();
        state.limits.sort();
        state.limits.dedup();
        Some(state)
    }

    /// The one value of the `sandbox` option, when the agent's sandboxes leave no choice.
    pub(super) fn fixed_mode(&self) -> Option<SandboxMode> {
        self.confinement(None).map(|state| state.mode)
    }

    /// Whether a session of this agent can have the sandbox `asked` for. No other one is taken in its place.
    pub(super) fn check_mode(&self, asked: Option<SandboxMode>) -> Result<(), UiError> {
        let Some(asked) = asked else {
            return Ok(());
        };
        match self.fixed_mode() {
            Some(fixed) if fixed == asked => Ok(()),
            Some(fixed) => Err(UiError::invalid_argument(format!(
                "the agent's own sandbox leaves the option 'sandbox' one value: '{}', not '{}'",
                fixed.as_str(),
                asked.as_str()
            ))),
            None if asked.is_apart() => Err(UiError::invalid_argument(format!(
                "sandbox '{}' needs an agent whose Sandbox is one; this agent works on this machine",
                asked.as_str()
            ))),
            None => Ok(()),
        }
    }

    /// Whether a stored session whose tools worked in `before` (`None`: on this machine) can go on with this agent. Its
    /// conversation is about the files there, so it goes on neither on this machine after a sandbox nor the other way
    /// round, whatever the load asks for.
    pub(super) fn check_place(&self, before: Option<SandboxMode>) -> Result<(), UiError> {
        let kind = |mode: Option<SandboxMode>| match mode.filter(|mode| mode.is_apart()) {
            None => ("on this machine", "that works on this machine"),
            Some(SandboxMode::App) => ("in a sandbox of the application", "with that sandbox"),
            Some(_) => ("in a container", "with a container"),
        };
        let ((was, with), (is, _)) = (kind(before), kind(self.fixed_mode()));
        if was == is {
            return Ok(());
        }
        Err(UiError::conflict(format!(
            "the tools of this session worked {was}, and those of this agent work {is}; load the session with an agent \
             {with}, or start a new session"
        ))
        .with_details(json!({"reason": "sandbox"})))
    }

    /// Gives `state`, which can go on here ([`Self::check_place`]), the sandbox this agent has now: whether a container has
    /// the network is the agent's present setting, not what the session once asked for or had.
    pub(super) fn take_place(&self, state: &mut SessionState) {
        let Some(fixed) = self.fixed_mode() else {
            return;
        };
        state.apart = Some(fixed);
        if let Some(asked) = &mut state.sandbox {
            *asked = fixed;
        }
        if let Some(option) = state.config.get_mut("sandbox") {
            *option = json!(fixed);
        }
    }

    /// The `sandbox` option as this agent has it.
    pub(super) fn fix_option(&self, option: &mut ConfigOption) {
        if option.key != "sandbox" {
            return;
        }
        match self.fixed_mode() {
            Some(fixed) => {
                option.value = json!(fixed);
                option.allowed_values = vec![json!(fixed)];
            }
            // What `check_mode` refuses is not offered.
            None => option.allowed_values.retain(|value| {
                let mode = value.as_str().and_then(SandboxMode::parse);
                !mode.is_some_and(SandboxMode::is_apart)
            }),
        }
    }

    /// `path`, a folder `session` was given, as its tools name it.
    pub(super) fn folder(&self, session: Option<&str>, path: &str) -> WorkspaceFolder {
        let state = |there: bool| match there {
            true => FolderPresence::Present,
            false => FolderPresence::Missing,
        };
        // Of a folder of this machine: one that is there under its own name, not a link to another.
        let named = |path: &str| state(super::in_force::added_folder(path).is_some());
        let there = |path: &Path| state(path.is_dir());
        let own = |state| WorkspaceFolder {
            path: path.to_string(),
            host_path: None,
            state,
        };
        let sandbox = match self {
            SessionFiles::Machine => return own(named(path)),
            SessionFiles::Several(_) => return own(FolderPresence::Present),
            SessionFiles::Sandbox(sandbox) => sandbox,
        };
        if sandbox.mounts_workspace() {
            let inside = sandbox.inside(path).unwrap_or_else(|_| path.to_string());
            return WorkspaceFolder {
                host_path: (inside != path).then(|| path.to_string()),
                path: inside,
                state: there(Path::new(path)),
            };
        }
        let mounts = sandbox.mounts(session);
        match mounts.iter().find(|mount| mount.target == path) {
            Some(mount) => WorkspaceFolder {
                path: path.to_string(),
                host_path: Some(mount.source.to_string_lossy().into_owned()),
                state: there(&mount.source),
            },
            // Only the sandbox could say, and this starts none.
            None => own(FolderPresence::Present),
        }
    }

    /// Whether the folders a client names are folders of this machine: its own, or ones a sandbox gets as they are.
    pub(super) fn names_folders_of_this_machine(&self) -> bool {
        match self {
            SessionFiles::Machine => true,
            SessionFiles::Sandbox(sandbox) => sandbox.mounts_workspace(),
            SessionFiles::Several(_) => false,
        }
    }

    /// Those of a session's added `folders` that are in place. What lies in a sandbox only it could say, and none is
    /// started for that.
    pub(super) fn present(&self, folders: &[String]) -> Vec<String> {
        match self.names_folders_of_this_machine() {
            true => super::in_force::present_folders(folders),
            false => folders.to_vec(),
        }
    }

    /// The added folders named at a start or a load, as they are kept.
    pub(super) fn added(
        &self,
        cwd: Option<&str>,
        named: Option<&[String]>,
    ) -> Result<Vec<String>, UiError> {
        if self.names_folders_of_this_machine() {
            return super::permissions::added_folders(cwd, named);
        }
        let mut folders: Vec<String> = Vec::new();
        for path in named.unwrap_or_default() {
            if !self.is_absolute(path) {
                return Err(UiError::invalid_argument(
                    "an added folder must be an absolute path",
                ));
            }
            if cwd != Some(path) && !folders.contains(path) {
                folders.push(path.clone());
            }
        }
        super::permissions::check_count(&folders)?;
        Ok(folders)
    }

    /// The folders of this machine that commands of the session `id`, in `state`, can change from their sandbox.
    /// `None`: the session works on this machine itself.
    pub(super) fn writable_here(&self, id: &str, state: &SessionState) -> Option<Vec<PathBuf>> {
        let sandboxes = match self {
            SessionFiles::Machine => return None,
            SessionFiles::Sandbox(sandbox) => std::slice::from_ref(sandbox),
            SessionFiles::Several(sandboxes) => sandboxes,
        };
        let mut folders = Vec::new();
        for sandbox in sandboxes {
            // (its folders are not mounted before it opens)
            if sandbox.mounts_workspace() {
                folders.extend(state.all_folders().iter().map(PathBuf::from));
            }
            let mounts = sandbox.mounts(Some(id)).into_iter();
            folders.extend(mounts.filter(|m| m.writable).map(|m| m.source));
        }
        folders.sort();
        folders.dedup();
        Some(folders)
    }

    /// The folders of the session `id` as its tools name them, the working folder first.
    pub(super) fn names(&self, id: &str, state: &SessionState) -> Vec<String> {
        let folders = state.all_folders();
        let mut names: Vec<String> = folders
            .iter()
            .map(|folder| self.folder(Some(id), folder).path)
            .collect();
        if state.cwd.is_none() {
            if let SessionFiles::Sandbox(sandbox) = self {
                names.insert(0, sandbox.working_dir().to_string());
            }
        }
        names
    }

    /// Those of [`Self::writable_here`] whose files are recorded, so that a change can go back. The common folder of a
    /// linked worktree is git's own.
    pub(super) fn recorded_here(&self, id: &str, state: &SessionState) -> Option<Vec<PathBuf>> {
        let folders = match self {
            // One name may mean a file of each.
            SessionFiles::Several(_) => Vec::new(),
            _ => self.writable_here(id, state)?,
        };
        let work = folders.into_iter().filter(|f| !f.ends_with(".git"));
        Some(work.filter(|folder| folder.is_dir()).collect())
    }

    /// Whether a new session finds the files another session made.
    pub(super) fn forked(&self) -> ForkedFiles {
        let own = match self {
            SessionFiles::Machine => false,
            SessionFiles::Sandbox(sandbox) => sandbox.per_session(),
            SessionFiles::Several(sandboxes) => sandboxes.iter().any(|one| one.per_session()),
        };
        match own {
            true => ForkedFiles::SandboxNotCopied,
            false => ForkedFiles::Unchanged,
        }
    }
}

impl SessionFiles {
    /// The name inside of `folder`, a folder of this machine, when the sandbox has it under another one. A client of ACP
    /// names its folders as this machine does. One of this machine that the sandbox does not have is an error.
    pub(crate) fn client_folder(&self, folder: &str) -> Result<String, String> {
        let SessionFiles::Sandbox(sandbox) = self else {
            return Ok(folder.to_string());
        };
        if sandbox.mounts_workspace() {
            return Ok(folder.to_string());
        }
        let real = ish_data_plane::paths::canonicalize(Path::new(folder)).ok();
        let mounts = sandbox.mounts(None).into_iter();
        let covering = mounts.filter_map(|mount| {
            let rest = real.as_ref()?.strip_prefix(&mount.source).ok()?;
            let rest = rest.iter().map(|part| part.to_str());
            let rest = rest.collect::<Option<Vec<_>>>()?.join("/");
            let inside = format!("{}/{rest}", mount.target.trim_end_matches('/'));
            Some((mount.source.as_os_str().len(), inside))
        });
        let found = covering.max_by_key(|(length, _)| *length);
        let Some((_, inside)) = found else {
            // Else it is a name inside the sandbox.
            return match real.is_some() && sandbox.session_folder(folder).is_err() {
                true => Err(format!(
                    "'{folder}' is a folder of this machine that the sandbox does not have"
                )),
                false => Ok(folder.to_string()),
            };
        };
        Ok(match inside.trim_end_matches('/') {
            "" => "/".to_string(),
            inside => inside.to_string(),
        })
    }
}

impl SessionFiles {
    /// A client's own name of `folder`, a folder of a session.
    pub(crate) fn to_client(&self, folder: &str) -> String {
        let sandbox = match self {
            SessionFiles::Sandbox(sandbox) if !sandbox.mounts_workspace() => sandbox,
            _ => return folder.to_string(),
        };
        let names = sandbox.mounts(None).into_iter();
        let names = names.map(|m| (m.target, m.source.to_string_lossy().into_owned()));
        let names: Vec<_> = names.collect();
        ish_data_plane::acp::mapping::client_path(folder, &names).unwrap_or(folder.to_string())
    }
}

impl Session {
    /// The working folder as the session's tools name it, and the folders of this machine by their names there and here;
    /// `None` when the files are on this machine.
    pub(crate) fn sandbox_names(&self) -> (Option<String>, Option<Vec<(String, String)>>) {
        let folders = self.state.lock().all_folders();
        let cwd = self.cwd();
        match self.factory().files() {
            SessionFiles::Machine | SessionFiles::Several(_) => (cwd, None),
            SessionFiles::Sandbox(sandbox) => {
                let cwd = cwd.map(|cwd| sandbox.inside(&cwd).unwrap_or(cwd));
                (cwd, Some(sandbox.host_names(&self.id, &folders)))
            }
        }
    }

    /// The folders of a sandbox apart are there from its making on.
    pub(super) fn folders_can_change(&self) -> Result<(), UiError> {
        match self.factory().files() {
            SessionFiles::Machine => Ok(()),
            SessionFiles::Sandbox(_) | SessionFiles::Several(_) => Err(UiError::unavailable(
                "container_started",
                "the folders of a session in a sandbox are the ones it was started or loaded with",
            )),
        }
    }
}

impl Session {
    /// A session that is open keeps the folders its container has: with others the next call would get a new container,
    /// and what was installed or runs in this one would be gone.
    pub(super) fn keeps_mounted_folders(
        &self,
        now: &SessionState,
        next: &SessionState,
    ) -> Result<(), UiError> {
        let files = self.factory().files();
        let mounted = match &files {
            SessionFiles::Machine => false,
            SessionFiles::Sandbox(sandbox) => sandbox.mounts_workspace(),
            SessionFiles::Several(sandboxes) => sandboxes.iter().any(|s| s.mounts_workspace()),
        };
        if !mounted || now.all_folders() == next.all_folders() {
            return Ok(());
        }
        Err(UiError::unavailable(
            "container_started",
            "the session is open, and its container has the folders it was opened with: close it before you load it with \
             others",
        ))
    }

    /// What of this session runs on this machine although its commands and files are in a sandbox: a line for each MCP
    /// server and hook. Empty when the commands run on this machine too.
    pub fn programs_here(&self) -> Vec<String> {
        let given = self.state.lock().mcp_servers.clone();
        of_session(&*self.factory(), &given, self.settings_read().as_deref())
    }
}

/// [`Session::programs_here`] of a session of `factory` with the servers `given` by its client and the settings `read`.
pub(super) fn of_session(
    factory: &dyn super::SessionFactory,
    given: &[McpServerSpec],
    read: Option<&InForce>,
) -> Vec<String> {
    if factory.files().fixed_mode().is_none() {
        return Vec::new();
    }
    let effective = read.and_then(|read| read.effective.as_ref());
    let of_files = effective.iter().flat_map(|e| &e.mcp_servers);
    let of_files = of_files.filter_map(|server| match server {
        Server::File {
            entry,
            files: Ok(_),
            ..
        } => Some((&*entry.name, entry.url.is_some())),
        _ => None,
    });
    let servers = given.iter().map(|spec| (&*spec.name, spec.url.is_some()));
    let hooks = effective.iter().flat_map(|e| &e.hooks);
    lines(servers.chain(of_files), hooks.map(|hook| &hook.entry))
}

/// What the user's settings file `settings` starts on this machine, also for a session whose commands and files are in
/// a sandbox: a line for each MCP server and hook.
pub fn programs_here(settings: &SettingsFile) -> Vec<String> {
    let servers = settings.mcp_servers.iter();
    let servers = servers.map(|entry| (&*entry.name, entry.url.is_some()));
    lines(servers, settings.hooks.iter())
}

fn lines<'a>(
    servers: impl Iterator<Item = (&'a str, bool)>,
    hooks: impl Iterator<Item = &'a HookEntry>,
) -> Vec<String> {
    let servers = servers.map(|(name, remote)| match remote {
        true => format!("MCP server '{name}' is called from this machine, not from the sandbox"),
        false => format!("MCP server '{name}' runs on this machine, not in the sandbox"),
    });
    let hooks = hooks.map(|hook| {
        // (its arguments may hold what is nobody's business)
        let program = hook.command.first().map_or("", String::as_str);
        let name = hook.id.as_deref().unwrap_or(program);
        let event = json!(hook.event);
        let event = event.as_str().unwrap_or_default();
        format!("hook '{name}' ({event}) runs on this machine, not in the sandbox")
    });
    servers.chain(hooks).collect()
}

/// The choice of a `sandbox` value a client sends.
pub(super) fn asked_mode(value: &Value) -> Option<SandboxMode> {
    value.as_str().and_then(SandboxMode::parse)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::{collect, response, text, ScriptModel};
    use super::super::*;
    use super::*;
    use ish_caps::backend::{ContainerOptions, ContainerPlaces, SeparateSandbox, SeparateSettings};
    use ish_data_plane::events::{ConfinementBackend, FilesConfinement, UiErrorCode};

    fn sandbox(change: impl FnOnce(&mut ContainerOptions)) -> SeparateSandbox {
        let mut options = ContainerOptions {
            engine: Some(ish_caps::backend::EngineKind::Podman),
            ..ContainerOptions::new("img:1")
        };
        change(&mut options);
        let places = ContainerPlaces::new(options, &[]).unwrap();
        let settings = SeparateSettings {
            working_dir: "/workspace".into(),
            default_timeout: None,
            folders: Vec::new(),
        };
        SeparateSandbox::new(Arc::new(places), settings).unwrap()
    }

    fn host(
        store: &Arc<SessionStore>,
        files: SessionFiles,
        model: &Arc<ScriptModel>,
    ) -> SessionHost {
        let (model, own) = (model.clone(), files.clone());
        let mut factory = FnSessionFactory::new(move |_| {
            let config = crate::RunnerConfig {
                files: own.clone(),
                ..Default::default()
            };
            Ok(TurnAgent {
                model: model.clone(),
                tools: Vec::new(),
                config,
                system_prompt: None,
                host: None,
            })
        });
        factory.options = vec![ConfigOption {
            key: "sandbox".into(),
            name: "Sandbox".into(),
            description: String::new(),
            value_type: "enum".into(),
            value: json!("workspace"),
            allowed_values: SandboxMode::ALL.iter().map(|mode| json!(mode)).collect(),
            category: None,
        }];
        factory.files = files;
        SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: Arc::new(factory),
            jobs: Arc::new(NoJobs),
        })
    }

    fn asks(mode: SandboxMode) -> SettingsChange {
        SettingsChange {
            sandbox: Some(mode),
            ..SettingsChange::default()
        }
    }

    fn start(mode: SandboxMode) -> SessionOptions {
        SessionOptions {
            settings: asks(mode),
            ..SessionOptions::default()
        }
    }

    fn store() -> Arc<SessionStore> {
        Arc::new(SessionStore::open_in_memory().unwrap())
    }

    /// The agent's sandbox leaves the option one value, and no session goes on in another place than it asked for.
    #[tokio::test]
    async fn the_sandbox_option_has_the_one_value_of_the_agents_sandbox() {
        let (store, model) = (store(), ScriptModel::new(Vec::new()));
        let folder = tempfile::tempdir().unwrap();
        let apart = SessionFiles::Sandbox(sandbox(|options| {
            options.mounts = vec![ish_caps::backend::Mount {
                source: folder.path().into(),
                target: "/src".into(),
                writable: true,
            }];
        }));
        let there = host(&store, apart, &model);
        for refused in [SandboxMode::Off, SandboxMode::Workspace, SandboxMode::App] {
            let error = there.start_session(start(refused)).await.err().unwrap();
            assert_eq!(error.code, UiErrorCode::InvalidArgument, "{error:?}");
        }
        let session = there.start_session(start(SandboxMode::Container)).await;
        let session = session.unwrap();
        let info = there.info(session.id()).unwrap();
        assert_eq!(info.options.sandbox, SandboxMode::Container);
        assert_eq!(info.sandbox.backend, ConfinementBackend::Podman);
        assert_eq!(info.sandbox.files, FilesConfinement::Delegated);
        assert_eq!(info.sandbox.network, NetworkConfinement::Delegated);
        let real = folder.path().canonicalize().unwrap();
        assert_eq!(info.sandbox.write_roots, [real.to_str().unwrap()]);
        assert!(!info.sandbox.is_open());
        assert_eq!(info.config[0].allowed_values, [json!("container")]);
        assert_eq!(info.config[0].value, json!("container"));
        for refused in ["off", "workspace", "container_network"] {
            let error = session.set_config("sandbox", json!(refused)).unwrap_err();
            assert_eq!(error.code, UiErrorCode::InvalidArgument, "{error:?}");
        }
        session.set_config("sandbox", json!("container")).unwrap();
        let error = session.add_folder("/src/a").await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::Unavailable);
        assert_eq!(error.details["reason"], "container_started");
        assert!(session.remove_folder("/src/a").await.is_err());
        let id = session.id().to_string();
        there.close_session(&id).await.unwrap();

        // It asked for a container: an agent that works on this machine does not take it over.
        let here = host(&store, SessionFiles::Machine, &model);
        let error = here.load_session(&id, None).await.err().unwrap();
        assert_eq!(error.code, UiErrorCode::Conflict, "{error:?}");
        let error = here.start_session(start(SandboxMode::Container)).await;
        assert_eq!(error.err().unwrap().code, UiErrorCode::InvalidArgument);
        let open = here.start_session(start(SandboxMode::Off)).await.unwrap();
        let offered = &here.info(open.id()).unwrap().config[0].allowed_values;
        assert_eq!(
            json!(offered),
            json!(["workspace", "workspace_network", "off"])
        );
        there.load_session(&id, None).await.unwrap();
    }

    /// A client of ACP names a mounted folder as this machine does, a session as its tools do.
    #[test]
    fn a_clients_folder_has_the_name_its_mount_gives_it() {
        let folder = tempfile::tempdir().unwrap();
        let real = folder.path().canonicalize().unwrap();
        std::fs::create_dir(real.join("a")).unwrap();
        let files = SessionFiles::Sandbox(sandbox(|options| {
            options.mounts = vec![ish_caps::backend::Mount {
                source: folder.path().into(),
                target: "/src".into(),
                writable: false,
            }];
        }));
        let own = real.join("a").to_str().unwrap().to_string();
        assert_eq!(files.client_folder(&own).unwrap(), "/src/a");
        let other = tempfile::tempdir().unwrap();
        let error = files.client_folder(other.path().to_str().unwrap());
        assert!(error.unwrap_err().contains("does not have"));
        assert_eq!(files.to_client("/src/a"), own);
        assert_eq!(files.client_folder("/workspace").unwrap(), "/workspace");
        assert_eq!(SessionFiles::Machine.client_folder(&own).unwrap(), own);
        let shown = files.folder(None, "/src");
        assert_eq!(shown.host_path.as_deref(), real.to_str());
    }

    #[test]
    fn several_sandboxes_have_the_network_when_one_has() {
        let both = vec![sandbox(|_| {}), sandbox(|options| options.network = true)];
        let state = SessionFiles::Several(both).confinement(None).unwrap();
        assert_eq!(state.mode, SandboxMode::ContainerNetwork);
        assert_eq!(state.network, NetworkConfinement::Allowed);
        // A folder of this machine is among them: the usual options.
        assert!(SessionFiles::Several(Vec::new())
            .confinement(None)
            .is_none());
    }

    /// A session goes on where its tools worked, or not at all; a refused load changes nothing that is stored.
    #[tokio::test]
    async fn a_session_goes_on_where_its_tools_worked_or_is_refused() {
        let apart = || SessionFiles::Sandbox(sandbox(|_| {}));
        let shared = || SessionFiles::Sandbox(sandbox(|options| options.per_session = false));
        let network = || SessionFiles::Sandbox(sandbox(|options| options.network = true));
        let here = || SessionFiles::Machine;
        for (started, asked, refused, taken) in [
            // The sandbox was never named, and is known all the same.
            (apart(), None, here(), shared()),
            (shared(), None, here(), network()),
            (apart(), Some(SandboxMode::Container), here(), apart()),
            (here(), None, apart(), here()),
            (here(), Some(SandboxMode::Off), shared(), here()),
        ] {
            let store = store();
            let model = ScriptModel::new(vec![response(Some("ok"), Vec::new())]);
            let first = host(&store, started, &model);
            let mut options = SessionOptions::default();
            options.settings.sandbox = asked;
            let session = first.start_session(options).await.unwrap();
            collect(session.prompt(text("one")).await.unwrap()).await;
            let id = session.id().to_string();
            first.shutdown().await;
            let kept = |store: &SessionStore| {
                (
                    serde_json::to_value(store.load_state(&id).unwrap().unwrap()).unwrap(),
                    store.last_sequence(&id).unwrap(),
                )
            };
            let before = kept(&store);
            let other = host(&store, refused.clone(), &model);
            // Naming the option of the agent it is loaded with does not change what the session is.
            for named in [None, refused.fixed_mode()] {
                let mut options = LoadOptions::default();
                options.settings.sandbox = named;
                let error = other.load_session_with(&id, options).await.err().unwrap();
                assert_eq!(error.code, UiErrorCode::Conflict);
                assert_eq!(error.details, json!({"reason": "sandbox"}));
                assert!(error.message.contains("start a new session"), "{error:?}");
                assert_eq!(kept(&store), before);
            }
            let again = host(&store, taken, &model);
            again.load_session(&id, None).await.unwrap();
        }
    }

    /// With and without the network a container is one kind of place. The network is what the agent of the load has, and
    /// what the session says of itself is that too, also when it had asked for the other.
    #[tokio::test]
    async fn a_loaded_session_has_the_network_its_agent_has_now() {
        let with = |network| SessionFiles::Sandbox(sandbox(|options| options.network = network));
        let modes = [SandboxMode::Container, SandboxMode::ContainerNetwork];
        for (before, now) in [(false, true), (true, false)] {
            for asked in [None, Some(modes[usize::from(before)])] {
                let (store, model) = (store(), ScriptModel::new(Vec::new()));
                let first = host(&store, with(before), &model);
                let mut options = SessionOptions::default();
                options.settings.sandbox = asked;
                let session = first.start_session(options).await.unwrap();
                let id = session.id().to_string();
                if let Some(asked) = asked {
                    session.set_config("sandbox", json!(asked)).unwrap();
                }
                first.shutdown().await;
                let other = host(&store, with(now), &model);
                // The one it had is not to be had by asking for it.
                let mut named = LoadOptions::default();
                named.settings.sandbox = Some(modes[usize::from(before)]);
                let refused = other.load_session_with(&id, named).await.err().unwrap();
                assert_eq!(refused.code, UiErrorCode::InvalidArgument);
                other.load_session(&id, None).await.unwrap();
                let info = other.info(&id).unwrap();
                let (mode, network) = match now {
                    true => (modes[1], NetworkConfinement::Allowed),
                    false => (modes[0], NetworkConfinement::Delegated),
                };
                assert_eq!((info.sandbox.mode, info.sandbox.network), (mode, network));
                assert_eq!(info.options.sandbox, mode);
                assert_eq!(info.config[0].value, json!(mode));
                assert_eq!(store.load_state(&id).unwrap().unwrap().apart, Some(mode));
            }
        }
    }

    #[test]
    fn a_container_and_a_sandbox_of_the_application_are_not_each_others() {
        let container = SessionFiles::Sandbox(sandbox(|_| {}));
        let network = Some(SandboxMode::ContainerNetwork);
        assert!(container.check_place(network).is_ok());
        let error = container.check_place(Some(SandboxMode::App)).unwrap_err();
        assert!(error.message.contains("a sandbox of the application"));
    }

    /// The model of a copy hears once that the files are not there.
    #[tokio::test]
    async fn a_copy_is_told_that_the_files_stayed_behind() {
        for (shared, left) in [(false, true), (true, false)] {
            let answers = (0..4).map(|_| response(Some("ok"), Vec::new()));
            let model = ScriptModel::new(answers.collect());
            let files = SessionFiles::Sandbox(sandbox(|options| options.per_session = !shared));
            let store = store();
            let host = host(&store, files, &model);
            let first = host.start_session(SessionOptions::default()).await.unwrap();
            collect(first.prompt(text("one")).await.unwrap()).await;
            let forked = host.fork(first.id(), None).await.unwrap();
            assert_eq!(forked.files == ForkedFiles::SandboxNotCopied, left);
            let copy = host.load_session(&forked.session_id, None).await;
            let copy = copy.unwrap().session;
            for said in ["two", "three"] {
                collect(copy.prompt(text(said)).await.unwrap()).await;
            }
            let copied = |id: &str| {
                let state = store.load_state(id).unwrap().unwrap();
                state.forked_from.unwrap()
            };
            let from = copied(&forked.session_id);
            assert_eq!(
                (from.session_id.as_str(), from.checkpoint_id),
                (first.id(), None)
            );
            // One made at the newest checkpoint names it, and is told again: the history it has holds the first note.
            let list = copy.checkpoints().await.unwrap().checkpoints;
            let at = list.first().unwrap().checkpoint_id.clone();
            let later = host.fork(copy.id(), Some(&at)).await.unwrap();
            assert_eq!(later.files == ForkedFiles::SandboxNotCopied, left);
            let from = copied(&later.session_id);
            assert_eq!(
                (from.session_id.as_str(), from.checkpoint_id),
                (copy.id(), Some(at))
            );
            let later = host.load_session(&later.session_id, None).await;
            let later = later.unwrap().session;
            collect(later.prompt(text("four")).await.unwrap()).await;
            let seen = model.seen.lock();
            let told = |at: usize| {
                seen[at]
                    .history
                    .matches("The files and processes of that")
                    .count()
            };
            let expected = usize::from(left);
            assert_eq!([told(0), told(1), told(2)], [0, expected, expected]);
            assert_eq!(told(3), 2 * expected);
        }
    }
}

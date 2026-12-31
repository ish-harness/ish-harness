//! What the settings files, the user's answers and the folders make of a session: read when it opens, before each
//! turn, and after an operation that changes one of them. A turn keeps what it began with, except that a no about a
//! folder, and every rule an answer adds or takes away, count at once.

use super::rules::{under, Effect, Rule, RuleSource};
use super::store::{SessionState, SessionStore};
use super::trust::FolderStore;
use super::user_hooks::{Hook, HookRunner};
use super::{Session, SessionFactory, SessionFiles};
use crate::session::mcp;
use crate::settings::file::{ByMode, Sandbox};
use crate::settings::resolve::{
    resolve, ClientValues, Confinement, Defaults, Effective, Layers, Server, HOOK_PROGRAMS_WRITABLE,
};
use ish_caps::shell::{process_environment, resolve_shell, shell_environment};
use ish_caps::workspace::{Folder, FolderSet};
use ish_data_plane::events::{
    kind, payload, warning_code, ConfigOption, FolderTrust, Mode, SandboxMode, TrustState, UiError,
    Warning,
};
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The options of a session that a settings file has a value for.
const OF_SETTINGS: [&str; 6] = [
    "model",
    "effort",
    "planner",
    "subagents",
    "skills",
    "sandbox",
];

pub(crate) struct InForce {
    /// `Err`: why no path of the session can be judged. So it is for a session whose files are in a sandbox apart, and
    /// nothing is read, started or looked through under a name that means something else on this machine.
    pub folders: Result<FolderSet, String>,
    /// Where the programs of the settings files start, and the folders none may lie in: [`Self::folders`], but for a
    /// session apart a folder of ish's own and what its commands can change of this machine.
    pub starts: Result<FolderSet, String>,
    /// `None`: the session reads no settings files.
    pub layers: Option<Layers>,
    pub effective: Option<Effective>,
    pub runner: Option<HookRunner>,
    /// The shell and the `PATH` that `bash` runs with.
    pub shell: PathBuf,
    pub path: String,
}

/// ish's own files, which no tool of a session touches.
fn own_files(store: &SessionStore, settings: &std::path::Path) -> Vec<PathBuf> {
    let beside = |end: &str| {
        store.path().map(|path| {
            let mut name = path.as_os_str().to_owned();
            name.push(end);
            PathBuf::from(name)
        })
    };
    let database = ["", "-wal", "-shm", "-journal", ".open"];
    let mut files: Vec<PathBuf> = database.iter().filter_map(|end| beside(end)).collect();
    files.extend([settings.to_path_buf(), hook_copies(settings)]);
    files
}

/// The user's settings file: the factory's, else beside the session store.
fn settings_file(factory: &dyn SessionFactory, store: &SessionStore) -> PathBuf {
    factory.settings_file().unwrap_or_else(|| {
        let store = store.path().map(PathBuf::from);
        let store = store.unwrap_or_else(super::store::default_store_path);
        store.with_file_name("settings.json")
    })
}

fn hook_copies(settings: &std::path::Path) -> PathBuf {
    settings.with_file_name("hook-files")
}

/// Makes the user's settings file and the folder of the hooks' copies where they are missing in one of the writable
/// `folders`: hooks and servers start from them, and the sandbox cannot keep a command from making a file that is not
/// there. One that cannot be made stays a limit the state names.
pub(super) fn make_missing_files(
    factory: &dyn SessionFactory,
    store: &SessionStore,
    folders: &[PathBuf],
) {
    let settings = settings_file(factory, store);
    let copies = hook_copies(&settings);
    let missing = |path: &std::path::Path| {
        let at = ish_caps::confine::settled(path);
        path.symlink_metadata().is_err() && folders.iter().any(|folder| at.starts_with(folder))
    };
    let mut folder = std::fs::DirBuilder::new();
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    }
    if missing(&copies) {
        let _ = folder.recursive(true).create(&copies);
    }
    if missing(&settings) {
        let made = file.open(&settings);
        let _ = made.and_then(|mut file| std::io::Write::write_all(&mut file, b"{}\n"));
    }
}

/// An added folder by the path it is kept under, which is its own: `None` when it is not there, or a link now leads
/// from there to another one, which nobody added.
pub(super) fn added_folder(path: &str) -> Option<Folder> {
    let folder = Folder::open(std::path::Path::new(path)).ok()?;
    (folder.path() == std::path::Path::new(path)).then_some(folder)
}

/// Those of `folders` that are in place.
pub(super) fn present_folders(folders: &[String]) -> Vec<String> {
    let there = folders.iter().filter(|path| added_folder(path).is_some());
    there.cloned().collect()
}

const APART: &str = "the files of this session are in a sandbox, not on this machine";

/// The refusal of a sandbox apart in which commands can change one of `own`, ish's own files: hooks, MCP servers and
/// rules come from them, and act on this machine. Else [`SessionFiles::writable_here`].
pub(super) fn refuse_own_files_inside(
    factory: &dyn SessionFactory,
    store: &SessionStore,
    id: &str,
    state: &SessionState,
) -> Result<Option<Vec<PathBuf>>, UiError> {
    let Some(changeable) = factory.files().writable_here(id, state) else {
        return Ok(None);
    };
    let settings = settings_file(factory, store);
    let mut own = own_files(store, &settings);
    if !state.options.settings_files {
        own.retain(|file| *file != settings && *file != hook_copies(&settings));
    }
    let settled = ish_caps::confine::settled;
    for file in &own {
        // Where a link leads, and the link itself, which could be put to lead elsewhere.
        let named = match (file.parent(), file.file_name()) {
            (Some(folder), Some(name)) => settled(folder).join(name),
            _ => file.clone(),
        };
        let places = [settled(file), named];
        for folder in &changeable {
            let mount = settled(folder);
            let about = |place: &PathBuf| under(place, &mount) || under(&mount, place);
            if places.iter().any(about) {
                return Err(UiError::invalid_argument(format!(
                    "{} is ish's own and lies in {}, which the commands of the sandbox can change: hooks and MCP servers \
                     would start on this machine as a command wrote them. Mount another folder, mount it read-only, or \
                     keep the session store and the settings elsewhere",
                    file.display(),
                    folder.display()
                )));
            }
        }
    }
    Ok(Some(changeable))
}

/// Where the programs of the user's own settings start for the session `id`, whose files are apart. `None`: it works on
/// this machine.
fn starts_apart(
    files: &SessionFiles,
    changeable: Option<Vec<PathBuf>>,
    settings: &std::path::Path,
    writes: bool,
) -> Option<Result<FolderSet, String>> {
    let changeable = changeable?;
    if matches!(files, SessionFiles::Several(sandboxes) if sandboxes.is_empty()) {
        return Some(Err("the agent's sandboxes work in different folders".into()));
    }
    let make = || {
        let mut own = hook_copies(settings);
        if writes {
            ish_data_plane::private_fs::create_private_dir_all(&own)
                .map_err(|error| format!("{}: {error}", own.display()))?;
        } else if let Some(there) = own.ancestors().find(|folder| folder.is_dir()) {
            // Nothing starts from what is only looked at.
            own = there.to_path_buf();
        }
        let mut starts = folder_set(&own, writes)?;
        for folder in changeable.iter().filter(|folder| folder.is_dir()) {
            starts.add(folder)?;
        }
        Ok(starts)
    };
    Some(make())
}

/// A set of folders that begins with `first`: only a session that runs or writes in it registers its folders.
fn folder_set(first: &std::path::Path, runs: bool) -> Result<FolderSet, String> {
    match runs {
        true => FolderSet::new(first),
        false => FolderSet::looked_at(first),
    }
}

/// The folders of a session in `state`, as they are now. `runs`: something is run or written in them, and they are
/// not only told of. `Err`: why no path of it can be judged.
pub(super) fn folders_of(
    factory: &dyn SessionFactory,
    store: &SessionStore,
    state: &SessionState,
    runs: bool,
) -> Result<FolderSet, String> {
    if !matches!(factory.files(), SessionFiles::Machine) {
        return Err(APART.into());
    }
    let root = factory
        .tools_root(state.cwd.as_deref())?
        .or_else(|| std::env::current_dir().ok())
        .ok_or("the session has no folder")?;
    let mut folders = folder_set(&root, runs)?;
    for folder in &state.folders {
        // One that is not there now holds nothing to work on; it counts again once it is back.
        if let Some(folder) = added_folder(folder) {
            let _ = folders.add_opened(folder);
        }
    }
    for file in own_files(store, &settings_file(factory, store)) {
        folders.exclude(&file);
    }
    Ok(folders)
}

/// ish's own files and folders that lie in a folder of a session in `state`.
pub(super) fn own_files_in(
    factory: &dyn SessionFactory,
    store: &SessionStore,
    state: &SessionState,
) -> Vec<String> {
    let folders = folders_of(factory, store, state, false);
    let own = folders.iter().flat_map(FolderSet::excluded);
    own.filter(|path| path.exists())
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

impl InForce {
    /// Reads everything for a session in `state`. `starts_in`: the mode the client chose for a session that starts.
    /// `earlier`: what was read before in this session. `Err`: the user's own file cannot be used.
    pub fn read(
        id: &str,
        factory: &dyn SessionFactory,
        store: &Arc<SessionStore>,
        state: &SessionState,
        starts_in: Option<Mode>,
        earlier: Option<&Self>,
    ) -> Result<Self, UiError> {
        Self::read_as(id, factory, store, state, starts_in, earlier, true)
    }

    /// [`Self::read`] to tell what a stored session would have: nothing is made on the disk, and no folder is
    /// registered for the process.
    pub fn look(
        id: &str,
        factory: &dyn SessionFactory,
        store: &Arc<SessionStore>,
        state: &SessionState,
    ) -> Result<Self, UiError> {
        Self::read_as(id, factory, store, state, None, None, false)
    }

    fn read_as(
        id: &str,
        factory: &dyn SessionFactory,
        store: &Arc<SessionStore>,
        state: &SessionState,
        starts_in: Option<Mode>,
        earlier: Option<&Self>,
        writes: bool,
    ) -> Result<Self, UiError> {
        let settings = settings_file(factory, store);
        let folders = folders_of(factory, store, state, writes);
        let changeable = refuse_own_files_inside(factory, store, id, state)?;
        let apart = starts_apart(&factory.files(), changeable, &settings, writes);
        // Nobody can trust a folder that this session does not read.
        let brings = apart.is_none();
        let starts = apart.unwrap_or_else(|| folders.clone());
        let provider_keys = factory.auth_env_names();
        let mut secrets = factory.secret_env_names();
        secrets.extend(provider_keys.iter().cloned());
        let (mut layers, mut effective) = (None, None);
        let mut confined = false;
        if let (true, Ok(folders)) = (state.options.settings_files, &starts) {
            let trust = FolderStore::new(store.clone(), factory.rules_owner());
            let trust = brings.then_some(&trust);
            let before = earlier.and_then(|earlier| earlier.layers.as_ref());
            let read = match before {
                None => Layers::begin(&settings, folders, trust, &secrets),
                Some(before) => before.read_again(&settings, folders, trust, &secrets),
            };
            let read = read.map_err(UiError::invalid_request)?;
            // Nobody who wants a container gets this machine in its place.
            let elsewhere = super::sandbox::chosen(state).is_some() || factory.given("sandbox");
            if let (true, false, Some(wanted)) = (brings, elsewhere, read.container()) {
                return Err(UiError::invalid_request(format!(
                    "your settings file {} asks for the sandbox '{}', and this agent works on this machine: give the \
                     agent a container, or name another sandbox for the session",
                    settings.display(),
                    wanted.mode.as_str()
                )));
            }
            let defaults = defaults(factory, state);
            // What the program was started with counts before the files too, after what the client chose.
            let started_with = factory.given("sandbox").then_some(defaults.sandbox);
            let client = ClientValues {
                mode: starts_in,
                sandbox: super::sandbox::chosen(state)
                    .map(sandbox_of_mode)
                    .or(started_with),
                mcp_servers: state.mcp_servers.clone(),
                ..ClientValues::default()
            };
            let mut resolved = resolve(&client, &read, defaults, Confinement::Off);
            // Where commands are confined, what they can write is not started from where it lies. The sandbox cannot
            // except single files of a folder.
            // (The mode can change while they run: one confined mode is enough.)
            let off = resolved.sandbox == ByMode::every(Sandbox::Off) && state.unconfined_allowed;
            confined = !brings || (!off && ish_caps::confine::status().files);
            if confined {
                let confinement = Confinement::On {
                    protects_files: brings && ish_caps::confine::keeps_files(),
                };
                resolved = resolve(&client, &read, defaults, confinement);
            }
            effective = Some(resolved);
            layers = Some(read);
        } else if state.options.settings_files {
            let why = starts.as_ref().err().cloned().unwrap_or_default();
            return Err(UiError::invalid_request(format!(
                "the settings files cannot be read: {why}"
            )));
        }
        let named = effective.iter().flat_map(|e| &e.secret_env_names);
        secrets.extend(named.cloned());
        let mut runner = match (&effective, &starts) {
            (Some(effective), Ok(folders)) if !effective.hooks.is_empty() => Some(HookRunner::new(
                id.to_string(),
                folders,
                HookRunner::environment(&provider_keys, &secrets),
                hook_copies(&settings),
            )),
            _ => None,
        };
        if let (true, Some(runner), Ok(folders)) = (confined, &mut runner, &starts) {
            runner.keep_path_outside(folders);
            if !brings {
                runner.name_folders(factory.files().names(id, state));
            }
        }
        let env = shell_environment(&process_environment(), false, &provider_keys, &secrets);
        Ok(Self {
            folders,
            starts,
            layers,
            effective,
            runner,
            shell: resolve_shell(),
            path: super::user_hooks::path_of(&env, cfg!(windows)).to_string(),
        })
    }

    /// Whether commands are compared with the rules, or each is asked about.
    pub fn reads_commands(&self) -> bool {
        self.folders.is_ok() && ish_caps::command_rule::reads_lines_of(&self.shell)
    }

    pub fn trust(&self) -> Vec<FolderTrust> {
        self.layers.iter().flat_map(Layers::folders).collect()
    }

    /// The variables the settings files read credentials from.
    fn secret_env_names(&self) -> Vec<String> {
        let named = self.effective.iter().flat_map(|e| &e.secret_env_names);
        named.cloned().collect()
    }

    /// The folders beside the one the tools work in.
    pub fn more_folders(&self) -> Vec<PathBuf> {
        let folders = self.folders.iter().flat_map(FolderSet::iter).skip(1);
        folders.map(|folder| folder.path().to_path_buf()).collect()
    }

    fn folder(&self, path: &std::path::Path) -> Option<&Folder> {
        let mut folders = self.folders.as_ref().ok()?.iter();
        folders.find(|folder| folder.path() == path)
    }

    /// Whether the user still trusts the folder with what was read of it. Asked at each use: the answer may have been
    /// taken back since, in another session too.
    fn still_trusted(&self, folder: &std::path::Path, store: &FolderStore) -> bool {
        let content = self.layers.as_ref().and_then(|l| l.trusted_content(folder));
        content
            .zip(self.folder(folder))
            .is_some_and(|(content, folder)| {
                store.status(folder, content) == Ok(super::trust::TrustStatus::Trusted)
            })
    }

    /// The rules of the settings files that hold now.
    pub fn file_rules(&self, store: &FolderStore) -> Vec<Rule> {
        let mut trusted: BTreeMap<PathBuf, bool> = BTreeMap::new();
        let rules = self.effective.iter().flat_map(|e| &e.rules);
        rules
            .filter(|rule| match &rule.source {
                RuleSource::Project(folder) if rule.effect == Effect::Allow => *trusted
                    .entry(folder.clone())
                    .or_insert_with(|| self.still_trusted(folder, store)),
                _ => true,
            })
            .cloned()
            .collect()
    }

    /// The hooks that may run now.
    pub fn hooks(&self, store: &FolderStore) -> Vec<Hook> {
        let hooks = self.effective.iter().flat_map(|e| &e.hooks);
        hooks
            .filter(|hook| match hook.origin() {
                crate::settings::file::Origin::User => true,
                crate::settings::file::Origin::Project(folder) => self.still_trusted(folder, store),
            })
            .cloned()
            .collect()
    }

    /// Puts what the settings say into the session's options, unless the client set them; a model or an effort it puts
    /// there comes with an effort the model takes. The keys that changed.
    pub fn configure(
        &self,
        state: &mut SessionState,
        options: &[ConfigOption],
        factory: &dyn SessionFactory,
    ) -> Vec<String> {
        let before = state.config.clone();
        let mut keys = Vec::new();
        for (key, option, wanted) in self.of_files(state, options, factory) {
            let wanted = wanted.filter(|value| takes(factory, &key, &option, value));
            let wanted = wanted.unwrap_or_else(|| option.value.clone());
            state.config.insert(key.clone(), wanted);
            keys.push(key);
        }
        let of_files = state.config.get("effort").cloned();
        // What was chosen before, for a model that stays, is left as it is.
        let new = |key: &str| before.get(key) != state.config.get(key);
        if new("model") || new("effort") {
            let context = super::info::context(None, state, None);
            super::fit_effort(factory, &context, state, self.effort(factory));
        }
        let fitted = state.config.get("effort") != of_files.as_ref();
        if fitted && !keys.iter().any(|key| key == "effort") {
            keys.push("effort".into());
        }
        keys.retain(|key| before.get(key) != state.config.get(key));
        // An effort that went with its model is said with it.
        if fitted && keys.iter().any(|key| key == "model") {
            keys.retain(|key| key != "effort");
        }
        keys
    }

    /// The effort of the settings files, where nothing counts before them.
    pub(super) fn effort(&self, factory: &dyn SessionFactory) -> Option<&str> {
        let effective = self.effective.as_ref().filter(|_| !factory.given("effort"));
        effective.and_then(|effective| effective.effort.as_deref())
    }

    /// Each option the settings files may set in this session, as it is offered, with the value they have for it.
    fn of_files(
        &self,
        state: &SessionState,
        options: &[ConfigOption],
        factory: &dyn SessionFactory,
    ) -> Vec<(String, ConfigOption, Option<Value>)> {
        let Some(effective) = &self.effective else {
            return Vec::new();
        };
        let mut options = options.to_vec();
        // (a list the program was started with counts before that of the files)
        if !factory.given("models") {
            self.offer_models(&mut options, factory);
        }
        let mut found = Vec::new();
        for option in options {
            let key = option.key.clone();
            // A sandbox apart is the agent's own: no settings file changes it.
            let fixed = key == "sandbox" && !matches!(factory.files(), SessionFiles::Machine);
            let chosen = state.config_set.contains(&key) || factory.given(&key) || fixed;
            if !OF_SETTINGS.contains(&key.as_str()) || chosen {
                continue;
            }
            let wanted = match key.as_str() {
                "model" => effective.model.as_ref().map(|model| json!(model)),
                "effort" => effective.effort.as_ref().map(|effort| json!(effort)),
                "planner" => Some(json!(effective.planner)),
                "subagents" => Some(json!(effective.subagents)),
                "sandbox" => self
                    .sandbox_mode(state.unconfined_allowed, super::mode_of(state))
                    .map(|mode| json!(mode)),
                _ => Some(json!(effective.skills)),
            };
            found.push((key, option, wanted));
        }
        found
    }

    /// The sandbox that holds in `mode` by the settings files and what counts before them, where the files could be read.
    pub(crate) fn sandbox_mode(&self, unconfined_allowed: bool, mode: Mode) -> Option<SandboxMode> {
        Some(match self.effective.as_ref()?.sandbox.of(mode) {
            Sandbox::Off if unconfined_allowed => SandboxMode::Off,
            Sandbox::WorkspaceNetwork => SandboxMode::WorkspaceNetwork,
            _ => SandboxMode::Workspace,
        })
    }

    /// The list of models of the settings files, as the values of the option `model`; and their `model` among the
    /// values of that list, or of the factory's own where it is open ([`SessionFactory::takes_file_model`]). A list
    /// the application fixed stays as it is, and the value of the file is refused.
    pub fn offer_models(&self, options: &mut [ConfigOption], factory: &dyn SessionFactory) {
        let Some(effective) = &self.effective else {
            return;
        };
        let Some(option) = options.iter_mut().find(|option| option.key == "model") else {
            return;
        };
        if let Some(models) = &effective.models {
            // (a model the session could not be set to is not offered; `tell_refused` says which)
            let models = models.iter().map(|model| json!(model));
            let mut values: Vec<Value> = models
                .filter(|model| super::model_reads(factory, "model", model))
                .collect();
            if !values.contains(&option.value) && option.value.as_str() != Some("") {
                values.insert(0, option.value.clone());
            }
            option.value_type = "enum".into();
            option.allowed_values = values;
        }
        let open = effective.models.is_some() || factory.takes_file_model();
        let model = effective.model.as_ref().map(|model| json!(model));
        if let Some(model) = model.filter(|model| super::model_reads(factory, "model", model)) {
            if open && option.value_type == "enum" && !option.allowed_values.contains(&model) {
                option.allowed_values.push(model);
            }
        }
    }
}

fn sandbox_of_mode(mode: SandboxMode) -> Sandbox {
    match mode {
        SandboxMode::Off => Sandbox::Off,
        SandboxMode::WorkspaceNetwork => Sandbox::WorkspaceNetwork,
        SandboxMode::Workspace => Sandbox::Workspace,
        // No value of a file holds for these: the agent says where its commands run.
        SandboxMode::Container | SandboxMode::ContainerNetwork | SandboxMode::App => {
            Sandbox::Workspace
        }
    }
}

/// Whether a session takes the value a settings file has for the option `key`: what is not taken is not used, and
/// the client is told.
fn takes(factory: &dyn SessionFactory, key: &str, option: &ConfigOption, value: &Value) -> bool {
    option.validate(value).is_ok() && super::model_reads(factory, key, value)
}

/// What holds where no file says anything: the values of the definition.
fn defaults(factory: &dyn SessionFactory, state: &SessionState) -> Defaults {
    let options = factory.config_options(&super::info::context(None, state, None));
    let on = |key: &str| {
        let option = options.iter().find(|option| option.key == key);
        option.is_some_and(|option| option.value == json!(true))
    };
    Defaults {
        mode: factory.default_mode(),
        sandbox: sandbox_of_mode(
            factory
                .command_places(&super::info::context(None, state, None))
                .sandbox,
        ),
        planner: on("planner"),
        subagents: on("subagents"),
        skills: on("skills"),
    }
}

/// What the client was told last.
#[derive(Default)]
struct Told {
    /// Each folder's trust.
    trust: BTreeMap<String, FolderTrust>,
    /// Programs are not started.
    not_started: bool,
    /// What is wrong with the projects' files.
    problems: BTreeSet<String>,
    /// The values of the files that no option takes.
    refused: BTreeSet<String>,
}

/// The part of a session that [`InForce`] and what follows from it are kept in.
#[derive(Default)]
pub(crate) struct Kept {
    latest: Mutex<Option<Arc<InForce>>>,
    /// What the running turn began with; between turns that of the last one.
    turn: Mutex<Option<Arc<InForce>>>,
    /// The id of the running turn.
    pub(super) turn_id: Mutex<Option<String>>,
    /// Held while the files are read, so that each reading starts from the one before.
    reading: Mutex<()>,
    told: Mutex<Told>,
    /// The hooks that ran at the start of this open.
    pub(super) began: Mutex<HashSet<String>>,
    /// The MCP servers of the settings files that were started, or could not be.
    pub(super) servers: tokio::sync::Mutex<(Option<PathBuf>, Vec<Server>)>,
    reach: Arc<RwLock<ish_caps::session_reach::Reach>>,
    #[cfg(test)]
    pub(super) joined: Mutex<Vec<String>>,
    /// The sandbox was told of a change since the running turn took its settings.
    pub(super) changed: AtomicBool,
    /// The settings could not be read at the start of the turn: none of its hooks runs.
    pub(super) unread: AtomicBool,
}

/// One turn of a session, told apart from the next.
pub(super) struct TurnMark(Option<String>);

impl Session {
    /// What was read when the session was started.
    pub(super) fn begin_with(&self, read: InForce) {
        self.learn_secrets(&read);
        *self.settings.latest.lock() = Some(Arc::new(read));
    }

    fn learn_secrets(&self, read: &InForce) {
        let values = read.secret_env_names().into_iter();
        self.redactor
            .learn(values.filter_map(|name| std::env::var(name).ok()));
        self.hide_new_secrets();
    }

    /// Reads the settings, the folders and the answers about them anew, and says what is new about them.
    pub(crate) fn read_settings(&self) -> Result<Arc<InForce>, UiError> {
        let _reading = self.settings.reading.lock();
        let earlier = self.settings.latest.lock().clone();
        let state = self.state.lock().clone();
        let factory = self.factory();
        let read = InForce::read(
            &self.id,
            &*factory,
            &self.host.store,
            &state,
            None,
            earlier.as_deref(),
        )?;
        self.learn_secrets(&read);
        let read = Arc::new(read);
        let sandbox = |read: &InForce| read.effective.as_ref().map(|e| e.sandbox);
        let confinement = earlier.is_some_and(|earlier| sandbox(&earlier) != sandbox(&read));
        *self.settings.latest.lock() = Some(read.clone());
        let options = factory.config_options(&self.context_of(&state));
        let changes = self.follow(&read, &options, state)?;
        let skills = changes.iter().any(|key| key == super::features::SKILLS);
        drop(_reading);
        if skills {
            self.announce_commands();
        }
        if confinement {
            self.sandbox_changed();
        }
        self.tell_trust();
        Ok(read)
    }

    /// Makes the option `sandbox` the value the settings files have for the session's mode.
    pub(super) fn sandbox_follows_mode(&self) {
        let _reading = self.settings.reading.lock();
        let Some(read) = self.settings_read() else {
            return;
        };
        let state = self.state.lock().clone();
        let factory = self.factory();
        let mut options = factory.config_options(&self.context_of(&state));
        options.retain(|option| option.key == "sandbox");
        // (a log that takes nothing any more ends the session)
        let _ = self.follow(&read, &options, state);
    }

    /// Puts what `read` says for `options` into the session `state` is of, and says what that changed.
    fn follow(
        &self,
        read: &InForce,
        options: &[ConfigOption],
        mut state: SessionState,
    ) -> Result<Vec<String>, UiError> {
        let factory = self.factory();
        let changes = read.configure(&mut state, options, &*factory);
        if !changes.is_empty() {
            self.commit::<_, UiError>(|state, events| {
                for key in read.configure(state, options, &*factory) {
                    let all = self.config_of(state);
                    let value = state.config.get(&key).cloned();
                    events.push((
                        kind::CONFIG_CHANGED.to_string(),
                        json!({"key": key, "value": value, "options": all}),
                    ));
                }
                Ok(())
            })?;
        }
        Ok(changes)
    }

    /// Says each value of the settings files that an option of the session does not take, once.
    pub(super) fn tell_refused(&self) {
        let Some(read) = self.settings.latest.lock().clone() else {
            return;
        };
        let state = self.state.lock().clone();
        let factory = self.factory();
        let context = self.context_of(&state);
        let options = factory.config_options(&context);
        let mut now: BTreeSet<String> = read
            .of_files(&state, &options, &*factory)
            .into_iter()
            .filter_map(|(key, option, wanted)| {
                let wanted = wanted.filter(|value| {
                    !takes(&*factory, &key, &option, value)
                        || key == "effort"
                            && !super::takes_effort(&*factory, &context, &state, value)
                })?;
                Some(format!("`{key}` {wanted}"))
            })
            .collect();
        // and the models of a list that the option leaves out
        let listed = read
            .effective
            .as_ref()
            .and_then(|effective| effective.models.as_ref())
            .filter(|_| !factory.given("models"))
            .filter(|_| options.iter().any(|option| option.key == "model"));
        let listed = listed.into_iter().flatten().map(|model| json!(model));
        let left_out = listed.filter(|model| !super::model_reads(&*factory, "model", model));
        now.extend(left_out.map(|model| format!("`models` {model}")));
        // a fixed model has no option, so a file's `model` for it is not walked above
        let unused = read
            .effective
            .as_ref()
            .and_then(|effective| effective.model.as_ref())
            .filter(|_| factory.fixed_model().is_some() && !factory.given("model"));
        now.extend(unused.map(|model| format!("`model` {}", json!(model))));
        let mut told = self.settings.told.lock();
        let news: Vec<String> = now.difference(&told.refused).cloned().collect();
        told.refused = now;
        drop(told);
        for refused in news {
            let warning = Warning::new(
                warning_code::SETTINGS_FILE_INVALID,
                format!("The session does not take a value of a settings file, so it is not used: {refused}"),
            );
            self.emit(kind::WARNING, payload(&warning));
        }
    }

    /// Says what the client has not been told: a folder whose settings wait for an answer, or whose trust is another
    /// one now, that programs are not started, and what is wrong with a project's file.
    pub(super) fn tell_trust(&self) {
        self.tell_refused();
        let Some(read) = self.settings.latest.lock().clone() else {
            return;
        };
        let mut told = self.settings.told.lock();
        let mut news = Vec::new();
        let now = read
            .trust()
            .into_iter()
            .map(|view| (view.path.clone(), view));
        let now: BTreeMap<String, FolderTrust> = now.collect();
        for view in now.values() {
            let new = match told.trust.get(&view.path) {
                Some(before) => before != view,
                None => view.state == TrustState::Untrusted,
            };
            if new {
                news.push((kind::TRUST_CHANGED, payload(view)));
            }
        }
        told.trust = now;
        let limits = read.effective.as_ref().map(|e| e.limits.as_slice());
        let limited = limits.is_some_and(|limits| limits.contains(&HOOK_PROGRAMS_WRITABLE));
        if limited && !told.not_started {
            let warning = Warning::new(
                warning_code::PROGRAMS_NOT_STARTED,
                "Hooks and MCP servers that a file in the workspace belongs to are not started: a command could \
                 change the file, and the sandbox does not protect it here.",
            );
            news.push((kind::WARNING, payload(&warning)));
        }
        told.not_started = limited;
        let problems = read.effective.as_ref().map(|e| e.problems.as_slice());
        let problems: BTreeSet<String> = problems.unwrap_or_default().iter().cloned().collect();
        for problem in problems.difference(&told.problems) {
            let warning = Warning::new(
                warning_code::SETTINGS_FILE_INVALID,
                format!(
                    "A project's settings file is not used, and changes are asked about: {problem}"
                ),
            );
            news.push((kind::WARNING, payload(&warning)));
        }
        told.problems = problems;
        drop(told);
        for (kind, payload) in news {
            self.emit(kind, payload);
        }
    }

    /// Stores an answer about a folder with the event that says so: `view` is the folder's trust from then on.
    pub(super) fn commit_trust(
        &self,
        write: &super::store::FolderWrite,
        view: FolderTrust,
    ) -> Result<(), UiError> {
        let mut told = self.settings.told.lock();
        let event = (kind::TRUST_CHANGED.to_string(), payload(&view));
        if !self.commit_folder(write, vec![event])? {
            return Err(UiError::conflict(
                "the answer about the folder was not stored; give it again",
            ));
        }
        told.trust.insert(view.path.clone(), view);
        Ok(())
    }

    /// The settings a turn that starts now goes by.
    pub(super) fn settings_of_turn(&self) -> Result<Arc<InForce>, UiError> {
        let read = self.read_settings();
        self.settings.unread.store(read.is_err(), Ordering::SeqCst);
        let read = read?;
        *self.settings.turn.lock() = Some(read.clone());
        let own = read.folders.iter().flat_map(FolderSet::excluded);
        *self.settings.reach.write() = ish_caps::session_reach::Reach {
            folders: read.more_folders(),
            secret_env: read.secret_env_names(),
            own_files: own.map(std::path::Path::to_path_buf).collect(),
        };
        Ok(read)
    }

    /// The running turn.
    pub(super) fn turn_mark(&self) -> TurnMark {
        TurnMark(self.settings.turn_id.lock().clone())
    }

    /// Whether that turn still runs.
    pub(super) fn runs_turn(&self, mark: &TurnMark) -> bool {
        // no turn id: the last turn is over and the next has not begun
        let running = self.settings.turn_id.lock().clone();
        self.turn_running() && running.is_some() && running == mark.0
    }

    /// What the calls of the running turn go by; without one, what was read last.
    pub(crate) fn in_force(&self) -> Result<Arc<InForce>, UiError> {
        let known = self.settings.turn.lock().clone();
        match known.or_else(|| self.settings.latest.lock().clone()) {
            Some(known) => Ok(known),
            None => self.read_settings(),
        }
    }

    /// What was read last; read now if nothing was.
    pub(super) fn latest_settings(&self) -> Result<Arc<InForce>, UiError> {
        self.settings_read()
            .map_or_else(|| self.read_settings(), Ok)
    }

    /// A folder of ish's own that no command writes in, for what starts on this machine for a session apart.
    pub(super) fn folder_apart(&self) -> Option<String> {
        let own = hook_copies(&self.settings_path());
        // (without it the start fails: there is no other place)
        let _ = ish_data_plane::private_fs::create_private_dir_all(&own);
        Some(own.to_string_lossy().into_owned())
    }

    pub(super) fn settings_path(&self) -> PathBuf {
        settings_file(&*self.factory(), &self.host.store)
    }

    pub(super) fn own_files_in(&self, state: &SessionState) -> Vec<String> {
        own_files_in(&*self.factory(), &self.host.store, state)
    }

    /// What was read last, if anything was.
    pub(crate) fn settings_read(&self) -> Option<Arc<InForce>> {
        self.settings.latest.lock().clone()
    }

    pub(crate) fn folder_store(&self) -> FolderStore {
        FolderStore::new(self.host.store.clone(), self.factory().rules_owner())
    }

    /// The files that hooks and MCP servers are started from: those of the running turn and those read last.
    pub(crate) fn settings_programs(&self) -> Vec<PathBuf> {
        let turn = self.settings.turn.lock().clone();
        let read = [turn, self.settings_read()];
        let effective = read.iter().flatten().filter_map(|r| r.effective.as_ref());
        let mut programs: Vec<PathBuf> = effective.flat_map(|e| e.programs.clone()).collect();
        programs.sort();
        programs.dedup();
        programs
    }

    /// `future` with the session's folders and secret variables known to the tools that run in it.
    pub(super) async fn reaching<F: std::future::Future>(&self, future: F) -> F::Output {
        // (Boxed: a turn is several layers of calls, and its future is large.)
        ish_caps::session_reach::within(self.settings.reach.clone(), Box::pin(future)).await
    }

    /// The turn is over: what was read last counts again. A receiver that was told of a change while the turn ran may
    /// have read what the turn still went by, so it is told once more.
    pub(super) fn settings_turn_over(&self) {
        *self.settings.turn_id.lock() = None;
        if self.settings.changed.load(Ordering::SeqCst) {
            self.sandbox_changed();
            self.settings.changed.store(false, Ordering::SeqCst);
        }
    }

    /// The sandbox that the settings files of the running turn want; `None`: they are not read.
    pub(crate) fn sandbox_of_settings(&self, unconfined_allowed: bool) -> Option<SandboxMode> {
        self.sandbox_of_settings_in(unconfined_allowed, self.mode())
    }

    /// [`Self::sandbox_of_settings`] for a session in `mode`.
    pub(super) fn sandbox_of_settings_in(
        &self,
        unconfined_allowed: bool,
        mode: Mode,
    ) -> Option<SandboxMode> {
        if let Some(fixed) = self.factory().files().fixed_mode() {
            return Some(fixed);
        }
        // A running turn keeps what it began with; between turns what was read last counts.
        let running = self.settings.turn_id.lock().is_some();
        let turn = self.settings.turn.lock().clone().filter(|_| running);
        let read = turn.or_else(|| self.settings_read())?;
        read.sandbox_mode(unconfined_allowed, mode)
    }

    /// Starts the MCP servers of the settings files that are not running yet, and stops those the files, or the
    /// user's trust, no longer give. One that failed is tried again once it is another one.
    pub(super) async fn sync_file_servers(&self) {
        let mut known = self.settings.servers.lock().await;
        let Ok(read) = self.in_force() else {
            return;
        };
        let store = self.folder_store();
        let servers = read.effective.iter().flat_map(|e| &e.mcp_servers);
        let wanted: Vec<Server> = servers
            .filter(|server| match server.origin() {
                super::rules::ServerOrigin::User => true,
                super::rules::ServerOrigin::Project(folder) => read.still_trusted(&folder, &store),
                _ => false,
            })
            .cloned()
            .collect();
        // A server starts in the working folder, or in its project's: in another one all start anew.
        let cwd = read
            .starts
            .as_ref()
            .ok()
            .map(|f| f.cwd().path().to_path_buf());
        if known.0 != cwd {
            *known = (cwd, Vec::new());
        }
        let mut stopped = Vec::new();
        {
            let mut running = self.mcp.lock().await;
            let (keep, end) = std::mem::take(&mut *running)
                .into_iter()
                .partition(|connection| match &connection.file {
                    Some(server) => wanted.contains(server) && known.1.contains(server),
                    None => true,
                });
            *running = keep;
            stopped.extend::<Vec<mcp::McpConnection>>(end);
        }
        mcp::stop_all(stopped).await;
        let new: Vec<Server> = wanted
            .iter()
            .filter(|s| !known.1.contains(s))
            .cloned()
            .collect();
        // A server is known once it has been tried. One whose start is given up, by the token or
        // with this future, is not: the next look starts it.
        known.1 = wanted;
        if let (false, Ok(folders)) = (new.is_empty(), &read.starts) {
            known.1.retain(|server| !new.contains(server));
            let env = |name: &str| std::env::var(name).ok();
            let starts = new.iter().cloned().map(|server| {
                let start = server.start(&env, folders);
                (server, start)
            });
            if self.start_file_servers(starts.collect()).await {
                known.1.extend(new);
            }
        }
    }

    /// Starts servers of the settings files, all at once; each that does not start is an error event.
    /// `false`: they were given up, and what had started is stopped.
    async fn start_file_servers(
        &self,
        servers: Vec<(Server, Result<mcp::ServerStart, String>)>,
    ) -> bool {
        for (_, start) in &servers {
            let specs = start.iter().map(|start| &start.spec);
            self.redactor.learn(specs.flat_map(mcp::secrets));
        }
        self.hide_new_secrets();
        let names: Vec<String> = servers.iter().map(|(s, _)| s.name().to_string()).collect();
        let mut starting = Starting(Some(tokio::spawn(futures::future::join_all(
            servers.into_iter().map(|(server, start)| async move {
                // What a server says of its tools is believed where the user chose the server.
                let chosen = server.origin() == super::rules::ServerOrigin::User;
                let mut started = mcp::start_server(&start?, chosen, None).await?;
                started.file = Some(server);
                Ok::<_, String>(started)
            }),
        ))));
        let give_up = self.starts.lock().clone();
        let Some(task) = starting.0.as_mut() else {
            return false;
        };
        let outcomes = tokio::select! {
            outcomes = task => outcomes.unwrap_or_else(|error| {
                names.iter().map(|_| Err(error.to_string())).collect()
            }),
            () = give_up.cancelled() => return false,
        };
        starting.0 = None;
        let mut started = Vec::new();
        for (name, outcome) in names.iter().zip(outcomes) {
            started.extend(self.told_of_start(name, outcome));
        }
        let mut connections = self.mcp.lock().await;
        if self.is_closed() {
            drop(connections);
            mcp::stop_all(started).await;
        } else {
            connections.extend(started);
        }
        true
    }
}

type Outcomes = Vec<Result<mcp::McpConnection, String>>;

/// The starts of settings-file servers. Given up while they run, the servers that still come up
/// are stopped.
struct Starting(Option<tokio::task::JoinHandle<Outcomes>>);

impl Drop for Starting {
    fn drop(&mut self) {
        let Some(starting) = self.0.take() else {
            return;
        };
        tokio::spawn(async move {
            if let Ok(outcomes) = starting.await {
                mcp::stop_all(outcomes.into_iter().filter_map(Result::ok).collect()).await;
            }
        });
    }
}

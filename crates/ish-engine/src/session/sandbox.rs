//! What confines a session's commands: the state `session.info` gives, the `sandbox_state` event, and what the commands
//! themselves read as they start ([`ish_caps::confine::SessionSandbox`]), all from one place.

use super::{
    ConfigOption, SandboxMode, Session, SessionContext, SessionFactory, SessionState, SessionStore,
};
use ish_caps::coding_tools::{mutating_call, MutatingCall};
use ish_caps::confine::{self, ConfinementSettings, ConfinementStatus, SessionSandbox};
use ish_caps::jobs::JobOwner;
use ish_caps::workspace::FolderSet;
use ish_data_plane::events::{
    kind, CallConfinement, ConfinementBackend, FilesConfinement, NetworkConfinement, SandboxReason,
    SandboxState,
};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

/// Where an agent's commands work, as far as its [`SessionFactory`] knows.
#[derive(Clone, Debug)]
pub struct CommandPlaces {
    /// The folders they work in beside the session's own. None may be on `PATH`: hooks and MCP servers are looked for
    /// there, and only the session's own folders are left out of the search.
    pub folders: Vec<PathBuf>,
    /// Folders and files of ish's own beside the usual ones, closed to commands.
    pub own: Vec<PathBuf>,
    /// What holds for a session that chose no sandbox.
    pub sandbox: SandboxMode,
}

impl Default for CommandPlaces {
    fn default() -> Self {
        CommandPlaces {
            folders: Vec::new(),
            own: Vec::new(),
            sandbox: SandboxMode::Workspace,
        }
    }
}

/// The `sandbox` option of a session, which is `current` until its client sets it.
pub fn sandbox_option(current: SandboxMode) -> ConfigOption {
    ConfigOption {
        key: "sandbox".into(),
        name: "Sandbox".into(),
        description:
            "workspace: commands write only in the workspace folders and have no network; \
                      workspace_network: the same with the network; off: they are not confined."
                .into(),
        value_type: "enum".into(),
        value: json!(current),
        allowed_values: SandboxMode::ALL.iter().map(|mode| json!(mode)).collect(),
        category: None,
    }
}

/// The sandbox of an open session.
pub(super) struct Sandbox {
    /// What its commands read.
    commands: Arc<SessionSandbox>,
    /// Where each folder lay when the session first had it. A later look could find a link that a command put there.
    settled: Mutex<BTreeMap<PathBuf, PathBuf>>,
    /// The working folder and added folders of the running turn, which its file tools keep to its end.
    turn_places: Mutex<Option<(Option<String>, Vec<String>)>>,
    /// What the log says last. Held while a change is made known, so changes are logged in their order.
    announced: Mutex<Option<SandboxState>>,
    /// The running turn's tools that are ish's `bash`, by name, with the confinement that is their sandbox's own.
    bash: Mutex<HashMap<String, Option<CallConfinement>>>,
}

/// What the session is to be confined as, and where.
struct Wanted {
    /// The commands run in sandboxes apart: these say what confines them, and nothing here does.
    apart: Option<SandboxState>,
    mode: SandboxMode,
    folders: Vec<PathBuf>,
    own: Vec<PathBuf>,
    /// Files of the session's own, which no command reaches.
    own_files: Vec<PathBuf>,
    /// Files that hooks and MCP servers are started from, which commands do not change where the system can keep them.
    protect: Vec<PathBuf>,
}

/// Whether a command may ask to run outside: the session allows it, and somebody is there to answer.
fn may_ask(state: &SessionState) -> bool {
    state.unconfined_allowed && state.options.interactive
}

/// The sandbox the client chose for a session: the option it set, else what it was started or loaded with.
pub(super) fn chosen(state: &SessionState) -> Option<SandboxMode> {
    let set = state
        .config_set
        .contains("sandbox")
        .then(|| state.config.get("sandbox")?.as_str())
        .flatten();
    set.and_then(SandboxMode::parse).or(state.sandbox)
}

fn wanted(
    factory: &dyn SessionFactory,
    store: &SessionStore,
    context: &SessionContext,
    state: &SessionState,
    of_settings: Option<SandboxMode>,
    settled: &mut BTreeMap<PathBuf, PathBuf>,
) -> Wanted {
    if let Some(apart) = factory.files().confinement(context.session_id.as_deref()) {
        return Wanted {
            mode: apart.mode,
            apart: Some(apart),
            folders: Vec::new(),
            own: Vec::new(),
            own_files: Vec::new(),
            protect: Vec::new(),
        };
    }
    let places = factory.command_places(context);
    let added = super::in_force::present_folders(&state.folders);
    let named = state.cwd.iter().chain(&added).map(PathBuf::from);
    let named: Vec<PathBuf> = named.chain(places.folders).collect();
    // One that was taken away and is given again is looked up again.
    settled.retain(|folder, _| named.contains(folder));
    let mut folders = Vec::new();
    for folder in named {
        let at = settled
            .entry(folder)
            .or_insert_with_key(|folder| confine::settled(folder));
        if !folders.contains(at) {
            folders.push(at.clone());
        }
    }
    // ish's own files in those folders, which no command reaches either
    let in_folders = super::in_force::folders_of(factory, store, state);
    let own_files = in_folders
        .iter()
        .flat_map(FolderSet::excluded)
        .map(PathBuf::from)
        .collect();
    Wanted {
        apart: None,
        mode: chosen(state).or(of_settings).unwrap_or(places.sandbox),
        folders,
        own: places.own,
        own_files,
        protect: Vec::new(),
    }
}

impl Wanted {
    /// What holds for it on this machine.
    fn state(&self) -> SandboxState {
        if let Some(apart) = &self.apart {
            return apart.clone();
        }
        if self.mode == SandboxMode::Off {
            // (The reason is left out where nothing was asked for.)
            return SandboxState::without_backend(self.mode, SandboxReason::NoBackend);
        }
        let settings = ConfinementSettings {
            folders: self.folders.clone(),
            own_files: self.own_files.clone(),
            protect: self.protect.clone(),
            ..ConfinementSettings::default()
        };
        let (roots, status) = confine::describe(&settings, &self.own);
        in_force(self.mode, roots, &status)
    }
}

fn in_force(mode: SandboxMode, roots: Vec<PathBuf>, status: &ConfinementStatus) -> SandboxState {
    let backend = match status.backend {
        Some("landlock") => ConfinementBackend::Landlock,
        Some("seatbelt") => ConfinementBackend::Seatbelt,
        _ => ConfinementBackend::None,
    };
    if !status.files || backend == ConfinementBackend::None {
        let reason = status.reason_word.unwrap_or(SandboxReason::ProbeFailed);
        return SandboxState::without_backend(mode, reason);
    }
    let mut limits: Vec<_> = status.limits.iter().map(|limit| (*limit).into()).collect();
    limits.sort();
    limits.dedup();
    let (network, reason) = match (mode, status.network) {
        (SandboxMode::WorkspaceNetwork, _) => (NetworkConfinement::Allowed, None),
        (_, true) => (NetworkConfinement::Enforced, None),
        (_, false) => (
            NetworkConfinement::NotEnforced,
            Some(SandboxReason::NetworkFilterMissing),
        ),
    };
    SandboxState {
        mode,
        files: FilesConfinement::Enforced,
        network,
        backend,
        write_roots: roots
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect(),
        limits,
        reason,
    }
}

/// The sandbox of a session that is not open: how its commands would be confined if it were opened now.
pub(super) fn of_stored(
    factory: &dyn SessionFactory,
    store: &SessionStore,
    context: &SessionContext,
    state: &SessionState,
    of_settings: Option<SandboxMode>,
) -> SandboxState {
    let settled = &mut BTreeMap::new();
    wanted(factory, store, context, state, of_settings, settled).state()
}

/// The last `sandbox_state` in the log of session `id`.
fn last_announced(store: &SessionStore, id: &str) -> Option<SandboxState> {
    let sequence = store.last_sequence_of(id, kind::SANDBOX_STATE).ok()??;
    let events = store.events_after(id, sequence.checked_sub(1)?, 1).ok()?;
    serde_json::from_value(events.into_iter().next()?.payload).ok()
}

impl Sandbox {
    /// For a session that opens, before anything runs in it.
    pub(super) fn open(
        store: &SessionStore,
        factory: &dyn SessionFactory,
        id: &str,
        state: &SessionState,
    ) -> Self {
        let mut settled = BTreeMap::new();
        let context = super::info::context(Some(id), state, None);
        // (the settings files are read once the session is there; until then nothing runs in it)
        let wanted = wanted(factory, store, &context, state, None, &mut settled);
        let commands = SessionSandbox::new(wanted.mode, wanted.folders, may_ask(state));
        Sandbox {
            commands: Arc::new(commands),
            settled: Mutex::new(settled),
            announced: Mutex::new(last_announced(store, id)),
            turn_places: Mutex::default(),
            bash: Mutex::default(),
        }
    }
}

impl Session {
    /// The owner of what this session's work starts.
    pub(super) fn job_owner(&self, call: Vec<String>) -> JobOwner {
        JobOwner {
            id: self.id.clone(),
            sandbox: Some(self.sandbox.commands.clone()),
            call,
        }
    }

    fn wanted_sandbox(&self, state: &SessionState) -> Wanted {
        // (a running turn keeps the value it began with; a new one holds from its end)
        let of_settings = self.sandbox_of_settings(state.unconfined_allowed);
        // A command of a running turn writes where its file tools do.
        let mut state = state.clone();
        let running = self.settings.turn_id.lock().is_some();
        let kept = self.sandbox.turn_places.lock().clone();
        if let Some((cwd, folders)) = kept.filter(|_| running) {
            state.cwd = cwd;
            state.folders = folders;
        }
        let state = &state;
        let mut settled = self.sandbox.settled.lock();
        let mut wanted = wanted(
            &*self.factory(),
            &self.host.store,
            &self.context_of(state),
            state,
            of_settings,
            &mut settled,
        );
        wanted.protect = self.settings_programs();
        wanted
    }

    /// What confines the session's commands, as its log says.
    pub(super) fn sandbox_state(&self) -> SandboxState {
        let announced = self.sandbox.announced.lock().clone();
        announced.unwrap_or_else(|| {
            let state = self.state.lock().clone();
            self.wanted_sandbox(&state).state()
        })
    }

    /// Makes the sandbox what the session's state says now: for its next command, and in the log when that is a change.
    /// Called after each change of the mode, the folders, the working folder, the settings or `interactive`, with none of
    /// the session's locks held.
    pub(crate) fn sandbox_changed(&self) {
        // told once more at the end of a running turn, which held on to what it began with
        self.settings
            .changed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        #[cfg(test)]
        self.settings.joined.lock().push("sandbox changed".into());
        self.sandbox_follows_mode();
        self.sandbox_look();
    }

    /// [`Self::sandbox_changed`] where nothing is known to have changed: as a turn starts.
    pub(super) fn sandbox_look(&self) {
        let mut announced = self.sandbox.announced.lock();
        let state = self.state.lock().clone();
        let wanted = self.wanted_sandbox(&state);
        if wanted.mode != SandboxMode::Off && confine::status().files {
            let factory = self.factory();
            super::in_force::make_missing_files(&*factory, &self.host.store, &wanted.folders);
        }
        let commands = &self.sandbox.commands;
        commands.set(
            wanted.mode,
            wanted.folders.clone(),
            wanted.protect.clone(),
            may_ask(&state),
        );
        let now = wanted.state();
        if announced.as_ref() == Some(&now) {
            return;
        }
        let logged = self.commit(|_, events| {
            events.push((kind::SANDBOX_STATE.into(), json!(now)));
            Ok::<_, super::UiError>(())
        });
        // One that is not in the log is said again at the next change; the log's own failure ends the session.
        if logged.is_ok() {
            *announced = Some(now);
        }
    }

    /// A restore hides the events from `from` up to `end`: where the last `sandbox_state` is one of them, what holds
    /// now is said again.
    pub(super) fn say_sandbox_again_if_hidden(&self, from: u64, end: u64) {
        let last = self
            .host
            .store
            .last_sequence_of(self.id(), kind::SANDBOX_STATE);
        if last
            .ok()
            .flatten()
            .is_some_and(|at| (from..end).contains(&at))
        {
            self.say_sandbox_again();
        }
    }

    /// Logs the state again, also where it is what the log says last.
    pub(crate) fn say_sandbox_again(&self) {
        *self.sandbox.announced.lock() = None;
        self.sandbox_look();
    }

    /// The turn that starts now works in `cwd` and the added `folders` until it ends.
    pub(super) fn sandbox_turn_starts(&self, cwd: Option<String>, folders: Vec<String>) {
        *self.sandbox.turn_places.lock() = Some((cwd, folders));
    }

    /// The folder the running turn works in, else the session's.
    pub(super) fn turn_cwd(&self) -> Option<String> {
        let kept = self.sandbox.turn_places.lock().clone();
        kept.map_or_else(|| self.cwd(), |(cwd, _)| cwd)
    }

    /// The turn that starts now has `tools`.
    pub(super) fn turn_has_tools(&self, tools: &[Arc<dyn ToolBackend>]) {
        let bash = tools.iter().filter(|tool| {
            tool.own_tool() && tool.host_function().is_none() && is_bash(tool.name())
        });
        *self.sandbox.bash.lock() = bash
            .map(|tool| (tool.name().to_ascii_lowercase(), tool.own_confinement()))
            .collect();
    }

    /// What confines the session's own call `id`, which holds until it ends: only ish's `bash` runs commands ish
    /// confines. One that asks to run outside runs outside, or not at all; `None` also where it cannot be let out.
    pub(super) fn call_confinement(
        &self,
        id: &str,
        tool: &str,
        arguments: &Value,
    ) -> Option<CallConfinement> {
        let bash = self.sandbox.bash.lock();
        let own = *bash.get(&tool.to_ascii_lowercase())?;
        let asks_out = !matches!(
            arguments.get("unconfined"),
            None | Some(Value::Null | Value::Bool(false))
        );
        if own.is_some() && asks_out {
            return None;
        }
        let commands = &self.sandbox.commands;
        // Nothing of the session's reaches a sandbox apart, which says itself what holds in it.
        if let Some(own) = own.filter(|own| own.files == FilesConfinement::Delegated) {
            return Some(own);
        }
        let session = commands.call_starts(vec![id.to_owned()], asks_out)?;
        Some(own.map_or(session, |own| CallConfinement {
            // the network is refused when either refuses it
            network: match session.network {
                NetworkConfinement::Enforced => session.network,
                _ => own.network,
            },
            ..own
        }))
    }

    /// The session's own call `id` ended.
    pub(super) fn call_confinement_ends(&self, id: &str) {
        self.sandbox.commands.call_ended(&[id.to_owned()]);
    }

    /// Lets the command of the `bash` call `call_id` with `arguments` run once outside the sandbox: called by the gate
    /// of that call, on its task, when a person or a rule that names it allowed what it asked for (`unconfined`).
    /// Without this it does not run.
    pub(crate) fn let_command_out(&self, call_id: &str, arguments: &Value) {
        #[cfg(test)]
        self.settings.joined.lock().push(format!("out {call_id}"));
        if let Ok(MutatingCall::Bash { command, .. }) = mutating_call("bash", arguments) {
            let call = match ish_caps::jobs::current_job_owner() {
                Some(owner) => owner.call_named(call_id),
                None => vec![call_id.to_owned()],
            };
            self.sandbox.commands.let_out(call, &command);
        }
    }

    /// The turn is over: what was let out and has not run does not run outside later.
    pub(super) fn sandbox_turn_ended(&self) {
        *self.sandbox.turn_places.lock() = None;
        self.sandbox.commands.turn_ended();
        // a command of a background agent between the turns goes by what holds now
        self.sandbox_look();
    }
}

#[cfg(test)]
impl Session {
    /// Whether the command of a `bash` call with `arguments` would still run outside.
    pub(super) fn sandbox_lets_out(&self, call_id: &str, arguments: &Value) -> bool {
        let command = arguments["command"].as_str().unwrap_or_default();
        self.sandbox
            .commands
            .lets_out(&[call_id.to_owned()], command)
    }
}

fn is_bash(name: &str) -> bool {
    name.eq_ignore_ascii_case("bash")
}

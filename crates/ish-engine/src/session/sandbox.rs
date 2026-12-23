//! What confines a session's commands: the state `session.info` gives, the `sandbox_state` event, and what the commands
//! themselves read as they start ([`ish_caps::confine::SessionSandbox`]), all from one place.

use super::{
    ConfigOption, SandboxMode, Session, SessionContext, SessionFactory, SessionState, SessionStore,
};
use ish_caps::coding_tools::{mutating_call, MutatingCall};
use ish_caps::confine::{self, ConfinementSettings, ConfinementStatus, SessionSandbox};
use ish_caps::jobs::JobOwner;
use ish_data_plane::events::{
    kind, CallConfinement, FilesConfinement, NetworkConfinement, SandboxBackend, SandboxReason,
    SandboxState,
};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Where an agent's commands work, as far as its [`SessionFactory`] knows.
#[derive(Clone, Debug)]
pub struct CommandPlaces {
    /// The folders they work in beside the session's own.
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
    /// What the log says last. Held while a change is made known, so changes are logged in their order.
    announced: Mutex<Option<SandboxState>>,
    /// The names of the running turn's tools that are ish's `bash`.
    bash: Mutex<HashSet<String>>,
}

/// What the session is to be confined as, and where.
struct Wanted {
    mode: SandboxMode,
    folders: Vec<PathBuf>,
    own: Vec<PathBuf>,
}

/// The sandbox a session asks for: the option its client set, else what it was started or loaded with, else `default`.
fn mode_of(state: &SessionState, default: SandboxMode) -> SandboxMode {
    let set = state
        .config_set
        .contains("sandbox")
        .then(|| state.config.get("sandbox")?.as_str())
        .flatten();
    set.and_then(SandboxMode::parse)
        .or(state.sandbox)
        .unwrap_or(default)
}

fn wanted(
    factory: &dyn SessionFactory,
    context: &SessionContext,
    state: &SessionState,
    settled: &mut BTreeMap<PathBuf, PathBuf>,
) -> Wanted {
    let places = factory.command_places(context);
    let named = state.cwd.iter().chain(&state.folders).map(PathBuf::from);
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
    Wanted {
        mode: mode_of(state, places.sandbox),
        folders,
        own: places.own,
    }
}

impl Wanted {
    /// What holds for it on this machine.
    fn state(&self) -> SandboxState {
        if self.mode == SandboxMode::Off {
            // (The reason is left out where nothing was asked for.)
            return SandboxState::without_backend(self.mode, SandboxReason::NoBackend);
        }
        let settings = ConfinementSettings {
            folders: self.folders.clone(),
            ..ConfinementSettings::default()
        };
        let (roots, status) = confine::describe(&settings, &self.own);
        in_force(self.mode, roots, &status)
    }
}

fn in_force(mode: SandboxMode, roots: Vec<PathBuf>, status: &ConfinementStatus) -> SandboxState {
    let backend = match status.backend {
        Some("landlock") => SandboxBackend::Landlock,
        Some("seatbelt") => SandboxBackend::Seatbelt,
        _ => SandboxBackend::None,
    };
    if !status.files || backend == SandboxBackend::None {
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
    context: &SessionContext,
    state: &SessionState,
) -> SandboxState {
    wanted(factory, context, state, &mut BTreeMap::new()).state()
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
        let wanted = wanted(factory, &context, state, &mut settled);
        let commands = SessionSandbox::new(wanted.mode, wanted.folders, state.unconfined_allowed);
        Sandbox {
            commands: Arc::new(commands),
            settled: Mutex::new(settled),
            announced: Mutex::new(last_announced(store, id)),
            bash: Mutex::default(),
        }
    }
}

impl Session {
    /// The owner of what this session's work starts.
    pub(super) fn job_owner(&self) -> JobOwner {
        JobOwner {
            id: self.id.clone(),
            sandbox: Some(self.sandbox.commands.clone()),
        }
    }

    fn wanted_sandbox(&self, state: &SessionState) -> Wanted {
        let mut settled = self.sandbox.settled.lock();
        wanted(
            &*self.factory(),
            &self.context_of(state),
            state,
            &mut settled,
        )
    }

    /// What confines the commands of the session whose state is `state`.
    pub(super) fn sandbox_state(&self, state: &SessionState) -> SandboxState {
        self.wanted_sandbox(state).state()
    }

    /// Makes the sandbox what the session's state says now: for its next command, and in the log when that is a change.
    /// Called after each change of the folders, the working folder or the sandbox, with none of the session's locks
    /// held.
    pub(crate) fn sandbox_changed(&self) {
        let mut announced = self.sandbox.announced.lock();
        let state = self.state.lock().clone();
        let wanted = self.wanted_sandbox(&state);
        let commands = &self.sandbox.commands;
        commands.set(
            wanted.mode,
            wanted.folders.clone(),
            state.unconfined_allowed,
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

    /// The turn that starts now has `tools`.
    pub(super) fn turn_has_tools(&self, tools: &[Arc<dyn ToolBackend>]) {
        let bash = tools.iter().filter(|tool| {
            tool.own_tool() && tool.host_function().is_none() && is_bash(tool.name())
        });
        *self.sandbox.bash.lock() = bash.map(|tool| tool.name().to_ascii_lowercase()).collect();
    }

    /// What confines a call of the session's own: only ish's `bash` runs commands ish confines. One that asks to run
    /// outside runs outside, or not at all.
    pub(super) fn call_confinement(
        &self,
        tool: &str,
        arguments: &Value,
    ) -> Option<CallConfinement> {
        if !self
            .sandbox
            .bash
            .lock()
            .contains(&tool.to_ascii_lowercase())
        {
            return None;
        }
        let asks_out = !matches!(
            arguments.get("unconfined"),
            None | Some(Value::Null | Value::Bool(false))
        );
        let state = self.sandbox.announced.lock();
        let state = state.as_ref().filter(|_| !asks_out);
        Some(state.map_or(CallConfinement::OFF, |state| CallConfinement {
            files: state.files,
            network: state.network,
        }))
    }

    /// Lets the command of a `bash` call with `arguments` run once outside the sandbox: called when a call that asked
    /// for it (`unconfined`) was allowed by a person or by a rule that names it. Without this it does not run.
    #[cfg_attr(not(test), allow(dead_code))] // the permission flow calls it
    pub(crate) fn let_command_out(&self, arguments: &Value) {
        if let Ok(MutatingCall::Bash { command, .. }) = mutating_call("bash", arguments) {
            self.sandbox.commands.let_out(&command);
        }
    }

    /// The turn is over: what was let out and has not run does not run outside later.
    pub(super) fn end_let_out(&self) {
        self.sandbox.commands.end_let_out();
    }
}

#[cfg(test)]
impl Session {
    /// Whether the command of a `bash` call with `arguments` would still run outside.
    pub(super) fn sandbox_lets_out(&self, arguments: &Value) -> bool {
        let command = arguments["command"].as_str().unwrap_or_default();
        self.sandbox.commands.lets_out(command)
    }
}

fn is_bash(name: &str) -> bool {
    name.eq_ignore_ascii_case("bash")
}

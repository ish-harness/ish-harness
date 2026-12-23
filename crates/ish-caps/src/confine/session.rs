//! How a session's commands are confined, as each of them finds it when it starts.

use super::{status, ConfinementSettings, SandboxMode};
use crate::os_sandbox::SandboxNetworkPolicy;
use ish_data_plane::events::{CallConfinement, FilesConfinement, NetworkConfinement};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// What a session says of its commands' confinement, shared by everything that starts a command for it, wherever it
/// runs ([`crate::jobs::JobOwner`]): the turn, its subagents, and what they leave behind. A change holds for the next call.
#[derive(Debug)]
pub struct SessionSandbox {
    now: Mutex<Now>,
    /// What confines the calls a client was told of, by [`crate::jobs::JobOwner::call`]: a change after that does not
    /// reach them, so what was told stays true.
    told: Mutex<HashMap<Vec<String>, Option<Arc<ConfinementSettings>>>>,
}

#[derive(Debug)]
struct Now {
    /// `None`: nothing confines them, because that was chosen or because nothing here can.
    confinement: Option<Arc<ConfinementSettings>>,
    /// A command may ask to run outside it.
    may_ask: bool,
    /// What it comes to on this machine.
    says: CallConfinement,
    /// The commands a person or a rule let out, each for the one call that asked.
    let_out: HashMap<Vec<String>, String>,
}

impl Now {
    fn of(mode: SandboxMode, folders: Vec<PathBuf>, protect: Vec<PathBuf>, may_ask: bool) -> Self {
        let network = match mode {
            SandboxMode::Off => None,
            SandboxMode::Workspace => Some(SandboxNetworkPolicy::Deny),
            SandboxMode::WorkspaceNetwork => Some(SandboxNetworkPolicy::Allow),
            // Commands of these run in no place this confines. One that did would be held to the strictest.
            SandboxMode::Container | SandboxMode::ContainerNetwork | SandboxMode::App => {
                Some(SandboxNetworkPolicy::Deny)
            }
        };
        let confined = network.filter(|_| status().files);
        let says = match confined {
            None => CallConfinement::without_backend(mode),
            Some(_) if mode.is_apart() => CallConfinement::without_backend(mode),
            Some(network) => enforced(network),
        };
        Now {
            confinement: confined.map(|network| {
                Arc::new(ConfinementSettings {
                    folders,
                    protect,
                    network,
                    setting: "the session's sandbox".into(),
                    ..ConfinementSettings::default()
                })
            }),
            may_ask: may_ask && !mode.is_apart(),
            says,
            let_out: HashMap::new(),
        }
    }

    fn may_ask_now(&self) -> bool {
        self.may_ask && self.confinement.is_some()
    }
}

/// What holds for a command confined with `network` where files are enforced.
pub(crate) fn enforced(network: SandboxNetworkPolicy) -> CallConfinement {
    CallConfinement {
        files: FilesConfinement::Enforced,
        network: match network {
            SandboxNetworkPolicy::Allow => NetworkConfinement::Allowed,
            SandboxNetworkPolicy::Deny if status().network => NetworkConfinement::Enforced,
            SandboxNetworkPolicy::Deny => NetworkConfinement::NotEnforced,
        },
    }
}

impl SessionSandbox {
    /// See [`Self::set`].
    pub fn new(mode: SandboxMode, folders: Vec<PathBuf>, may_ask: bool) -> Self {
        SessionSandbox {
            now: Mutex::new(Now::of(mode, folders, Vec::new(), may_ask)),
            told: Mutex::default(),
        }
    }

    /// From now on: confined as `mode` says, writing in `folders` (as [`super::settled`] gives them) beside the
    /// workspace. Where this machine can confine nothing, the commands run without, which the session's state says.
    pub fn set(
        &self,
        mode: SandboxMode,
        folders: Vec<PathBuf>,
        protect: Vec<PathBuf>,
        may_ask: bool,
    ) {
        let mut next = Now::of(mode, folders, protect, may_ask);
        let mut now = self.now.lock();
        // What was allowed to run outside stays allowed while the limits are the ones it was asked under.
        if next.may_ask && next.confinement == now.confinement {
            next.let_out = std::mem::take(&mut now.let_out);
        }
        *now = next;
    }

    /// What confines `call` from now until [`Self::call_ended`], whatever is set meanwhile. `None`: it asks to run
    /// outside (`asks_out`) where no command may, so it does not run.
    pub fn call_starts(&self, call: Vec<String>, asks_out: bool) -> Option<CallConfinement> {
        let now = self.now.lock();
        if asks_out {
            return now.may_ask_now().then_some(CallConfinement::OFF);
        }
        self.told.lock().insert(call, now.confinement.clone());
        Some(now.says)
    }

    /// The call is over: what it was let out for and did not run does not run outside later, for it or for a call
    /// that comes to carry its id.
    pub fn call_ended(&self, call: &[String]) {
        self.told.lock().remove(call);
        self.now.lock().let_out.remove(call);
    }

    /// Lets `command` of `call` run once outside the sandbox: called when the permission flow allowed a call that
    /// asked for it.
    pub fn let_out(&self, call: Vec<String>, command: &str) {
        self.now.lock().let_out.insert(call, command.to_owned());
    }

    /// The turn is over: takes back what was let out and has not run, and what was told of its calls.
    pub fn turn_ended(&self) {
        self.now.lock().let_out.clear();
        self.told.lock().clear();
    }

    /// Whether `command` of `call` is let out and has not run.
    pub fn lets_out(&self, call: &[String], command: &str) -> bool {
        let now = self.now.lock();
        now.let_out.get(call).is_some_and(|out| out == command)
    }

    /// Whether `command` of `call` was let out, which holds for this one run.
    pub(crate) fn take_let_out(&self, call: &[String], command: &str) -> bool {
        self.now.lock().let_out.remove(call).as_deref() == Some(command)
    }

    /// Whether a command may ask to run outside: only where one is confined and the session allows it.
    pub(crate) fn may_ask(&self) -> bool {
        self.now.lock().may_ask_now()
    }

    /// The confinement of the next command, one of `call`. A folder that is gone is left out; one that something else took the place
    /// of stays, and the command is refused.
    pub(crate) fn confinement(&self, call: &[String]) -> Option<Arc<ConfinementSettings>> {
        let told = self.told.lock().get(call).cloned();
        let confinement = told.unwrap_or_else(|| self.now.lock().confinement.clone())?;
        let gone = |folder: &PathBuf| {
            std::fs::symlink_metadata(folder)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        if !confinement.folders.iter().any(gone) {
            return Some(confinement);
        }
        let mut settings = (*confinement).clone();
        settings.folders.retain(|folder| !gone(folder));
        Some(Arc::new(settings))
    }
}

//! How a session's commands are confined, as each of them finds it when it starts.

use super::{status, ConfinementSettings, SandboxMode};
use crate::os_sandbox::SandboxNetworkPolicy;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;

/// What a session says of its commands' confinement, shared by everything that starts a command for it, wherever it
/// runs ([`crate::jobs::JobOwner`]): the turn, its subagents, and what they leave behind. A change holds for the next command.
#[derive(Debug)]
pub struct SessionSandbox(Mutex<Now>);

#[derive(Debug)]
struct Now {
    /// `None`: nothing confines them, because that was chosen or because nothing here can.
    confinement: Option<Arc<ConfinementSettings>>,
    /// A command may ask to run outside it.
    may_ask: bool,
    /// The commands a person or a rule let out, each for one run.
    let_out: Vec<String>,
}

impl Now {
    fn of(mode: SandboxMode, folders: Vec<PathBuf>, may_ask: bool) -> Self {
        let network = match mode {
            SandboxMode::Off => None,
            SandboxMode::Workspace => Some(SandboxNetworkPolicy::Deny),
            SandboxMode::WorkspaceNetwork => Some(SandboxNetworkPolicy::Allow),
        };
        let confined = network.filter(|_| status().files);
        Now {
            confinement: confined.map(|network| {
                Arc::new(ConfinementSettings {
                    folders,
                    network,
                    setting: "the session's sandbox".into(),
                    ..ConfinementSettings::default()
                })
            }),
            may_ask,
            let_out: Vec::new(),
        }
    }
}

impl SessionSandbox {
    /// See [`Self::set`].
    pub fn new(mode: SandboxMode, folders: Vec<PathBuf>, may_ask: bool) -> Self {
        SessionSandbox(Mutex::new(Now::of(mode, folders, may_ask)))
    }

    /// From now on: confined as `mode` says, writing in `folders` (as [`super::settled`] gives them) beside the
    /// workspace. Where this machine can confine nothing, the commands run without, which the session's state says.
    pub fn set(&self, mode: SandboxMode, folders: Vec<PathBuf>, may_ask: bool) {
        *self.0.lock() = Now::of(mode, folders, may_ask);
    }

    /// Lets `command` run once outside the sandbox: called when the permission flow allowed a call that asked for it.
    pub fn let_out(&self, command: &str) {
        self.0.lock().let_out.push(command.to_owned());
    }

    /// Takes back what was let out and has not run.
    pub fn end_let_out(&self) {
        self.0.lock().let_out.clear();
    }

    /// Whether `command` is let out and has not run.
    pub fn lets_out(&self, command: &str) -> bool {
        self.0
            .lock()
            .let_out
            .iter()
            .any(|allowed| allowed == command)
    }

    /// Whether `command` was let out, which holds for this one run.
    pub(crate) fn take_let_out(&self, command: &str) -> bool {
        let let_out = &mut self.0.lock().let_out;
        let at = let_out.iter().position(|allowed| allowed == command);
        at.map(|at| let_out.swap_remove(at)).is_some()
    }

    /// Whether a command may ask to run outside: only where one is confined and the session allows it.
    pub(crate) fn may_ask(&self) -> bool {
        let now = self.0.lock();
        now.may_ask && now.confinement.is_some()
    }

    /// The confinement of the next command. A folder that is gone is left out; one that something else took the place
    /// of stays, and the command is refused.
    pub(crate) fn confinement(&self) -> Option<Arc<ConfinementSettings>> {
        let confinement = self.0.lock().confinement.clone()?;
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

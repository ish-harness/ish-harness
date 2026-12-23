//! What the slash commands (`ish_engine::session::commands`) need of a coding session's folder.

use crate::cli::Interrupts;
use ish_context::{ContextStore, SkillCatalog};
use ish_engine::session::commands::{NoWorkspace, SkillInfo, Undone, WorkspaceCommands};
use serde_json::Value;

/// A session's folder: what a turn's agent starts with there.
pub(crate) struct FolderCommands {
    pub(crate) context: ContextStore,
    pub(crate) skills: SkillCatalog,
    /// The terminal's, which holds the checkpoint `/undo` goes back to; no other client has one.
    pub(crate) interrupts: Option<Interrupts>,
}

impl WorkspaceCommands for FolderCommands {
    fn skills(&self) -> Vec<SkillInfo> {
        let skills = self.skills.list().into_iter();
        skills
            .map(|(name, description)| SkillInfo { name, description })
            .collect()
    }

    fn context(&self) -> Vec<(String, Value)> {
        let entries = self.context.list().into_iter();
        entries.map(|entry| (entry.key, entry.value)).collect()
    }

    fn undo(&self) -> Undone {
        let Some(interrupts) = &self.interrupts else {
            return NoWorkspace.undo();
        };
        // A Ctrl-C does not stop it half-way.
        interrupts.set_busy(true);
        let (text, undone) = interrupts.undo();
        interrupts.set_busy(false);
        Undone { text, undone }
    }
}

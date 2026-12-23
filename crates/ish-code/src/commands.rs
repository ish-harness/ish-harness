//! What the slash commands (`ish_engine::session::commands`) need of a coding session's folder.

use ish_context::{ContextStore, SkillCatalog};
use ish_engine::session::commands::{SkillInfo, WorkspaceCommands};
use serde_json::Value;

/// A session's folder: what a turn's agent starts with there.
pub(crate) struct FolderCommands {
    pub(crate) context: ContextStore,
    pub(crate) skills: SkillCatalog,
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
}

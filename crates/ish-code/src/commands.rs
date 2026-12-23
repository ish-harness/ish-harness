//! The coding agent's side of the slash commands (`ish_engine::session::commands`): what they need
//! of its workspace, and the conversation of the terminal session.

use crate::agent::CodingAgent;
use crate::cli::Interrupts;
use ish_caps::jobs::JobState;
use ish_context::{ContextStore, SkillCatalog};
use ish_data_plane::types::{AgentResult, ChatMessage};
use ish_engine::session::commands::{CommandHost, SkillInfo, Status, Undone, WorkspaceCommands};
use ish_engine::{CompactReport, CompactRequest, PlanState};
use serde_json::Value;

fn skills_of(catalog: &SkillCatalog) -> Vec<SkillInfo> {
    let skills = catalog.list().into_iter();
    skills
        .map(|(name, description)| SkillInfo { name, description })
        .collect()
}

fn entries_of(context: &ContextStore) -> Vec<(String, Value)> {
    let entries = context.list().into_iter();
    entries.map(|entry| (entry.key, entry.value)).collect()
}

/// What a stored session's commands need of its folder.
pub(crate) struct FolderCommands {
    pub(crate) context: ContextStore,
    pub(crate) skills: SkillCatalog,
}

impl WorkspaceCommands for FolderCommands {
    fn skills(&self) -> Vec<SkillInfo> {
        skills_of(&self.skills)
    }

    fn context(&self) -> Vec<(String, Value)> {
        entries_of(&self.context)
    }
}

/// A coding agent's context store, skills and plan, and the checkpoint of its latest turn.
pub(crate) struct AgentCommands {
    context: ContextStore,
    skills: SkillCatalog,
    plan: Option<PlanState>,
    interrupts: Interrupts,
}

impl AgentCommands {
    /// `interrupts` holds the checkpoint `/undo` goes back to.
    pub(crate) fn new(agent: &CodingAgent, interrupts: &Interrupts) -> Self {
        Self {
            context: agent.context.clone(),
            skills: agent.skills.clone(),
            plan: agent.plan.clone(),
            interrupts: interrupts.clone(),
        }
    }
}

impl WorkspaceCommands for AgentCommands {
    fn skills(&self) -> Vec<SkillInfo> {
        skills_of(&self.skills)
    }

    fn context(&self) -> Vec<(String, Value)> {
        entries_of(&self.context)
    }

    fn plan(&self) -> Option<String> {
        self.plan.as_ref().map(PlanState::to_markdown)
    }

    fn undo(&self) -> Undone {
        // A Ctrl-C does not stop it half-way.
        self.interrupts.set_busy(true);
        let (text, undone) = self.interrupts.undo();
        self.interrupts.set_busy(false);
        Undone { text, undone }
    }
}

/// The terminal session's conversation, which lives in its process only.
pub(crate) struct Conversation<'a> {
    agent: &'a CodingAgent,
    workspace: AgentCommands,
    model: String,
    mode: String,
    interrupts: Interrupts,
    pub(crate) history: Vec<ChatMessage>,
    /// The history before the latest turn, for `/undo`.
    previous: Option<Vec<ChatMessage>>,
    /// What the provider counted for `history`, when it is as the latest turn left it.
    reported_tokens: Option<u64>,
}

impl<'a> Conversation<'a> {
    pub(crate) fn new(
        agent: &'a CodingAgent,
        model: &str,
        mode: &str,
        interrupts: &Interrupts,
    ) -> Self {
        Self {
            agent,
            workspace: AgentCommands::new(agent, interrupts),
            model: model.into(),
            mode: mode.into(),
            interrupts: interrupts.clone(),
            history: Vec::new(),
            previous: None,
            reported_tokens: None,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.history.clear();
        self.reported_tokens = None;
    }

    /// A turn ended with `result`.
    pub(crate) fn turn_done(&mut self, result: AgentResult) {
        let messages = result.history.len();
        let next = crate::cli::without_unanswered_calls(result.history);
        self.reported_tokens = result
            .model_usages
            .last()
            .filter(|_| next.len() == messages)
            .map(|usage| usage.prompt_tokens + usage.completion_tokens)
            .filter(|tokens| *tokens > 0);
        self.previous = Some(std::mem::replace(&mut self.history, next));
    }

    /// A turn failed: the conversation stays as it was before it.
    pub(crate) fn turn_failed(&mut self) {
        self.previous = Some(self.history.clone());
    }
}

#[async_trait::async_trait]
impl CommandHost for Conversation<'_> {
    fn workspace(&self) -> &dyn WorkspaceCommands {
        &self.workspace
    }

    fn status(&self) -> Status {
        Status {
            workspace: Some(self.agent.workspace.display().to_string()),
            mode: self.mode.clone(),
            model: Some(self.model.clone()),
            messages: self.history.iter().filter(|m| m.role != "system").count(),
            running_jobs: self
                .agent
                .jobs
                .jobs_now()
                .iter()
                .filter(|job| job.state != JobState::Exited)
                .count(),
        }
    }

    fn undo(&mut self) -> Undone {
        let undone = self.workspace.undo();
        if undone.undone {
            if let Some(previous) = self.previous.take() {
                self.history = previous;
                self.reported_tokens = None;
            }
        }
        undone
    }

    /// Ctrl-C cancels it, as it does a turn.
    async fn compact(&mut self, instructions: Option<String>) -> Result<CompactReport, String> {
        let request = CompactRequest {
            system_prompt: Some(self.agent.system_prompt().to_string()),
            history: self.history.clone(),
            instructions,
            reported_tokens: self.reported_tokens,
        };
        let cancel = self.interrupts.begin_turn();
        let outcome = self
            .agent
            .runner()
            .compact_on_request(request, &mut |_| {}, Some(&cancel))
            .await;
        self.interrupts.end_turn();
        let report = outcome.map_err(|error| {
            if error.is_cancelled() {
                "it was cancelled".to_string()
            } else {
                error.to_string()
            }
        })?;
        if report.compacted {
            self.history = report.history.clone();
            self.reported_tokens = None;
        }
        Ok(report)
    }
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;

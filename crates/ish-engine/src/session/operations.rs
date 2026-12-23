//! The session operations as every adapter (ACP, HTTP, the SDKs) calls them: one method each, on
//! [`Session`] or, where no session has to be open, on [`SessionHost`].

use super::permissions::trust_refusal;
use super::{Session, SessionHost};
use ish_data_plane::events::{
    ChangesRequest, CheckpointFilesCleared, CheckpointPreview, CheckpointRestored, Checkpoints,
    Compacted, EnqueueRequest, Enqueued, FolderTrust, FoldersView, Forked, HistoryPage,
    HistoryRequest, JobOutput, JobOutputRequest, PlanAnswer, PlanOutcome, PreviewRequest,
    QuestionAnswer, QuestionOutcome, QueueResumed, QueueView, QueuedChange, QueuedMessage,
    RestoreRequest, Rule, SearchPage, SearchRequest, SessionChanges, SetTrust, UiError,
};
use std::sync::Arc;

/// The operations below that have no body yet. An adapter that lists what it serves leaves them out.
const NOT_BUILT: &[&str] = &[
    "session.enqueue",
    "session.queue",
    "session.update_queued",
    "session.remove_queued",
    "session.resume_queue",
    "session.answer_question",
    "session.answer_plan",
    "session.checkpoints",
    "session.preview_checkpoint",
    "session.restore_checkpoint",
    "session.clear_checkpoint_files",
    "session.changes",
    "session.compact",
    "session.job_output",
    "session.set_title",
    "session.history",
    "session.search",
];

/// `name` is an operation of a session that works.
pub(crate) fn built(name: &str) -> bool {
    !NOT_BUILT.contains(&name)
}

impl Session {
    // ----- messages while a turn runs -----

    pub async fn enqueue(self: &Arc<Self>, _request: EnqueueRequest) -> Result<Enqueued, UiError> {
        Err(UiError::not_built("session.enqueue"))
    }

    pub fn queue(&self) -> Result<QueueView, UiError> {
        Err(UiError::not_built("session.queue"))
    }

    pub async fn update_queued(
        self: &Arc<Self>,
        _message_id: &str,
        _change: QueuedChange,
    ) -> Result<QueuedMessage, UiError> {
        Err(UiError::not_built("session.update_queued"))
    }

    pub fn remove_queued(self: &Arc<Self>, _message_id: &str) -> Result<(), UiError> {
        Err(UiError::not_built("session.remove_queued"))
    }

    pub fn resume_queue(self: &Arc<Self>) -> Result<QueueResumed, UiError> {
        Err(UiError::not_built("session.resume_queue"))
    }

    // ----- questions and plans -----

    pub fn answer_question(
        &self,
        _request_id: &str,
        _answer: QuestionAnswer,
    ) -> Result<QuestionOutcome, UiError> {
        Err(UiError::not_built("session.answer_question"))
    }

    pub fn answer_plan(
        self: &Arc<Self>,
        _request_id: &str,
        _answer: PlanAnswer,
    ) -> Result<PlanOutcome, UiError> {
        Err(UiError::not_built("session.answer_plan"))
    }

    // ----- rules, trust, folders -----

    /// The rules in the order they are checked.
    pub fn rules(&self) -> Result<Vec<Rule>, UiError> {
        self.listed_rules()
    }

    pub fn remove_rule(&self, rule_id: &str) -> Result<(), UiError> {
        self.remove_rule_from(rule_id, true)
    }

    /// [`Self::remove_rule`] of a caller that may answer for a project only when `may_trust`: a rule kept for a project
    /// holds in all its sessions.
    pub(crate) fn remove_rule_from(&self, rule_id: &str, may_trust: bool) -> Result<(), UiError> {
        self.refuse_closed()?;
        self.drop_rule(rule_id, may_trust)
    }

    pub async fn trust(&self) -> Result<Vec<FolderTrust>, UiError> {
        self.folder_trust()
    }

    pub async fn set_trust(self: &Arc<Self>, trust: SetTrust) -> Result<FolderTrust, UiError> {
        self.set_trust_from(trust, true).await
    }

    /// [`Self::set_trust`] of a caller that may trust folders only when `client_may`: what a trusted folder's settings
    /// name is started.
    pub(crate) async fn set_trust_from(
        self: &Arc<Self>,
        trust: SetTrust,
        client_may: bool,
    ) -> Result<FolderTrust, UiError> {
        if !client_may {
            return Err(trust_refusal());
        }
        self.refuse_closed()?;
        self.answer_trust(&trust)
    }

    pub async fn add_folder(self: &Arc<Self>, path: &str) -> Result<FoldersView, UiError> {
        self.factory().admit_folder(path)?;
        self.refuse_closed()?;
        self.add_workspace_folder(path)
    }

    pub async fn remove_folder(self: &Arc<Self>, path: &str) -> Result<FoldersView, UiError> {
        self.refuse_closed()?;
        self.remove_workspace_folder(path)
    }

    // ----- checkpoints and changed files -----

    pub async fn checkpoints(self: &Arc<Self>) -> Result<Checkpoints, UiError> {
        Err(UiError::not_built("session.checkpoints"))
    }

    pub async fn preview_checkpoint(
        self: &Arc<Self>,
        _checkpoint_id: &str,
        _request: PreviewRequest,
    ) -> Result<CheckpointPreview, UiError> {
        Err(UiError::not_built("session.preview_checkpoint"))
    }

    pub async fn restore_checkpoint(
        self: &Arc<Self>,
        _checkpoint_id: &str,
        _request: RestoreRequest,
    ) -> Result<CheckpointRestored, UiError> {
        Err(UiError::not_built("session.restore_checkpoint"))
    }

    pub async fn clear_checkpoint_files(
        self: &Arc<Self>,
        _through_checkpoint_id: Option<&str>,
    ) -> Result<CheckpointFilesCleared, UiError> {
        Err(UiError::not_built("session.clear_checkpoint_files"))
    }

    pub async fn changes(
        self: &Arc<Self>,
        _request: ChangesRequest,
    ) -> Result<SessionChanges, UiError> {
        Err(UiError::not_built("session.changes"))
    }

    // ----- the session itself -----

    pub async fn compact(
        self: &Arc<Self>,
        _instructions: Option<&str>,
    ) -> Result<Compacted, UiError> {
        Err(UiError::not_built("session.compact"))
    }

    pub async fn job_output(
        &self,
        _job_id: &str,
        _request: JobOutputRequest,
    ) -> Result<JobOutput, UiError> {
        Err(UiError::not_built("session.job_output"))
    }
}

impl SessionHost {
    /// Name the session `id`, which need not be open; `conflict` when another host has it open.
    /// The answer is the title as it was stored.
    pub fn set_title(&self, id: &str, _title: &str) -> Result<String, UiError> {
        self.summary(id)?;
        Err(UiError::not_built("session.set_title"))
    }

    /// The newest events of session `id` before a sequence.
    pub fn history(&self, _id: &str, _request: HistoryRequest) -> Result<HistoryPage, UiError> {
        Err(UiError::not_built("session.history"))
    }

    pub async fn search(&self, _request: SearchRequest) -> Result<SearchPage, UiError> {
        Err(UiError::not_built("session.search"))
    }

    /// Copy the stored session `id`, whole or up to a checkpoint. The copy is not open.
    pub async fn fork(&self, id: &str, checkpoint_id: Option<&str>) -> Result<Forked, UiError> {
        if checkpoint_id.is_some() {
            return Err(UiError::not_built("session.fork"));
        }
        let session_id = self.fork_session(id)?;
        let title = self.summary(&session_id)?.title;
        Ok(Forked {
            session_id,
            title,
            files: "unchanged".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    /// The operations whose body answers that it is not built.
    fn stubs() -> Vec<&'static str> {
        include_str!("operations.rs")
            .split(concat!("not_", "built(\""))
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .filter(|name| name.starts_with("session."))
            .collect()
    }

    /// `session.fork` works without a checkpoint.
    #[test]
    fn the_operations_without_a_body_are_the_listed_ones() {
        let mut stubs = stubs();
        stubs.retain(|name| *name != "session.fork");
        assert_eq!(stubs, super::NOT_BUILT);
    }

    /// Run before a release, with `--ignored`: every session operation has its body.
    #[test]
    #[ignore = "session operations are still being built"]
    fn no_session_operation_answers_that_it_is_not_built() {
        let left = stubs();
        assert!(left.is_empty(), "not built: {left:?}");
    }
}

//! The session operations as every adapter (ACP, HTTP, the SDKs) calls them: one method each, on
//! [`Session`] or, where no session has to be open, on [`SessionHost`].

use super::checkpoints::no_conversation;
use super::fork::{Copied, ForkPoint};
use super::permissions::trust_refusal;
use super::{shutting_down, ui_store_error, Session, SessionHost};
use ish_data_plane::events::{
    ChangesRequest, CheckpointFilesCleared, CheckpointPreview, CheckpointRestored, Checkpoints,
    EnqueueRequest, Enqueued, FolderTrust, FoldersView, Forked, ItemKind, PlanAnswer, PlanOutcome,
    PreviewRequest, QuestionAnswer, QuestionOutcome, QueueResumed, QueueView, QueuedChange,
    QueuedMessage, RestoreRequest, Rule, SessionChanges, SetTrust, UiError,
};
use ish_data_plane::redact::Redactor;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The operations below that have no body yet. An adapter that lists what it serves leaves them out.
const NOT_BUILT: &[&str] = &[];

/// `name` is an operation of a session that works.
pub(crate) fn built(name: &str) -> bool {
    !NOT_BUILT.contains(&name)
}

impl Session {
    // ----- messages while a turn runs -----

    pub async fn enqueue(self: &Arc<Self>, request: EnqueueRequest) -> Result<Enqueued, UiError> {
        self.enqueue_message(request).await
    }

    pub fn queue(&self) -> Result<QueueView, UiError> {
        Ok(self.state.lock().queue.view())
    }

    pub async fn update_queued(
        self: &Arc<Self>,
        message_id: &str,
        change: QueuedChange,
    ) -> Result<QueuedMessage, UiError> {
        self.update_message(message_id, change).await
    }

    pub fn remove_queued(self: &Arc<Self>, message_id: &str) -> Result<(), UiError> {
        self.remove_message(message_id)
    }

    pub async fn resume_queue(self: &Arc<Self>) -> Result<QueueResumed, UiError> {
        self.resume_messages().await
    }

    // ----- questions and plans -----

    pub fn answer_question(
        &self,
        request_id: &str,
        answer: QuestionAnswer,
    ) -> Result<QuestionOutcome, UiError> {
        self.settle_question(request_id, answer)
    }

    pub fn answer_plan(
        self: &Arc<Self>,
        request_id: &str,
        answer: PlanAnswer,
    ) -> Result<PlanOutcome, UiError> {
        self.settle_plan(request_id, &answer)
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
        self.folders_can_change()?;
        self.factory().admit_folder(path)?;
        self.refuse_closed()?;
        self.add_workspace_folder(path)
    }

    pub async fn remove_folder(self: &Arc<Self>, path: &str) -> Result<FoldersView, UiError> {
        self.refuse_closed()?;
        self.folders_can_change()?;
        self.remove_workspace_folder(path)
    }

    // ----- checkpoints and changed files -----

    pub async fn checkpoints(self: &Arc<Self>) -> Result<Checkpoints, UiError> {
        self.list_checkpoints().await
    }

    pub async fn preview_checkpoint(
        self: &Arc<Self>,
        checkpoint_id: &str,
        request: PreviewRequest,
    ) -> Result<CheckpointPreview, UiError> {
        self.preview_restore(checkpoint_id, request).await
    }

    pub async fn restore_checkpoint(
        self: &Arc<Self>,
        checkpoint_id: &str,
        request: RestoreRequest,
    ) -> Result<CheckpointRestored, UiError> {
        self.restore(checkpoint_id, request).await
    }

    pub async fn clear_checkpoint_files(
        self: &Arc<Self>,
        through_checkpoint_id: Option<&str>,
    ) -> Result<CheckpointFilesCleared, UiError> {
        self.clear_copies(through_checkpoint_id).await
    }

    pub async fn changes(
        self: &Arc<Self>,
        request: ChangesRequest,
    ) -> Result<SessionChanges, UiError> {
        self.list_changes(request).await
    }
}

impl SessionHost {
    /// Copy the stored session `id`, whole or up to a checkpoint. The copy is not open.
    pub async fn fork(&self, id: &str, checkpoint_id: Option<&str>) -> Result<Forked, UiError> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let (host, source) = (self.clone(), id.to_string());
        let (copy, checkpoint) = (session_id.clone(), checkpoint_id.map(str::to_string));
        // a caller that stops waiting stops the copy
        let stop = CancellationToken::new();
        let _gone = stop.clone().drop_guard();
        let copied = tokio::task::spawn_blocking(move || {
            host.known(&source)?;
            let point = match &checkpoint {
                Some(id) => ForkPoint::Checkpoint(id),
                None => ForkPoint::Whole,
            };
            // Of a copy that is never opened, nobody else would hide what the agents were given.
            let hides = Redactor::new(host.factory().secrets());
            let live = host.inner.live.lock().get(&source).cloned();
            if let Some(session) = live {
                hides.join(session.redactor());
            }
            (host.store())
                .fork_until(&source, &copy, point, &stop, hides, &host.inner.owner)
                .map_err(ui_store_error)
        });
        let copied = copied.await.map_err(|_| shutting_down())?;
        match copied? {
            Copied::Made => {}
            Copied::NoSession => return Err(UiError::session_not_found(id)),
            Copied::NoConversation => {
                let checkpoint = checkpoint_id.unwrap_or_default();
                return Err(no_conversation(checkpoint));
            }
            Copied::NoCheckpoint => {
                let checkpoint = checkpoint_id.unwrap_or_default();
                return Err(UiError::item_not_found(ItemKind::Checkpoint, checkpoint));
            }
        }
        let title = self.summary(&session_id)?.title;
        Ok(Forked {
            session_id,
            title,
            files: self.factory().files().forked(),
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

    /// Every session operation has its body.
    #[test]
    fn no_session_operation_answers_that_it_is_not_built() {
        let left = stubs();
        assert!(left.is_empty(), "not built: {left:?}");
    }
}

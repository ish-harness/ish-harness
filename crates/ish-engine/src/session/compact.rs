//! Compacting a session's conversation on request.
//!
//! A compaction and a turn both replace the session's history, so one is refused while the other
//! runs: the compaction takes the session's turn slot. While it runs a prompt is refused like one
//! sent during a turn, [`Session::cancel`] ends it, and a close waits for it as it does for a turn.
//! A client that queues prompts behind a turn queues them behind a compaction the same way.

use super::{shutting_down, turn_ended, ActiveTurn, Session};
use crate::turn_loop::{CompactReport, CompactRequest, MAX_COMPACT_INSTRUCTIONS};
use crate::types::{ChatMessage, StreamEvent};
use futures::FutureExt as _;
use ish_data_plane::events::{kind, UiError, UiErrorCode};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl Session {
    /// Compact the conversation now, with what the user wants of the summary, by the engine's own
    /// compaction and the session's model. The calls it makes are in the log as `usage`, and the
    /// new history is stored in one commit with the `compaction` event. A failure or a cancel leaves
    /// the conversation as it was. Once started it goes on without its caller.
    pub async fn compact(
        self: &Arc<Self>,
        instructions: Option<String>,
    ) -> Result<CompactReport, UiError> {
        self.refuse_closed()?;
        if instructions
            .as_ref()
            .is_some_and(|text| text.chars().count() > MAX_COMPACT_INSTRUCTIONS)
        {
            return Err(UiError::new(
                UiErrorCode::InvalidArgument,
                format!(
                    "the instructions of a compaction have at most {MAX_COMPACT_INSTRUCTIONS} characters"
                ),
            ));
        }
        let cancel = CancellationToken::new();
        let done = Arc::new(CancellationToken::new());
        {
            let mut active = self.active.lock();
            // as for a prompt: a close that began meanwhile sees this or is seen here
            self.refuse_closed()?;
            if active.is_some() {
                return Err(UiError::invalid_request(
                    "a turn is running in this session: compact it when the turn has ended",
                ));
            }
            *active = Some(ActiveTurn {
                cancel: cancel.clone(),
                done: done.clone(),
            });
        }
        let session = self.clone();
        let life = self.host.life.upgrade();
        let work = tokio::spawn(async move {
            let _life = life;
            let work = session.compact_inner(instructions, cancel);
            let outcome = std::panic::AssertUnwindSafe(work).catch_unwind().await;
            session.finish_turn(&done);
            debug_assert!(turn_ended(&done).now_or_never().is_some());
            match outcome {
                Ok(outcome) => outcome,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
        match work.await {
            Ok(outcome) => outcome,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Err(shutting_down()),
        }
    }

    async fn compact_inner(
        self: &Arc<Self>,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<CompactReport, UiError> {
        let run = self.turn_run().await?;
        let history: Vec<ChatMessage> = self
            .history()
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let request = CompactRequest {
            system_prompt: run.system_prompt,
            history,
            instructions,
            reported_tokens: self.reported_tokens(),
        };
        // `usage` is logged as it is spent; the compaction with the history it leaves
        let mut compaction: Option<StreamEvent> = None;
        let mut on_event = |event: StreamEvent| {
            if event.event_type == kind::COMPACTION {
                compaction = Some(event);
            } else {
                self.ingest(event);
            }
        };
        let outcome = run
            .runner
            .compact_on_request(request, &mut on_event, Some(&cancel))
            .await;
        // that this usage was streamed says nothing of the next turn's
        self.usage_streamed.store(false, Ordering::SeqCst);
        let report = outcome.map_err(|error| {
            if error.is_cancelled() {
                return UiError::new(UiErrorCode::Interrupted, "the compaction was cancelled");
            }
            let payload = error.event_payload();
            let code = match error {
                crate::CoreRunnerError::ContextOverflow(_) => UiErrorCode::ContextOverflow,
                _ => UiErrorCode::ModelFailure,
            };
            UiError::new(code, error.to_string()).with_details(json!({
                "code": payload["code"], "details": payload["details"],
            }))
        })?;
        if !report.compacted {
            return Ok(report);
        }
        let event = compaction.ok_or_else(|| UiError::invalid_request("nothing was compacted"))?;
        for (kind, payload) in self.translate(event, true) {
            let last = self.last_sequence();
            let logged = self.emit_change(&kind, payload, |state| {
                let history = report.history.iter().map(|message| json!(message));
                state.replace_history(last, history.collect());
                state.context_archives = run.archives.lock().clone();
            });
            if logged.event_id.is_empty() {
                return Err(self.unstored_error());
            }
        }
        Ok(report)
    }

    /// What the provider counted for the stored history: the last request of the last turn, with
    /// its reply. `None` when that turn says nothing of it, or a compaction came after it.
    fn reported_tokens(&self) -> Option<u64> {
        let store = &self.host.store;
        let end = store.last_sequence_of(&self.id, kind::TURN_END).ok()??;
        let compacted = store.last_sequence_of(&self.id, kind::COMPACTION).ok()?;
        if compacted.is_some_and(|sequence| sequence > end) {
            return None;
        }
        let event = store.events_after(&self.id, end - 1, 1).ok()?.pop()?;
        let last = event.payload["result"]["model_usages"].as_array()?.last()?;
        let count = |key: &str| last[key].as_u64().unwrap_or(0);
        let tokens = count("prompt_tokens").saturating_add(count("completion_tokens"));
        (count("prompt_tokens") > 0).then_some(tokens)
    }
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;

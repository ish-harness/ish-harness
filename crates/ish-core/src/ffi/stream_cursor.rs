//! Ordered delivery cursor for an in-process stream consumer.
//!
//! A pull holds the turn until its answer has been received. An abandoned pull
//! drops the turn without advancing the cursor, so the core can replay it.
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, MutexGuard};

/// The last event handed to a consumer of a stream.
#[derive(Default)]
pub struct StreamCursor {
    after: Mutex<Option<u64>>,
    ended: AtomicBool,
}

/// A pull's exclusive turn, released when the pull completes or is dropped.
pub struct StreamTurn<'a>(MutexGuard<'a, Option<u64>>);

impl StreamCursor {
    /// Create a cursor before the first event.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether iteration has already yielded the end or an error.
    pub fn iteration_done(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Mark iteration finished after an end, error, or a close during a pull.
    pub fn end_iteration(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }

    /// Record the outcome of an iterator's pull.
    pub fn observed<T, E>(&self, result: &Result<Option<T>, E>) {
        if !matches!(result, Ok(Some(_))) {
            self.end_iteration();
        }
    }

    /// Wait for earlier pulls, or return no turn if this pull was cancelled.
    pub async fn turn(&self, cancellation: Option<u64>) -> Option<StreamTurn<'_>> {
        let token = cancellation
            .and_then(|id| super::c_api::token_by_id(id).ok())
            .map(|token| token.token.clone());
        let cancelled = async {
            match token {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            after = self.after.lock() => Some(StreamTurn(after)),
            () = cancelled => None,
        }
    }

    /// Name the event behind which this pull asks the stream to advance.
    pub fn request(stream: &str, turn: &Option<StreamTurn<'_>>) -> Value {
        match turn.as_ref().and_then(|turn| *turn.0) {
            Some(after) => json!({"stream": stream, "after": after}),
            None => json!({"stream": stream}),
        }
    }

    /// Record a received answer before the host decodes its event.
    pub fn received(
        turn: Option<StreamTurn<'_>>,
        answer: Value,
    ) -> Result<Option<Value>, serde_json::Error> {
        let mut answer: serde_json::Map<String, Value> = serde_json::from_value(answer)?;
        let sequence = serde_json::from_value(answer.remove("sequence").unwrap_or_default())?;
        let event = answer.remove("event").filter(|event| !event.is_null());
        if let Some(mut turn) = turn {
            *turn.0 = sequence;
        }
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn abandoned_turn_replays_and_received_turn_advances() {
        let cursor = StreamCursor::default();
        let turn = cursor.turn(None).await;
        assert_eq!(StreamCursor::request("s", &turn), json!({"stream": "s"}));
        drop(turn);
        let turn = cursor.turn(None).await;
        assert_eq!(StreamCursor::request("s", &turn), json!({"stream": "s"}));
        StreamCursor::received(turn, json!({"event": {"n": 1}, "sequence": 1})).unwrap();
        let turn = cursor.turn(None).await;
        assert_eq!(
            StreamCursor::request("s", &turn),
            json!({"stream": "s", "after": 1})
        );
    }

    #[tokio::test]
    async fn simultaneous_pulls_take_turns_in_order() {
        let cursor = StreamCursor::default();
        let first = cursor.turn(None).await;
        let mut second = Box::pin(cursor.turn(None));
        let mut third = Box::pin(cursor.turn(None));
        assert!(futures::poll!(&mut second).is_pending());
        assert!(futures::poll!(&mut third).is_pending());
        StreamCursor::received(first, json!({"event": 1, "sequence": 1})).unwrap();
        let second = second.await;
        assert_eq!(StreamCursor::request("s", &second)["after"], 1);
        assert!(futures::poll!(&mut third).is_pending());
        StreamCursor::received(second, json!({"event": 2, "sequence": 2})).unwrap();
        let third = third.await;
        assert_eq!(StreamCursor::request("s", &third)["after"], 2);
    }

    #[test]
    fn iteration_ends_after_an_error_or_end_but_not_an_event() {
        let cursor = StreamCursor::default();
        cursor.observed(&Ok::<_, ()>(Some(1)));
        assert!(!cursor.iteration_done());
        cursor.observed(&Err::<Option<()>, _>(()));
        assert!(cursor.iteration_done());
        let cursor = StreamCursor::default();
        cursor.observed(&Ok::<Option<()>, ()>(None));
        assert!(cursor.iteration_done());
    }

    #[tokio::test]
    async fn cancelled_wait_does_not_take_a_turn() {
        let cursor = StreamCursor::default();
        let first = cursor.turn(None).await;
        let token = super::super::c_api::ish_ffi_cancellation_token_create();
        super::super::c_api::ish_ffi_cancellation_token_cancel_id(token);
        assert!(cursor.turn(Some(token)).await.is_none());
        drop(first);
        super::super::c_api::ish_ffi_cancellation_token_release(token);
    }
}

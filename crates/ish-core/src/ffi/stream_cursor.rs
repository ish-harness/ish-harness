//! Ordered delivery cursor for an in-process stream consumer.
//!
//! A pull holds the turn until its answer has been received. An abandoned pull
//! drops the turn without advancing the cursor, so the core can replay it.
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::ThreadId;
use tokio::sync::{Mutex, MutexGuard};

/// The last event handed to a consumer of a stream.
#[derive(Default)]
pub struct StreamCursor {
    after: Mutex<Option<u64>>,
    ended: AtomicBool,
    /// The asynchronous pulls that wait for the turn or hold it.
    asynchronous: AtomicUsize,
    /// The thread of the blocking pull that holds the turn.
    blocking: parking_lot::Mutex<Option<ThreadId>>,
}

/// A pull's exclusive turn, released when the pull completes or is dropped.
pub struct StreamTurn<'a> {
    // Fields drop in this order: what is known of the holder is undone while the turn is still its own,
    // so that it never clears the record of the pull that takes the turn next.
    _holder: Holder<'a>,
    after: MutexGuard<'a, Option<u64>>,
}

/// What [`StreamCursor`] knows of the pull that has or waits for its turn, undone when it is dropped.
enum Holder<'a> {
    Asynchronous(&'a AtomicUsize),
    Blocking(&'a parking_lot::Mutex<Option<ThreadId>>),
}

impl Drop for Holder<'_> {
    fn drop(&mut self) {
        match self {
            Self::Asynchronous(pulls) => {
                pulls.fetch_sub(1, Ordering::SeqCst);
            }
            Self::Blocking(thread) => *thread.lock() = None,
        }
    }
}

/// The cleanup required by a host stream consumer after an outcome.
pub fn disposition(outcome: &str) -> Result<Value, String> {
    let (close, end_session, drop_causes) = match outcome {
        "iteration_error" => (true, false, false),
        // The causes of the run's error stay for `result` after its end; a delivered result needs none.
        "end" => (false, true, false),
        "result" => (false, true, true),
        // The stream was closed, by `close` or by leaving a loop early: nothing reads its causes any more.
        "close" => (true, true, true),
        other => {
            return Err(super::invalid_argument(format!(
                "unknown stream outcome '{other}'"
            )))
        }
    };
    Ok(json!({"close": close, "end_session": end_session, "drop_causes": drop_causes}))
}

/// [`disposition`] of what a host sends: an outcome that is no string, or none, has this one refusal.
pub(super) fn requested_disposition(outcome: &Value) -> Result<Value, String> {
    let word = outcome
        .as_str()
        .ok_or_else(|| super::invalid_type("stream outcome must be text"))?;
    disposition(word)
}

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

    /// Record the outcome of an iterator's pull: the end or an error finishes the iteration.
    pub fn observed<T, E>(&self, result: &Result<Option<T>, E>) {
        if !matches!(result, Ok(Some(_))) {
            self.end_iteration();
        }
    }

    /// Deliver a completed iteration pull unless the stream closed while it was pending.
    pub fn delivered<T, E>(&self, event: Option<Result<T, E>>, open: bool) -> Option<Result<T, E>> {
        match event {
            Some(Ok(_)) if !open => {
                self.end_iteration();
                None
            }
            event => event,
        }
    }

    /// Wait for earlier pulls, or return no turn if this pull was cancelled.
    pub async fn turn(&self, cancellation: Option<u64>) -> Option<StreamTurn<'_>> {
        self.asynchronous.fetch_add(1, Ordering::SeqCst);
        let holder = Holder::Asynchronous(&self.asynchronous);
        let after = self.locked(cancellation).await?;
        Some(StreamTurn {
            after,
            _holder: holder,
        })
    }

    /// [`Self::turn`] of a pull that blocks its thread until the turn is its own. Such a pull cannot wait for
    /// one that only this thread may finish: an asynchronous pull, when the thread runs an async runtime,
    /// or a blocking pull further up this thread's stack. It is then refused with the failure envelope.
    pub async fn blocking_turn(
        &self,
        cancellation: Option<u64>,
    ) -> Result<Option<StreamTurn<'_>>, String> {
        let caller = std::thread::current().id();
        let behind_asynchronous = tokio::runtime::Handle::try_current().is_ok()
            && self.asynchronous.load(Ordering::SeqCst) > 0;
        if behind_asynchronous || *self.blocking.lock() == Some(caller) {
            let refusal = super::invalid_argument(super::foreign_stream::BEHIND);
            return Err(super::error_envelope(refusal).to_string());
        }
        let Some(after) = self.locked(cancellation).await else {
            return Ok(None);
        };
        *self.blocking.lock() = Some(caller);
        Ok(Some(StreamTurn {
            after,
            _holder: Holder::Blocking(&self.blocking),
        }))
    }

    async fn locked(&self, cancellation: Option<u64>) -> Option<MutexGuard<'_, Option<u64>>> {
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
            after = self.after.lock() => Some(after),
            () = cancelled => None,
        }
    }

    /// Name the event behind which this pull asks the stream to advance.
    pub fn request(stream: &str, turn: &Option<StreamTurn<'_>>) -> Value {
        match turn.as_ref().and_then(|turn| *turn.after) {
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
            *turn.after = sequence;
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

    #[test]
    fn a_close_during_a_pull_discards_only_successful_events() {
        let cursor = StreamCursor::default();
        assert_eq!(cursor.delivered(Some(Ok::<_, ()>(1)), true), Some(Ok(1)));
        assert!(!cursor.iteration_done());
        assert_eq!(cursor.delivered(Some(Ok::<_, ()>(2)), false), None);
        assert!(cursor.iteration_done());
        assert_eq!(
            cursor.delivered(Some(Err::<(), _>("error")), false),
            Some(Err("error"))
        );
        assert_eq!(cursor.delivered::<(), ()>(None, false), None);
    }

    /// A blocking pull behind a pull that only its thread can finish would never return.
    #[test]
    fn a_blocking_pull_behind_a_pull_of_its_own_thread_is_refused() {
        use std::sync::Arc;
        use std::time::Duration;
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                let cursor = StreamCursor::default();
                let held = cursor.turn(None).await;
                let refused = futures::executor::block_on(cursor.blocking_turn(None));
                assert!(refused.err().unwrap().contains("await that pull first"));
                drop(held);
                let held = futures::executor::block_on(cursor.blocking_turn(None)).unwrap();
                let again = futures::executor::block_on(cursor.blocking_turn(None));
                assert!(again.err().unwrap().contains("await that pull first"));
                drop(held);
                // A cancelled asynchronous pull leaves nothing behind.
                let first = cursor.turn(None).await;
                let mut waiting = Box::pin(cursor.turn(None));
                assert!(futures::poll!(&mut waiting).is_pending());
                drop(waiting);
                drop(first);
                assert!(futures::executor::block_on(cursor.blocking_turn(None))
                    .unwrap()
                    .is_some());
            });
            done.send(()).unwrap();
        });
        ended
            .recv_timeout(Duration::from_secs(20))
            .expect("a blocking pull waited for its own thread");
        // Outside a runtime, and behind a blocking pull of another thread, it waits for its turn.
        let cursor = Arc::new(StreamCursor::default());
        let held = futures::executor::block_on(cursor.blocking_turn(None)).unwrap();
        let (taken, turn) = std::sync::mpsc::channel();
        let other = cursor.clone();
        let waiter = std::thread::spawn(move || {
            let turn = futures::executor::block_on(other.blocking_turn(None)).unwrap();
            taken.send(turn.is_some()).unwrap();
        });
        assert!(turn.recv_timeout(Duration::from_millis(50)).is_err());
        drop(held);
        assert!(turn.recv_timeout(Duration::from_secs(20)).unwrap());
        waiter.join().unwrap();
    }

    /// The pull that takes a blocking pull's turn stays recorded as its holder, whenever the first one's
    /// turn finishes dropping: a re-entrant pull of its thread is refused, not left waiting for itself.
    #[test]
    fn the_next_blocking_pull_keeps_its_record_when_the_turn_before_it_drops() {
        use futures::task::ArcWake;
        use std::future::Future;
        use std::sync::mpsc::{channel, Receiver, Sender};
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Poll};
        use std::time::Duration;
        const WAIT: Duration = Duration::from_secs(20);

        /// Woken as the first turn is released, inside its drop: holds that drop until the next pull has
        /// taken the turn.
        struct Handoff {
            woken: Mutex<Sender<()>>,
            taken: Mutex<Receiver<()>>,
        }
        impl ArcWake for Handoff {
            fn wake_by_ref(this: &Arc<Self>) {
                this.woken.lock().unwrap().send(()).unwrap();
                this.taken.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
        }

        let cursor = Arc::new(StreamCursor::default());
        let first = futures::executor::block_on(cursor.blocking_turn(None)).unwrap();
        let (woken, wake) = channel();
        let (take, taken) = channel();
        let (waiting, waits) = channel();
        let (dropped, drop_done) = channel();
        let (answer, answered) = channel();
        let other = cursor.clone();
        std::thread::spawn(move || {
            let waker = futures::task::waker(Arc::new(Handoff {
                woken: Mutex::new(woken),
                taken: Mutex::new(taken),
            }));
            let mut context = Context::from_waker(&waker);
            let mut pull = Box::pin(other.blocking_turn(None));
            assert!(pull.as_mut().poll(&mut context).is_pending());
            waiting.send(()).unwrap();
            wake.recv_timeout(WAIT).unwrap();
            let Poll::Ready(Ok(turn)) = pull.as_mut().poll(&mut context) else {
                panic!("the released turn was not taken");
            };
            take.send(()).unwrap();
            drop_done.recv_timeout(WAIT).unwrap();
            let again = futures::executor::block_on(other.blocking_turn(None));
            answer.send(again.is_err()).unwrap();
            drop(turn);
        });
        waits.recv_timeout(WAIT).unwrap();
        drop(first);
        dropped.send(()).unwrap();
        let refused = answered
            .recv_timeout(WAIT)
            .expect("a blocking pull waited for its own thread");
        assert!(refused);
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

    #[test]
    fn a_failed_pull_keeps_the_causes_and_an_unknown_outcome_is_refused() {
        assert_eq!(
            disposition("iteration_error").unwrap()["drop_causes"],
            false
        );
        for word in ["event", "error", ""] {
            assert!(disposition(word)
                .unwrap_err()
                .contains("unknown stream outcome"));
        }
    }

    #[test]
    fn an_outcome_that_is_no_string_has_one_refusal_on_both_ways() {
        for outcome in [json!(null), json!(7), json!({})] {
            let union = requested_disposition(&outcome).unwrap_err();
            let asked = super::super::foreign_stream::command(
                json!({"action": "disposition", "outcome": outcome}),
            );
            assert_eq!(asked.unwrap_err(), union);
            assert_eq!(super::super::error_envelope(union)["code"], "invalid_type");
        }
        // an absent one is as one that is no string
        let absent = super::super::foreign_stream::command(json!({"action": "disposition"}));
        assert_eq!(
            absent.unwrap_err(),
            requested_disposition(&Value::Null).unwrap_err()
        );
    }
}

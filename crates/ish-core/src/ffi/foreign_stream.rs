//! Delivery cursors for stream consumers across the C ABI.
//!
//! The stream retains the last answer until the host acknowledges delivery.
//! A cancelled or abandoned call never acknowledges its answer. Concurrent
//! callers may have asked with the same cursor; only one may claim that answer.
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Default)]
struct Cursor {
    after: Option<u64>,
    ended: bool,
}

#[derive(Default)]
struct Cursors(Mutex<HashMap<String, Cursor>>);

struct Answer {
    sequence: Option<u64>,
    event: Value,
}

impl Answer {
    fn read(value: &Value) -> Result<Self, String> {
        if !value.is_object() {
            return Err("the answer must be an object".into());
        }
        let sequence =
            serde_json::from_value(value["sequence"].clone()).map_err(|e| e.to_string())?;
        Ok(Self {
            sequence,
            event: value["event"].clone(),
        })
    }
}

impl Cursors {
    fn request(&self, stream: &str, live: impl FnOnce() -> bool) -> Value {
        let mut cursors = self.0.lock();
        let after = live()
            .then(|| cursors.entry(stream.to_owned()).or_default().after)
            .flatten();
        match after {
            Some(after) => json!({"stream": stream, "after": after}),
            None => json!({"stream": stream}),
        }
    }

    fn receive(&self, stream: &str, asked: Option<u64>, answer: Answer) -> bool {
        let mut cursors = self.0.lock();
        match cursors.get_mut(stream) {
            Some(cursor) if cursor.after == asked => {
                cursor.after = answer.sequence;
                cursor.ended = answer.event.is_null();
                true
            }
            Some(_) => false,
            // The handle was released while the call was returning. There is
            // no future pull to update, but the answer still belongs to it.
            None => true,
        }
    }

    fn ended(&self, stream: &str) -> bool {
        self.0.lock().get(stream).is_some_and(|cursor| cursor.ended)
    }

    fn forget(&self, stream: &str) {
        self.0.lock().remove(stream);
    }
}

/// Tickets order host pulls without retaining a host future or cancellation token.
#[derive(Default)]
struct Turns {
    queues: Mutex<HashMap<String, VecDeque<u64>>>,
    changed: Condvar,
    next: AtomicU64,
}

impl Turns {
    fn enter(&self, stream: &str, live: impl FnOnce() -> bool) -> Option<(u64, bool)> {
        let mut queues = self.queues.lock();
        if !live() {
            return None;
        }
        let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let queue = queues.entry(stream.to_owned()).or_default();
        queue.push_back(ticket);
        Some((ticket, queue.front() == Some(&ticket)))
    }

    fn leave(&self, stream: &str, ticket: u64) {
        let mut queues = self.queues.lock();
        if let Some(queue) = queues.get_mut(stream) {
            queue.retain(|&entry| entry != ticket);
            if queue.is_empty() {
                queues.remove(stream);
            }
        }
        self.changed.notify_all();
    }

    fn forget(&self, stream: &str) {
        self.queues.lock().remove(stream);
        self.changed.notify_all();
    }

    fn wait(&self, stream: &str, ticket: u64, cancelled: impl Fn() -> bool) -> bool {
        let mut queues = self.queues.lock();
        loop {
            let Some(queue) = queues.get(stream).filter(|queue| queue.contains(&ticket)) else {
                return false;
            };
            if queue.front() == Some(&ticket) || cancelled() {
                return true;
            }
            self.changed
                .wait_for(&mut queues, Duration::from_millis(10));
        }
    }
}

fn turns() -> &'static Turns {
    static TURNS: OnceLock<Turns> = OnceLock::new();
    TURNS.get_or_init(Turns::default)
}

/// Wait for a host pull's turn under the call's cancellation token.
pub(super) fn wait(input: &Value) -> Result<Value, String> {
    let stream = input["stream"].as_str().ok_or("stream must be text")?;
    let ticket = input["ticket"]
        .as_u64()
        .ok_or("ticket must be an integer")?;
    let cancellation = super::call_cancellation();
    if !turns().wait(stream, ticket, || {
        cancellation
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
    }) {
        return Err(super::coded_error("stream_closed", "the stream is closed"));
    }
    Ok(json!({}))
}

fn cursors() -> &'static Cursors {
    static CURSORS: OnceLock<Cursors> = OnceLock::new();
    CURSORS.get_or_init(Cursors::default)
}

/// Remove a delivery cursor when its stream is released.
pub(super) fn forget(stream: &str) {
    cursors().forget(stream);
    turns().forget(stream);
}

/// The host's request, or its acknowledgement of an answer. The owning
/// stream's release removes its cursor even if a call is still in flight.
pub(super) fn command(input: Value) -> Result<Value, String> {
    let stream = input["stream"].as_str().ok_or("stream must be text")?;
    match input["action"].as_str() {
        Some("enter") => {
            let (ticket, ready) = turns()
                .enter(stream, || {
                    super::stream::cursor_live(stream) || super::sessions::cursor_live(stream)
                })
                .ok_or_else(|| super::coded_error("stream_closed", "the stream is closed"))?;
            Ok(json!({"ticket": ticket, "ready": ready}))
        }
        Some("leave") => {
            let ticket = input["ticket"]
                .as_u64()
                .ok_or("ticket must be an integer")?;
            turns().leave(stream, ticket);
            Ok(json!({}))
        }
        Some("ended") => Ok(json!({"ended": cursors().ended(stream)})),
        Some("request") => Ok(cursors().request(stream, || {
            super::stream::cursor_live(stream) || super::sessions::cursor_live(stream)
        })),
        Some("receive" | "try_receive") => {
            let asked = serde_json::from_value(input["request"]["after"].clone())
                .map_err(|e| e.to_string())?;
            let answer = Answer::read(&input["answer"])?;
            let accepted = cursors().receive(stream, asked, answer);
            if !accepted && input["action"] == "receive" {
                return Err(super::invalid_argument(
                    "stream cursor has already advanced",
                ));
            }
            Ok(json!({"accepted": accepted, "answer": input["answer"]}))
        }
        _ => Err("unknown stream cursor action".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_are_ordered_and_a_cancelled_wait_can_leave() {
        let turns = Turns::default();
        let (first, ready) = turns.enter("s", || true).unwrap();
        assert!(ready);
        let (second, ready) = turns.enter("s", || true).unwrap();
        assert!(!ready);
        let (third, ready) = turns.enter("s", || true).unwrap();
        assert!(!ready);
        let observed = std::sync::atomic::AtomicBool::new(false);
        assert!(turns.wait("s", second, || {
            observed.store(true, Ordering::Relaxed);
            true
        }));
        assert!(observed.load(Ordering::Relaxed));
        turns.leave("s", second);
        assert_eq!(turns.queues.lock()["s"].front(), Some(&first));
        turns.leave("s", first);
        assert!(turns.wait("s", third, || false));
        turns.leave("s", third);
        assert!(turns.queues.lock().is_empty());
    }

    #[test]
    fn closing_a_stream_wakes_its_waiters_without_granting_a_turn() {
        let turns = Turns::default();
        let _first = turns.enter("s", || true).unwrap();
        let (second, _) = turns.enter("s", || true).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| send.send(turns.wait("s", second, || false)).unwrap());
            assert!(receive.recv_timeout(Duration::from_millis(30)).is_err());
            turns.forget("s");
            assert!(!receive.recv_timeout(Duration::from_secs(1)).unwrap());
        });
    }

    #[test]
    fn an_abandoned_answer_is_replayed_and_only_one_caller_can_claim_it() {
        let cursors = Cursors::default();
        let request = cursors.request("s", || true);
        assert_eq!(request, json!({"stream": "s"}));
        assert_eq!(cursors.request("s", || true), request);
        assert!(cursors.receive(
            "s",
            None,
            Answer {
                sequence: Some(1),
                event: json!({})
            }
        ));
        assert!(!cursors.receive(
            "s",
            None,
            Answer {
                sequence: Some(1),
                event: json!({})
            }
        ));
        assert_eq!(
            cursors.request("s", || true),
            json!({"stream": "s", "after": 1})
        );
        assert!(cursors.receive(
            "s",
            Some(1),
            Answer {
                sequence: Some(2),
                event: json!({})
            }
        ));
        assert!(!cursors.ended("s"));
        assert!(cursors.receive(
            "s",
            Some(2),
            Answer {
                sequence: Some(2),
                event: Value::Null
            }
        ));
        assert!(cursors.ended("s"));
        cursors.forget("s");
        assert!(!cursors.ended("s"));
        assert!(cursors.receive(
            "s",
            Some(2),
            Answer {
                sequence: Some(3),
                event: json!({})
            }
        ));
        assert_eq!(cursors.request("s", || false), json!({"stream": "s"}));
    }
}

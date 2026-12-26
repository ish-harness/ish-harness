//! Delivery cursors for stream consumers across the C ABI.
//!
//! The stream retains the last answer until the host acknowledges delivery.
//! A cancelled or abandoned call never acknowledges its answer. Concurrent
//! callers may have asked with the same cursor; only one may claim that answer.
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Default)]
struct Cursor {
    after: Option<u64>,
}

#[derive(Default)]
struct Cursors(Mutex<HashMap<String, Cursor>>);

#[derive(Deserialize)]
struct Answer {
    sequence: Option<u64>,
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
                true
            }
            Some(_) => false,
            // The handle was released while the call was returning. There is
            // no future pull to update, but the answer still belongs to it.
            None => true,
        }
    }

    fn forget(&self, stream: &str) {
        self.0.lock().remove(stream);
    }
}

fn cursors() -> &'static Cursors {
    static CURSORS: OnceLock<Cursors> = OnceLock::new();
    CURSORS.get_or_init(Cursors::default)
}

/// Remove a delivery cursor when its stream is released.
pub(super) fn forget(stream: &str) {
    cursors().forget(stream);
}

/// The host's request, or its acknowledgement of an answer. The owning
/// stream's release removes its cursor even if a call is still in flight.
pub(super) fn command(input: Value) -> Result<Value, String> {
    let stream = input["stream"].as_str().ok_or("stream must be text")?;
    match input["action"].as_str() {
        Some("request") => Ok(cursors().request(stream, || {
            super::stream::cursor_live(stream) || super::sessions::cursor_live(stream)
        })),
        Some("receive" | "try_receive") => {
            let asked = serde_json::from_value(input["request"]["after"].clone())
                .map_err(|e| e.to_string())?;
            let answer =
                serde_json::from_value(input["answer"].clone()).map_err(|e| e.to_string())?;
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
    fn an_abandoned_answer_is_replayed_and_only_one_caller_can_claim_it() {
        let cursors = Cursors::default();
        let request = cursors.request("s", || true);
        assert_eq!(request, json!({"stream": "s"}));
        assert_eq!(cursors.request("s", || true), request);
        assert!(cursors.receive("s", None, Answer { sequence: Some(1) }));
        assert!(!cursors.receive("s", None, Answer { sequence: Some(1) }));
        assert_eq!(
            cursors.request("s", || true),
            json!({"stream": "s", "after": 1})
        );
        assert!(cursors.receive("s", Some(1), Answer { sequence: Some(2) }));
        cursors.forget("s");
        assert!(cursors.receive("s", Some(2), Answer { sequence: Some(3) }));
        assert_eq!(cursors.request("s", || false), json!({"stream": "s"}));
    }
}

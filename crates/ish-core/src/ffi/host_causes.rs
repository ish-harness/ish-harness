//! Lifetime of host exception objects named by callback errors.
//!
//! Hosts retain the exception objects themselves. This registry decides when a
//! callback ID is visible and when its host object may be released.
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

struct Cause {
    session: u64,
    retired: bool,
}

#[derive(Default)]
struct Causes(Mutex<HashMap<String, Cause>>);

impl Causes {
    fn keep(&self, session: u64, id: &str) {
        self.0.lock().insert(
            id.to_owned(),
            Cause {
                session,
                retired: false,
            },
        );
    }

    fn take(&self, session: u64, id: &str, local: bool) -> (bool, bool) {
        let mut causes = self.0.lock();
        match causes.get(id) {
            Some(cause) if !cause.retired && (!local || cause.session == session) => {
                causes.remove(id);
                (true, true)
            }
            Some(cause) if cause.session == session => (true, false),
            _ => (false, false),
        }
    }

    fn retire(&self, session: u64) -> Vec<String> {
        let mut retired = Vec::new();
        for (id, cause) in self
            .0
            .lock()
            .iter_mut()
            .filter(|(_, cause)| cause.session == session && !cause.retired)
        {
            cause.retired = true;
            retired.push(id.clone());
        }
        retired
    }

    fn forget(&self, session: u64) -> Vec<String> {
        let mut causes = self.0.lock();
        let mut removed = Vec::new();
        causes.retain(|id, cause| {
            if cause.session == session {
                removed.push(id.clone());
                false
            } else {
                true
            }
        });
        removed
    }
}

fn causes() -> &'static Causes {
    static CAUSES: OnceLock<Causes> = OnceLock::new();
    CAUSES.get_or_init(Causes::default)
}

pub(super) fn keep(session: u64, id: u64) {
    causes().keep(session, &id.to_string());
}

pub(super) fn take_local(session: u64, id: u64) -> (bool, bool) {
    causes().take(session, &id.to_string(), true)
}

pub(super) fn drop_id(session: u64, id: u64) -> bool {
    causes().take(session, &id.to_string(), true).1
}

pub(super) fn retire(session: u64) {
    causes().retire(session);
}

pub(super) fn forget(session: u64) -> Vec<u64> {
    causes()
        .forget(session)
        .into_iter()
        .filter_map(|id| id.parse().ok())
        .collect()
}

pub(super) fn command(input: Value) -> Result<Value, String> {
    if input["action"] == "new" {
        return Ok(json!({"session": super::c_api::host_cause_session_id()}));
    }
    let session = input["session"]
        .as_u64()
        .ok_or("session must be an integer")?;
    match input["action"].as_str() {
        Some("keep") => {
            causes().keep(session, input["id"].as_str().ok_or("id must be text")?);
            Ok(json!({}))
        }
        Some("take" | "take_local" | "drop") => {
            let (found, remove) = causes().take(
                session,
                input["id"].as_str().ok_or("id must be text")?,
                input["action"] == "take_local",
            );
            Ok(json!({"found": found, "remove": remove}))
        }
        Some("retire") => Ok(json!({"retired": causes().retire(session)})),
        Some("forget") => Ok(json!({"removed": causes().forget(session)})),
        _ => Err("unknown host cause action".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_causes_remain_available_only_to_their_session() {
        let causes = Causes::default();
        causes.keep(1, "a");
        causes.keep(2, "b");
        assert_eq!(causes.take(2, "a", true), (false, false));
        causes.retire(1);
        assert_eq!(causes.take(2, "a", false), (false, false));
        assert_eq!(causes.take(1, "a", false), (true, false));
        assert_eq!(causes.take(1, "b", false), (true, true));
        assert_eq!(causes.take(2, "b", false), (false, false));
        assert_eq!(causes.forget(1), vec!["a"]);
    }

    #[test]
    fn remove_is_one_answer_of_one_type_and_forget_lists_what_it_removed() {
        let session = u64::MAX;
        let ask = |action: &str| {
            command(json!({"action": action, "session": session, "id": "answer-shape"})).unwrap()
        };
        for action in ["keep", "take", "take_local", "drop", "retire", "forget"] {
            if action == "forget" {
                ask("keep");
            }
            let answer = ask(action);
            assert_eq!(
                answer.get("remove").map(Value::is_boolean),
                ["take", "take_local", "drop"]
                    .contains(&action)
                    .then_some(true),
                "{action}: {answer}"
            );
            assert_eq!(
                answer.get("removed"),
                (action == "forget")
                    .then(|| json!(["answer-shape"]))
                    .as_ref(),
                "{action}: {answer}"
            );
        }
    }
}

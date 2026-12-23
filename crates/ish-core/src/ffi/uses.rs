//! Which handles each handle uses, and which handles each completion session serves: what a pumped
//! blocking call needs to know to tell the routed requests it cannot end without (`"needed": true` on
//! the pump item) from those that can be answered once it has returned.

use super::handles::handles_named;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// A completion session: its `notify` function and `user_data`.
pub(super) type Host = (usize, usize);

#[derive(Default)]
struct Graph {
    uses: HashMap<String, HashSet<String>>,
    serves: HashMap<Host, HashSet<String>>,
}

fn graph() -> &'static Mutex<Graph> {
    static GRAPH: OnceLock<Mutex<Graph>> = OnceLock::new();
    GRAPH.get_or_init(Mutex::default)
}

/// Record what an operation that named `named` and answered `response` relates: every handle it
/// answered uses those it named, and the handles it named together use each other (an operation that
/// binds two objects does not say which one calls the other).
pub(super) fn record(named: &[String], response: &str) {
    if named.is_empty() {
        return;
    }
    let answered = match response.contains("handle") || response.contains("\"stream\"") {
        true => serde_json::from_str::<Value>(response)
            .map_or_else(|_| Vec::new(), |value| handles_named(&value)),
        false => Vec::new(),
    };
    let mut graph = graph().lock();
    for user in answered
        .iter()
        .filter(|id| !named.contains(id))
        .chain(if named.len() > 1 { named } else { &[] })
    {
        let used = graph.uses.entry(user.clone()).or_default();
        used.extend(named.iter().filter(|id| *id != user).cloned());
    }
}

/// The handle `id` is closed: it uses nothing any more.
pub(super) fn forget(id: &str) {
    graph().lock().uses.remove(id);
}

/// The session `host` serves the callbacks of the handles `ids` (a retained session: the handle it
/// opened; a spawned call: the handles its request names, its stream among them).
pub(super) fn serves(host: Host, ids: Vec<String>) {
    if !ids.is_empty() {
        graph().lock().serves.entry(host).or_default().extend(ids);
    }
}

/// The session `host` is over.
pub(super) fn served(host: Host) {
    graph().lock().serves.remove(&host);
}

/// Whether a call that names `named` can reach a handle the session `host` serves.
pub(super) fn needed(named: &[String], host: Host) -> bool {
    let graph = graph().lock();
    let Some(serves) = graph.serves.get(&host) else {
        return false;
    };
    let mut seen: HashSet<&str> = named.iter().map(String::as_str).collect();
    let mut open: Vec<&str> = seen.iter().copied().collect();
    while let Some(id) = open.pop() {
        if serves.contains(id) {
            return true;
        }
        for used in graph.uses.get(id).into_iter().flatten() {
            if seen.insert(used.as_str()) {
                open.push(used.as_str());
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call needs a session when it names, or reaches through what its handles use, a handle the
    /// session serves; a handle that only uses the same store as another does not reach it.
    #[test]
    fn a_call_needs_the_sessions_its_handles_reach() {
        let id = |name: &str| format!("uses_test_{name}");
        let host = (1, 2);
        serves(host, vec![id("store")]);
        record(&[id("store")], r#"{"data":{"handle":"context_900001"}}"#);
        record(
            &["context_900001".to_owned()],
            r#"{"data":{"handle":"plan_900001"}}"#,
        );
        assert!(needed(&[id("store")], host));
        assert!(needed(&["context_900001".to_owned()], host));
        assert!(needed(&["plan_900001".to_owned()], host));
        assert!(!needed(&[id("other")], host));
        assert!(!needed(&["context_900001".to_owned()], (3, 4)));
        forget("context_900001");
        assert!(!needed(&["context_900001".to_owned()], host));
        served(host);
        assert!(!needed(&[id("store")], host));
    }
}

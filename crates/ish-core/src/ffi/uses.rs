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

/// The relations, each kept from both ends, so that closing a handle costs what it is related to and not the whole table.
#[derive(Default)]
struct Graph {
    uses: HashMap<String, HashSet<String>>,
    /// `uses` from the other end: the users of each handle.
    used_by: HashMap<String, HashSet<String>>,
    serves: HashMap<Host, HashSet<String>>,
    /// How many sessions of a host are open: a host may use the `user_data` of a call that is ending for the next one.
    sessions: HashMap<Host, usize>,
    /// How many sessions serve each handle.
    servers: HashMap<String, usize>,
}

impl Graph {
    fn relate(&mut self, user: &str, used: &str) {
        if user != used {
            let add = |map: &mut HashMap<String, HashSet<String>>, from: &str, to: &str| {
                map.entry(from.to_owned())
                    .or_default()
                    .insert(to.to_owned());
            };
            add(&mut self.uses, user, used);
            add(&mut self.used_by, used, user);
        }
    }

    fn forget(&mut self, id: &str) {
        fn cut(map: &mut HashMap<String, HashSet<String>>, from: &str, to: &str) {
            if let Some(related) = map.get_mut(from) {
                related.remove(to);
                if related.is_empty() {
                    map.remove(from);
                }
            }
        }
        for used in self.uses.remove(id).into_iter().flatten() {
            cut(&mut self.used_by, &used, id);
        }
        if !self.servers.contains_key(id) {
            for user in self.used_by.remove(id).into_iter().flatten() {
                cut(&mut self.uses, &user, id);
            }
        }
    }

    fn serve(&mut self, host: Host, ids: Vec<String>) {
        *self.sessions.entry(host).or_default() += 1;
        let served = self.serves.entry(host).or_default();
        for id in ids {
            if served.insert(id.clone()) {
                *self.servers.entry(id).or_default() += 1;
            }
        }
    }

    fn unserve(&mut self, host: Host) {
        if let Some(open) = self.sessions.get_mut(&host) {
            *open -= 1;
            if *open > 0 {
                return;
            }
            self.sessions.remove(&host);
        }
        for id in self.serves.remove(&host).into_iter().flatten() {
            if let Some(count) = self.servers.get_mut(&id) {
                *count -= 1;
                if *count == 0 {
                    self.servers.remove(&id);
                }
            }
        }
    }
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
    relate(named, answered);
}

/// [`record`] for a caller that still holds the answer it wrote or read.
pub(super) fn record_answer(named: &[String], answer: &Value) {
    if !named.is_empty() {
        relate(named, handles_named(answer));
    }
}

fn relate(named: &[String], answered: Vec<String>) {
    let mut graph = graph().lock();
    for user in answered
        .iter()
        .filter(|id| !named.contains(id))
        .chain(if named.len() > 1 { named } else { &[] })
    {
        for used in named {
            graph.relate(user, used);
        }
    }
}

/// The handle `id` is closed: it uses nothing any more, and nothing uses it unless a session still
/// serves it (the object behind it then lives on in the objects that use it).
pub(super) fn forget(id: &str) {
    graph().lock().forget(id);
}

/// A spawned call that names `named`, on the session `host`: each of its streams uses the other handles
/// it names and nothing uses a stream (a later call that names one of those does not wait on this run),
/// and the session serves the streams.
pub(super) fn spawned(host: Host, named: Vec<String>) {
    let (streams, others): (Vec<_>, Vec<_>) = named
        .into_iter()
        .partition(|id| id.starts_with(super::stream::STREAM_HANDLE_PREFIX));
    if !others.is_empty() {
        let mut graph = graph().lock();
        for stream in &streams {
            for used in &others {
                graph.relate(stream, used);
            }
        }
    }
    serves(host, streams);
}

/// The session `host` serves the callbacks of the handles `ids` (a retained session: the handle it
/// opened; a spawned call: the streams its request names, which may be none). One [`served`] ends it.
pub(super) fn serves(host: Host, ids: Vec<String>) {
    graph().lock().serve(host, ids);
}

/// The streams the sessions `hosts` serve; none when the graph stays locked for `wait`.
pub(super) fn streams_within(hosts: &[Host], wait: std::time::Duration) -> Vec<String> {
    let Some(graph) = graph().try_lock_for(wait) else {
        return Vec::new();
    };
    let served = hosts.iter().filter_map(|host| graph.serves.get(host));
    served
        .flatten()
        .filter(|id| id.starts_with(super::stream::STREAM_HANDLE_PREFIX))
        .cloned()
        .collect()
}

/// A session of `host` is over; what the host serves is forgotten with its last one.
pub(super) fn served(host: Host) {
    graph().lock().unserve(host);
}

/// Whether a call that names `named` can reach a handle the session `host` serves.
pub(super) fn needed<'a>(named: impl IntoIterator<Item = &'a String>, host: Host) -> bool {
    let graph = graph().lock();
    let Some(serves) = graph.serves.get(&host) else {
        return false;
    };
    let mut seen: HashSet<&str> = named.into_iter().map(String::as_str).collect();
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

    /// A streamed run reaches the store it names; the store does not reach the run, and the closed
    /// stream is in no set.
    #[test]
    fn a_streamed_run_uses_its_store_and_nothing_uses_the_run() {
        let id = |name: &str| format!("uses_test_stream_{name}");
        let stream = format!("{}uses_test", super::super::stream::STREAM_HANDLE_PREFIX);
        let (call, store_host) = ((5, 6), (7, 8));
        serves(store_host, vec![id("store")]);
        spawned(call, vec![id("store"), stream.clone()]);
        assert!(!needed(&[id("store")], call));
        assert!(needed(std::slice::from_ref(&stream), store_host));
        served(call);
        forget(&stream);
        let graph = graph().lock();
        assert!(!graph.uses.contains_key(&stream));
        assert!(graph.uses.values().all(|used| !used.contains(&stream)));
        assert!(graph
            .serves
            .values()
            .all(|served| !served.contains(&stream)));
        drop(graph);
        served(store_host);
    }

    /// A host may use the `user_data` of a call that is ending for its next one: the end of the first takes nothing from
    /// the second.
    #[test]
    fn the_end_of_a_session_leaves_the_next_one_of_its_host() {
        let host = (5, 6);
        let stream =
            |name: &str| format!("{}uses_{name}", super::super::stream::STREAM_HANDLE_PREFIX);
        spawned(host, vec![stream("first")]);
        spawned(host, vec![stream("second")]);
        served(host);
        assert!(needed(&[stream("second")], host));
        // A call that names no stream is a session too.
        spawned(host, Vec::new());
        served(host);
        assert!(needed(&[stream("second")], host));
        served(host);
        assert!(!needed(&[stream("second")], host));
        assert!(!graph().lock().serves.contains_key(&host));
    }

    /// Both ends of every relation agree after any order of relating, serving and forgetting.
    #[test]
    fn the_two_ends_of_every_relation_agree() {
        let mut graph = Graph::default();
        let id = |n: u64| format!("h{n}");
        let mut state = 7_u64;
        let mut next = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        for _ in 0..20_000 {
            let (a, b) = (id(next(40)), id(next(40)));
            let host = (next(5) as usize, 0);
            match next(6) {
                0..=2 => graph.relate(&a, &b),
                3 => graph.serve(host, vec![a, b]),
                4 => graph.unserve(host),
                _ => {
                    graph.forget(&a);
                    assert!(!graph.uses.contains_key(&a));
                    assert!(graph.servers.contains_key(&a) || !graph.used_by.contains_key(&a));
                }
            }
        }
        let pairs = |map: &HashMap<String, HashSet<String>>| -> HashSet<(String, String)> {
            assert!(map.values().all(|related| !related.is_empty()));
            map.iter()
                .flat_map(|(from, to)| to.iter().map(|to| (from.clone(), to.clone())))
                .collect()
        };
        let turned = pairs(&graph.used_by).into_iter().map(|(a, b)| (b, a));
        assert_eq!(pairs(&graph.uses), turned.collect());
        let mut servers: HashMap<String, usize> = HashMap::new();
        for id in graph.serves.values().flatten() {
            *servers.entry(id.clone()).or_default() += 1;
        }
        assert_eq!(graph.servers, servers);
    }

    /// Closing a handle costs what it is related to: with a walk of the whole table per close, this many handles take minutes.
    #[test]
    fn closing_many_handles_does_not_walk_the_table_each_time() {
        let mut graph = Graph::default();
        let handles: Vec<String> = (0..60_000).map(|n| format!("h{n}")).collect();
        for pair in handles.chunks(2) {
            graph.relate(&pair[0], &pair[1]);
            graph.relate(&pair[1], &pair[0]);
        }
        let started = std::time::Instant::now();
        for handle in &handles {
            graph.forget(handle);
        }
        assert!(graph.uses.is_empty() && graph.used_by.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    /// An open that answers no new handle is counted like any other: its closed notice takes no count of another session.
    #[test]
    fn a_session_that_serves_no_handle_gives_back_only_its_own_count() {
        let (host, stream) = ((71, 72), "uses_test_counted".to_owned());
        serves(host, vec![stream.clone()]);
        serves(host, Vec::new());
        served(host);
        assert!(needed(std::slice::from_ref(&stream), host));
        served(host);
        assert!(!needed(&[stream], host));
    }

    /// A handle released while pinned is forgotten when its last pin drops and it closes.
    #[test]
    fn a_handle_that_closes_leaves_every_set() {
        let invoke = |op: &str, payload: Value| -> Value {
            serde_json::from_str(&super::super::ish_invoke_json(op, &payload.to_string())).unwrap()
        };
        let created = invoke("context.create", serde_json::json!({}));
        let handle = created["data"]["handle"].as_str().unwrap().to_owned();
        let user = "uses_test_close_user".to_owned();
        record(&[user.clone(), handle.clone()], "");
        let pins = super::super::handles::Pins::of(&serde_json::json!({"context_handle": handle}));
        invoke("handle.release", serde_json::json!({"handle": handle}));
        assert!(graph().lock().uses[&user].contains(&handle));
        drop(pins);
        let graph = graph().lock();
        assert!(!graph.uses.contains_key(&handle));
        assert!(graph.uses.values().all(|used| !used.contains(&handle)));
    }
}

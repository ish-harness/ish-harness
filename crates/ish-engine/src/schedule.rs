//! Concurrent tool execution with a per-path barrier (plan A.6).
//!
//! The calls of one reply are classified; each call waits only for the earlier
//! calls it conflicts with. Results are stored by call index and committed to
//! the history by the caller in the model's call order.
//!
//! * `Exclusive` calls (`bash`, `write`, `edit`, `delete`, any tool that is not
//!   declared parallel-safe) wait for every earlier call and every later call
//!   waits for them, also while they wait for an answer of the user.
//! * `Free` calls (parallel-safe, no path) run together, also several calls to
//!   the same tool.
//! * `Path` calls (`read`, a search with a path, an app's own tool that is
//!   declared parallel-safe and has a `path`) keep their call order against
//!   another call on the same path when either of them changes it; the others
//!   run together.

use futures::stream::{FuturesUnordered, StreamExt};
use std::future::Future;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallClass {
    Exclusive,
    Free,
    Path { path: String, mutates: bool },
}

/// Lexical path normalisation: collapse `.`, empty parts and `..` where they
/// can be resolved without the file system.
pub fn normalize_path(path: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let absolute = path.starts_with('/');
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..".into());
                }
            }
            other => parts.push(other.to_string()),
        }
    }
    if absolute {
        parts.insert(0, "/".into());
    }
    parts
}

fn related(a: &[String], b: &[String]) -> bool {
    let n = a.len().min(b.len());
    a[..n] == b[..n]
}

/// For each call, the earlier calls it must wait for.
pub fn dependencies(classes: &[CallClass]) -> Vec<Vec<usize>> {
    let normalized: Vec<Option<Vec<String>>> = classes
        .iter()
        .map(|c| match c {
            CallClass::Path { path, .. } => Some(normalize_path(path)),
            _ => None,
        })
        .collect();
    let mut deps = Vec::with_capacity(classes.len());
    let mut last_exclusive: Option<usize> = None;
    for (i, class) in classes.iter().enumerate() {
        let mut d: Vec<usize> = Vec::new();
        match class {
            CallClass::Exclusive => d.extend(0..i),
            CallClass::Free => d.extend(last_exclusive),
            CallClass::Path { mutates, .. } => {
                d.extend(last_exclusive);
                let mine = normalized[i].as_ref().expect("path call");
                for j in 0..i {
                    if let (CallClass::Path { mutates: other, .. }, Some(theirs)) =
                        (&classes[j], normalized[j].as_ref())
                    {
                        if (*mutates || *other) && related(mine, theirs) {
                            d.push(j);
                        }
                    }
                }
            }
        }
        d.sort_unstable();
        d.dedup();
        if matches!(class, CallClass::Exclusive) {
            last_exclusive = Some(i);
        }
        deps.push(d);
    }
    deps
}

/// Calls of one reply that run at the same time at most: each may hold a thread, a connection and
/// its own share of memory, and a reply may hold any number of calls.
const MAX_RUNNING: usize = 32;

/// Run `exec(i)` for every call, starting a call as soon as its dependencies
/// have finished and fewer than [`MAX_RUNNING`] run. `on_start(i)` runs synchronously when call `i` is started and
/// `on_end(i, &result)` when it finishes (completion order); both start before
/// any of two independent calls ends. Returns the results by call index.
pub async fn run_scheduled<T, F, Fut>(
    classes: &[CallClass],
    mut on_start: impl FnMut(usize),
    mut on_end: impl FnMut(usize, &T),
    exec: F,
) -> Vec<T>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = T>,
{
    let deps = dependencies(classes);
    let n = classes.len();
    let mut results: Vec<Option<T>> = (0..n).map(|_| None).collect();
    let mut done = vec![false; n];
    let mut started = vec![false; n];
    let mut running = FuturesUnordered::new();
    let mut finished = 0;
    while finished < n {
        for i in 0..n {
            if running.len() < MAX_RUNNING && !started[i] && deps[i].iter().all(|&j| done[j]) {
                started[i] = true;
                on_start(i);
                let fut = exec(i);
                running.push(async move { (i, fut.await) });
            }
        }
        let Some((i, value)) = running.next().await else {
            break;
        };
        on_end(i, &value);
        results[i] = Some(value);
        done[i] = true;
        finished += 1;
    }
    results
        .into_iter()
        .map(|r| r.expect("every call ran"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn path(p: &str, mutates: bool) -> CallClass {
        CallClass::Path {
            path: p.into(),
            mutates,
        }
    }

    fn deps(classes: &[CallClass]) -> Vec<Vec<usize>> {
        dependencies(classes)
    }

    #[tokio::test]
    async fn a_reply_of_many_calls_runs_a_bounded_number_at_once() {
        let running = std::cell::Cell::new(0);
        let most = std::cell::Cell::new(0);
        let results = run_scheduled(
            &vec![CallClass::Free; 100],
            |_| {},
            |_, _| {},
            |i| {
                let (running, most) = (&running, &most);
                async move {
                    running.set(running.get() + 1);
                    most.set(most.get().max(running.get()));
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }
                    running.set(running.get() - 1);
                    i
                }
            },
        )
        .await;
        assert_eq!(results, (0..100).collect::<Vec<_>>());
        assert_eq!(most.get(), MAX_RUNNING);
    }

    #[test]
    fn dependency_rules() {
        use CallClass::*;
        let none: Vec<usize> = vec![];
        // write(X), edit(X): the edit waits for the write.
        assert_eq!(
            deps(&[path("a", true), path("a", true)]),
            vec![none.clone(), vec![0]]
        );
        // read(X), edit(X), read(X): 1 waits for 0; 2 waits for 1 (and 0).
        assert_eq!(
            deps(&[path("x", false), path("x", true), path("x", false)]),
            vec![none.clone(), vec![0], vec![1]]
        );
        // two reads of one path: together.
        assert_eq!(
            deps(&[path("x", false), path("x", false)]),
            vec![none.clone(), none.clone()]
        );
        // different paths: together, even when one changes.
        assert_eq!(
            deps(&[path("x", true), path("y", true), path("./x/../z", false)]),
            vec![none.clone(), none.clone(), none.clone()]
        );
        // a directory and a file inside it conflict when one changes.
        assert_eq!(
            deps(&[path("src", true), path("src/a.rs", false)]),
            vec![none.clone(), vec![0]]
        );
        // two exclusives are sequential; a free call after them waits.
        assert_eq!(
            deps(&[Exclusive, Free, Exclusive, Free]),
            vec![none.clone(), vec![0], vec![0, 1], vec![2]]
        );
        assert_eq!(
            deps(&[Free, Free, Free]),
            vec![none.clone(), none.clone(), none.clone()]
        );
    }

    #[tokio::test]
    async fn read_edit_read_run_in_order_and_the_second_read_sees_the_edit() {
        let classes = [path("f", false), path("f", true), path("f", false)];
        let file = Arc::new(Mutex::new(String::from("old")));
        let out = run_scheduled(
            &classes,
            |_| {},
            |_, _| {},
            |i| {
                let file = file.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(10 * (3 - i as u64))).await;
                    match i {
                        1 => {
                            *file.lock().unwrap() = "new".into();
                            "edited".to_string()
                        }
                        _ => file.lock().unwrap().clone(),
                    }
                }
            },
        )
        .await;
        assert_eq!(out, vec!["old", "edited", "new"]);
    }

    #[tokio::test]
    async fn independent_calls_overlap_and_start_before_any_ends() {
        let classes = [CallClass::Free, CallClass::Free];
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let l1 = log.clone();
        let l2 = log.clone();
        let t = Instant::now();
        let out = run_scheduled(
            &classes,
            move |i| l1.lock().unwrap().push(format!("start{i}")),
            move |i, _| l2.lock().unwrap().push(format!("end{i}")),
            |i| async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                i
            },
        )
        .await;
        assert_eq!(out, vec![0, 1]); // results by call order, not completion order
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        let log = log.lock().unwrap();
        assert_eq!(log[0..2], ["start0", "start1"]);
    }

    #[tokio::test]
    async fn exclusive_calls_run_one_after_another_in_call_order() {
        let classes = [CallClass::Exclusive, CallClass::Exclusive, CallClass::Free];
        let order = Arc::new(Mutex::new(Vec::<usize>::new()));
        let o = order.clone();
        let out = run_scheduled(
            &classes,
            |_| {},
            |_, _| {},
            move |i| {
                let o = o.clone();
                async move {
                    // the first call is slower; it must still finish first
                    tokio::time::sleep(Duration::from_millis(if i == 0 { 60 } else { 1 })).await;
                    o.lock().unwrap().push(i);
                    i
                }
            },
        )
        .await;
        assert_eq!(out, vec![0, 1, 2]);
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn same_tool_free_calls_with_different_results_keep_their_own_result() {
        let classes = [CallClass::Free, CallClass::Free, CallClass::Free];
        let out = run_scheduled(
            &classes,
            |_| {},
            |_, _| {},
            |i| async move {
                tokio::time::sleep(Duration::from_millis(30 - 10 * i as u64)).await;
                format!("result-{i}")
            },
        )
        .await;
        assert_eq!(out, vec!["result-0", "result-1", "result-2"]);
    }
}

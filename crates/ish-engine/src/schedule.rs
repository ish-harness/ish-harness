//! Concurrent tool execution with a per-path barrier.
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

use crate::session::SessionFiles;
use futures::stream::{FuturesUnordered, StreamExt};
use ish_data_plane::tool_backend::ToolBackend;
use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallClass {
    Exclusive,
    Free,
    Path { path: String, mutates: bool },
}

/// The text two calls on one file are told apart by. A tool with a path rule of its own says which
/// file `path` names; else a relative path is one below `folder`, the folder the session works in.
pub(crate) fn path_in_session(
    tool: &dyn ToolBackend,
    files: &SessionFiles,
    folder: Option<&Path>,
    path: &str,
) -> String {
    if let SessionFiles::Sandbox(sandbox) = files {
        if !path.starts_with('/') {
            return format!("{}/{path}", sandbox.working_dir());
        }
    }
    if let Some(Ok(named)) = tool.delegable_path(path) {
        return named.to_string_lossy().into_owned();
    }
    match folder {
        Some(folder) => folder.join(path).to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

/// Lexical path normalisation: collapse `.`, empty parts and `..` where they
/// can be resolved without the file system. On Windows `\` separates as `/` does; where file
/// systems usually ignore case (Windows, macOS) so does the comparison, which at worst makes two
/// calls wait that need not.
pub fn normalize_path(path: &str) -> Vec<String> {
    let mut path = std::borrow::Cow::Borrowed(path);
    if cfg!(windows) {
        path = path.replace('\\', "/").into();
    }
    if cfg!(any(windows, target_os = "macos")) {
        path = path.to_lowercase().into();
    }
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

/// What happened next to the calls of a reply.
pub(crate) enum Step<T> {
    /// The call is about to run: none of it has run yet.
    Started(usize),
    Ended(usize, T),
}

/// The running calls of one reply. `exec(i)` is the work of call `i`; it starts as soon as the calls it waits for have
/// ended and fewer than [`MAX_RUNNING`] run. The work goes on only while [`Self::next`] or [`Self::beside`] is awaited.
pub(crate) struct Schedule<F, Fut: Future> {
    exec: F,
    deps: Vec<Vec<usize>>,
    started: Vec<bool>,
    done: Vec<bool>,
    running: FuturesUnordered<Call<Fut>>,
    /// Calls that ended during [`Self::beside`], for [`Self::next`] to tell.
    ended: VecDeque<(usize, Fut::Output)>,
    stopped: bool,
}

struct Call<Fut> {
    index: usize,
    work: Pin<Box<Fut>>,
}

impl<Fut: Future> Future for Call<Fut> {
    type Output = (usize, Fut::Output);

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let index = self.index;
        self.work.as_mut().poll(context).map(|value| (index, value))
    }
}

impl<F, Fut> Schedule<F, Fut>
where
    F: Fn(usize) -> Fut,
    Fut: Future,
{
    pub fn new(classes: &[CallClass], exec: F) -> Self {
        Self {
            exec,
            deps: dependencies(classes),
            started: vec![false; classes.len()],
            done: vec![false; classes.len()],
            running: FuturesUnordered::new(),
            ended: VecDeque::new(),
            stopped: false,
        }
    }

    /// No further call starts; those that run go on.
    pub fn stop_starting(&mut self) {
        self.stopped = true;
    }

    /// Every call that can start is told as started before one is told as ended. `None`: nothing runs and nothing starts
    /// any more.
    pub async fn next(&mut self) -> Option<Step<Fut::Output>> {
        if let Some(index) = self.startable() {
            self.started[index] = true;
            let work = Box::pin((self.exec)(index));
            self.running.push(Call { index, work });
            return Some(Step::Started(index));
        }
        let (index, value) = match self.ended.pop_front() {
            Some(ended) => ended,
            None => self.running.next().await?,
        };
        self.done[index] = true;
        Some(Step::Ended(index, value))
    }

    fn startable(&self) -> Option<usize> {
        if self.stopped || self.running.len() >= MAX_RUNNING {
            return None;
        }
        let ready = |i: usize| self.deps[i].iter().all(|&j| self.done[j]);
        (0..self.deps.len()).find(|&i| !self.started[i] && ready(i))
    }

    /// `work` of the caller, while the calls that run go on.
    pub async fn beside<O>(&mut self, work: impl Future<Output = O>) -> O {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                biased;
                done = &mut work => return done,
                Some(ended) = self.running.next() => self.ended.push_back(ended),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every call, run to its end; the results by call index.
    async fn run_scheduled<T, F, Fut>(
        classes: &[CallClass],
        mut on_start: impl FnMut(usize),
        mut on_end: impl FnMut(usize, &T),
        exec: F,
    ) -> Vec<T>
    where
        F: Fn(usize) -> Fut,
        Fut: Future<Output = T>,
    {
        let mut results: Vec<Option<T>> = classes.iter().map(|_| None).collect();
        let mut schedule = Schedule::new(classes, exec);
        while let Some(step) = schedule.next().await {
            match step {
                Step::Started(i) => on_start(i),
                Step::Ended(i, value) => {
                    on_end(i, &value);
                    results[i] = Some(value);
                }
            }
        }
        let results = results.into_iter();
        results.map(|r| r.expect("every call ran")).collect()
    }

    /// What the caller does between two steps may wait for a call that runs.
    #[tokio::test]
    async fn the_running_calls_go_on_beside_the_callers_work() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let send = std::cell::RefCell::new(Some(send));
        let mut schedule = Schedule::new(&[CallClass::Free, CallClass::Exclusive], |i| {
            let send = send.borrow_mut().take();
            async move {
                if let Some(send) = send {
                    send.send(i).unwrap();
                }
                i
            }
        });
        assert!(matches!(schedule.next().await, Some(Step::Started(0))));
        assert_eq!(schedule.beside(receive).await, Ok(0));
        schedule.stop_starting();
        assert!(matches!(schedule.next().await, Some(Step::Ended(0, 0))));
        assert!(schedule.next().await.is_none(), "the second never starts");
    }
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

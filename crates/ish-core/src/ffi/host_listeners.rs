//! Cancellation subscriptions for host bindings. Callbacks are owned by the host
//! or by this registry when the host is Rust.

use super::c_api::INTERRUPT_CHECK_MS;
use super::IshCancellationToken;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Subscription ids are never reused, so a host that keeps callables by id never sees one twice.
static NEXT_SUBSCRIPTION: AtomicU64 = AtomicU64::new(1);

fn next_subscription() -> u64 {
    NEXT_SUBSCRIPTION.fetch_add(1, Ordering::Relaxed)
}

/// A cancellation token's ordered subscriptions.
pub struct HostListeners<T> {
    /// The token itself, held so that it is still observed (its parent's cancellation too) after the host
    /// released its id.
    token: CancellationToken,
    state: Mutex<Subscriptions<T>>,
}

struct Subscriptions<T> {
    fired: bool,
    entries: BTreeMap<u64, T>,
}

impl<T> HostListeners<T> {
    pub fn new(token: u64) -> Self {
        Self {
            token: super::c_api::token_by_id(token)
                .map(|token| token.token.clone())
                .unwrap_or_default(),
            state: Mutex::new(Subscriptions {
                fired: false,
                entries: BTreeMap::new(),
            }),
        }
    }

    /// Returns the subscription id, or the callback when it must run immediately.
    pub fn subscribe(&self, callback: T) -> Result<u64, T> {
        let mut state = self.state.lock();
        if state.fired || self.token.is_cancelled() {
            return Err(callback);
        }
        let id = next_subscription();
        state.entries.insert(id, callback);
        Ok(id)
    }

    pub fn remove(&self, id: u64) {
        // Dropped after the lock is released: a callback's captures may call back in as they drop.
        let removed = self.state.lock().entries.remove(&id);
        drop(removed);
    }

    /// Cancels the token and takes the callbacks, in subscription order.
    pub fn cancel(&self) -> Vec<T> {
        self.take_entries().into_values().collect()
    }

    fn take_entries(&self) -> BTreeMap<u64, T> {
        self.token.cancel();
        let mut state = self.state.lock();
        state.fired = true;
        std::mem::take(&mut state.entries)
    }

    /// Discards subscriptions when a request finishes without cancellation.
    pub fn retire(&self) {
        // As in `remove`: no callback is dropped under the lock.
        let removed = std::mem::take(&mut self.state.lock().entries);
        drop(removed);
    }

    /// Waits for a cancellation delivered through this registry.
    pub fn wait(&self, limit: Duration) -> bool {
        wait_for(self.token.clone(), limit)
    }
}

/// Blocks on the token itself, with no runtime: it works in a forked process too, which has none of the
/// runtime's threads. The wait is a condition variable, not thread parking, which traps after a fork on macOS.
fn wait_for(token: CancellationToken, limit: Duration) -> bool {
    #[derive(Default)]
    struct Signal {
        woken: Mutex<bool>,
        changed: parking_lot::Condvar,
    }
    impl std::task::Wake for Signal {
        fn wake(self: Arc<Self>) {
            *self.woken.lock() = true;
            self.changed.notify_one();
        }
    }
    let signal = Arc::new(Signal::default());
    let waker = std::task::Waker::from(Arc::clone(&signal));
    let mut context = std::task::Context::from_waker(&waker);
    let mut cancelled = std::pin::pin!(token.cancelled());
    let until = Instant::now().checked_add(limit);
    loop {
        if cancelled.as_mut().poll(&mut context).is_ready() {
            return true;
        }
        let left = until.map_or(limit, |until| {
            until.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            return false;
        }
        let mut woken = signal.woken.lock();
        if !*woken {
            signal.changed.wait_for(&mut woken, left);
        }
        *woken = false;
    }
}

/// The cells of the hosts whose callbacks cannot cross the ABI.
///
/// A host disposes a cell when its request ends or its object is collected, and Rust cannot tell which: the
/// object may still be in use. A disposed cell therefore still answers, and keeps nothing but whether it was
/// cancelled, so memory does not grow with the number of requests.
#[derive(Default)]
struct Cells {
    next: AtomicU64,
    state: Mutex<CellsState>,
}

#[derive(Default)]
struct CellsState {
    live: HashMap<u64, Arc<HostListeners<()>>>,
    /// The token of each live cell by the id the host knows it under, and the cell. A host releases that id when
    /// the request ends; while somebody keeps the cancellation (its cell lives) the id still names the token.
    kept: HashMap<u64, (u64, Arc<IshCancellationToken>)>,
    /// The disposed cells that were cancelled.
    cancelled: IdRanges,
    /// The token of each cell somebody waits on, and how many do: a `cancel` that arrives after the cell
    /// was disposed wakes them through it.
    waiting: HashMap<u64, (CancellationToken, usize)>,
    /// A host that sent `retire` has dropped its table of callbacks: it can register nothing more on a
    /// disposed cell.
    host_retires: bool,
}

/// Ids kept as inclusive ranges, first to last, so neighbours cost one entry.
#[derive(Default)]
struct IdRanges(BTreeMap<u64, u64>);

impl IdRanges {
    fn contains(&self, id: u64) -> bool {
        self.0
            .range(..=id)
            .next_back()
            .is_some_and(|(_, last)| *last >= id)
    }

    fn insert(&mut self, id: u64) {
        if self.contains(id) {
            return;
        }
        let first = match self.0.range(..id).next_back() {
            Some((first, last)) if *last + 1 == id => *first,
            _ => id,
        };
        let last = self.0.remove(&(id + 1)).unwrap_or(id);
        self.0.insert(first, last);
    }
}

fn wait_milliseconds(command: &Value) -> Result<u64, String> {
    Ok(command["milliseconds"]
        .as_u64()
        .ok_or("missing wait duration")?)
}

impl Cells {
    fn command(&self, command: Value) -> Result<Value, String> {
        let action = command["action"].as_str().ok_or("missing action")?;
        if action == "new" {
            let token = command["token"].as_u64().ok_or("missing token")?;
            let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            let cell = Arc::new(HostListeners::new(token));
            let held = super::c_api::token_by_id(token).ok();
            let mut state = self.state.lock();
            state.live.insert(id, cell);
            if let Some(held) = held {
                state.kept.insert(token, (id, held));
            }
            return Ok(json!({"id": id}));
        }
        // A wait with no list is nothing that can be cancelled: it lasts its limit.
        if action == "wait" && command["id"].is_null() {
            let limit = Duration::from_millis(wait_milliseconds(&command)?);
            return Ok(Value::Bool(wait_for(CancellationToken::new(), limit)));
        }
        let id = command["id"].as_u64().ok_or("missing listener cell")?;
        let issued = id != 0 && id <= self.next.load(Ordering::Relaxed);
        // A cancellation notice for a cell that never was is nothing to do.
        if !issued && action == "cancel" {
            return Ok(json!({"subscriptions": []}));
        }
        if !issued {
            return Err("unknown listener cell".into());
        }
        match action {
            "add" if command["async_void"] == true => {
                Err(super::host_argument_checks::async_void("cancel"))
            }
            "add" => self.add(id),
            "remove" => {
                let subscription = command["subscription"]
                    .as_u64()
                    .ok_or("missing subscription")?;
                if let Some(cell) = self.state.lock().live.get(&id) {
                    cell.remove(subscription);
                }
                Ok(Value::Null)
            }
            "cancel" => Ok(json!({"subscriptions": self.cancel(id)})),
            "wait" => {
                let limit = Duration::from_millis(wait_milliseconds(&command)?);
                Ok(Value::Bool(self.wait(id, limit)))
            }
            "wait_slice" => self.wait_slice(id, &command),
            "retire" => {
                let mut state = self.state.lock();
                state.host_retires = true;
                if let Some(cell) = state.live.get(&id) {
                    cell.retire();
                }
                Ok(Value::Null)
            }
            "dispose" => {
                let mut state = self.state.lock();
                state.kept.retain(|_, (cell, _)| *cell != id);
                if let Some(cell) = state.live.remove(&id) {
                    if cell.token.is_cancelled() {
                        state.cancelled.insert(id);
                    }
                }
                Ok(Value::Null)
            }
            _ => Err("unknown listener action".into()),
        }
    }

    /// A null subscription tells the host to run its callback now.
    fn add(&self, id: u64) -> Result<Value, String> {
        let state = self.state.lock();
        let subscription = match state.live.get(&id) {
            Some(cell) => cell.subscribe(()).ok(),
            None if state.cancelled.contains(id) => None,
            // The host treats a refusal as a registration that never runs; an id would have no table to go in.
            None if state.host_retires => return Err("retired listener cell".into()),
            // Inert: nothing is kept for a disposed cell, so this callback is never run.
            None => Some(next_subscription()),
        };
        Ok(json!({ "subscription": subscription }))
    }

    /// The subscriptions whose callbacks the host runs now.
    fn cancel(&self, id: u64) -> Vec<u64> {
        let mut state = self.state.lock();
        if let Some(cell) = state.live.get(&id) {
            return cell.take_entries().into_keys().collect();
        }
        state.cancelled.insert(id);
        if let Some((token, _)) = state.waiting.get(&id) {
            token.cancel();
        }
        Vec::new()
    }

    /// One slice of a wait, for a host whose runtime delivers an interrupt only between native calls. The
    /// first call gives `milliseconds`; while the answer is not `done` the host calls again with the
    /// members of `next`. Rust decides how long a slice is and when the wait is over.
    fn wait_slice(&self, id: u64, command: &Value) -> Result<Value, String> {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let epoch = EPOCH.get_or_init(Instant::now);
        let now = || u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        let started = now();
        let deadline = match command["deadline"].as_u64() {
            Some(deadline) => deadline,
            None => started.saturating_add(
                command["milliseconds"]
                    .as_u64()
                    .ok_or("missing wait duration")?,
            ),
        };
        let slice = deadline.saturating_sub(started).min(INTERRUPT_CHECK_MS);
        let cancelled = self.wait(id, Duration::from_millis(slice));
        Ok(if cancelled || now() >= deadline {
            json!({"done": true, "cancelled": cancelled})
        } else {
            json!({"done": false, "next": {"deadline": deadline}})
        })
    }

    fn wait(&self, id: u64, limit: Duration) -> bool {
        let token = {
            let mut state = self.state.lock();
            if state.cancelled.contains(id) {
                return true;
            }
            let live = state.live.get(&id).map(|cell| cell.token.clone());
            let entry = state
                .waiting
                .entry(id)
                .or_insert_with(|| (live.unwrap_or_default(), 0));
            entry.1 += 1;
            entry.0.clone()
        };
        let cancelled = wait_for(token, limit);
        let mut state = self.state.lock();
        if let Some(entry) = state.waiting.get_mut(&id) {
            entry.1 -= 1;
            if entry.1 == 0 {
                state.waiting.remove(&id);
            }
        }
        cancelled
    }
}

/// A numeric binding for hosts whose callbacks cannot cross the ABI. The host keeps the callable for each
/// subscription id.
pub(super) fn listener_command(command: Value) -> Result<Value, String> {
    cells().command(command)
}

fn cells() -> &'static Cells {
    static CELLS: OnceLock<Cells> = OnceLock::new();
    CELLS.get_or_init(Default::default)
}

/// The token of a released id whose cancellation is still kept.
pub(super) fn kept_token(token: u64) -> Option<Arc<IshCancellationToken>> {
    let state = cells().state.lock();
    state.kept.get(&token).map(|(_, held)| Arc::clone(held))
}

#[cfg(test)]
mod tests {
    use super::{listener_command, Cells, HostListeners};
    use crate::ffi::c_api::{
        cancellation_child, ish_ffi_cancellation_token_cancel_id,
        ish_ffi_cancellation_token_create, ish_ffi_cancellation_token_release,
    };
    use serde_json::{json, Value};
    use std::time::{Duration, Instant};

    #[test]
    fn cancellation_after_disposal_has_no_callbacks() {
        let token = ish_ffi_cancellation_token_create();
        let cell = listener_command(serde_json::json!({"action": "new", "token": token})).unwrap()
            ["id"]
            .as_u64()
            .unwrap();
        listener_command(serde_json::json!({"action": "add", "id": cell})).unwrap();
        listener_command(serde_json::json!({"action": "dispose", "id": cell})).unwrap();
        assert_eq!(
            listener_command(serde_json::json!({"action": "cancel", "id": cell})).unwrap(),
            serde_json::json!({"subscriptions": []})
        );
        // The disposed cell was cancelled since, so a callback added now runs at once.
        assert_eq!(
            listener_command(serde_json::json!({"action": "add", "id": cell})).unwrap(),
            serde_json::json!({"subscription": null})
        );
        ish_ffi_cancellation_token_release(token);
    }

    #[test]
    fn cancellation_takes_callbacks_once_and_retirement_drops_them() {
        let token = ish_ffi_cancellation_token_create();
        let listeners = HostListeners::new(token);
        let removed = listeners.subscribe(1).unwrap();
        listeners.subscribe(2).unwrap();
        listeners.remove(removed);
        assert_eq!(listeners.cancel(), vec![2]);
        assert_eq!(listeners.subscribe(3), Err(3));
        assert!(listeners.cancel().is_empty());
        ish_ffi_cancellation_token_release(token);
    }
    #[test]
    fn dropping_a_removed_or_retired_callback_may_call_back_in() {
        use std::sync::{mpsc, Arc};

        struct CallsBack(Option<Arc<HostListeners<CallsBack>>>);
        impl Drop for CallsBack {
            fn drop(&mut self) {
                if let Some(listeners) = &self.0 {
                    let _ = listeners.subscribe(CallsBack(None));
                }
            }
        }

        let (done, finished) = mpsc::channel();
        // A thread of its own, so a deadlock fails the test instead of hanging it.
        std::thread::spawn(move || {
            let token = ish_ffi_cancellation_token_create();
            let listeners = Arc::new(HostListeners::new(token));
            let id = listeners
                .subscribe(CallsBack(Some(listeners.clone())))
                .ok()
                .unwrap();
            listeners.remove(id);
            done.send("removed").unwrap();
            listeners
                .subscribe(CallsBack(Some(listeners.clone())))
                .ok()
                .unwrap();
            listeners.retire();
            done.send("retired").unwrap();
            ish_ffi_cancellation_token_release(token);
        });
        for step in ["removed", "retired"] {
            assert_eq!(finished.recv_timeout(Duration::from_secs(10)), Ok(step));
        }
    }

    fn new_cell(cells: &Cells, token: u64) -> u64 {
        cells
            .command(json!({"action": "new", "token": token}))
            .unwrap()["id"]
            .as_u64()
            .unwrap()
    }

    fn send(cells: &Cells, action: &str, id: u64) -> Value {
        cells.command(json!({"action": action, "id": id})).unwrap()
    }

    fn wait(cells: &Cells, id: u64, milliseconds: u64) -> bool {
        cells
            .command(json!({"action": "wait", "id": id, "milliseconds": milliseconds}))
            .unwrap()
            .as_bool()
            .unwrap()
    }

    #[test]
    fn a_wait_with_no_list_lasts_its_limit_and_answers_false() {
        let cells = Cells::default();
        let started = Instant::now();
        let answer = cells
            .command(json!({"action": "wait", "id": null, "milliseconds": 30}))
            .unwrap();
        assert_eq!(answer, Value::Bool(false));
        assert!(started.elapsed() >= Duration::from_millis(30));
    }

    /// Cancels once somebody waits on `id`, so the wait is surely in progress.
    fn when_waited(cells: &Cells, id: u64, cancel: impl FnOnce()) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cells.state.lock().waiting.contains_key(&id) {
            assert!(Instant::now() < deadline, "nothing waits on the cell");
            std::thread::yield_now();
        }
        cancel();
    }

    /// Runs the host's loop over `wait_slice`: the answer, and how many calls it took.
    fn wait_in_slices(cells: &Cells, id: u64, milliseconds: u64) -> (bool, u32) {
        let mut command = json!({"action": "wait_slice", "id": id, "milliseconds": milliseconds});
        for calls in 1.. {
            let called = Instant::now();
            let answer = cells.command(command.clone()).unwrap();
            // Far above a slice, far below the whole wait: a loaded machine does not reach it.
            assert!(called.elapsed() < Duration::from_secs(10));
            if answer["done"].as_bool().unwrap() {
                return (answer["cancelled"].as_bool().unwrap(), calls);
            }
            command = answer["next"].clone();
            command["action"] = json!("wait_slice");
            command["id"] = json!(id);
        }
        unreachable!()
    }

    #[test]
    fn a_wait_in_slices_returns_between_them_and_is_done_only_when_rust_says() {
        let cells = Cells::default();
        let token = ish_ffi_cancellation_token_create();
        let id = new_cell(&cells, token);

        let started = Instant::now();
        let (cancelled, calls) = wait_in_slices(&cells, id, 300);
        assert!(!cancelled && calls > 1);
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(wait_in_slices(&cells, id, 0), (false, 1));

        // A long wait: the first call comes back long before it ends.
        let first = cells
            .command(json!({"action": "wait_slice", "id": id, "milliseconds": 30_000}))
            .unwrap();
        assert_eq!(first["done"], json!(false));
        ish_ffi_cancellation_token_cancel_id(token);
        assert_eq!(wait_in_slices(&cells, id, 60_000), (true, 1));
        ish_ffi_cancellation_token_release(token);
    }

    #[test]
    fn a_disposed_cell_still_registers_removes_and_waits() {
        let cells = Cells::default();
        let token = ish_ffi_cancellation_token_create();
        let id = new_cell(&cells, token);
        let first = send(&cells, "add", id)["subscription"].as_u64().unwrap();
        send(&cells, "dispose", id);
        ish_ffi_cancellation_token_release(token);

        let later = send(&cells, "add", id)["subscription"].as_u64().unwrap();
        assert_ne!(first, later, "a host keeps callables by subscription id");
        cells
            .command(json!({"action": "remove", "id": id, "subscription": later}))
            .unwrap();
        send(&cells, "dispose", id);
        let started = Instant::now();
        assert!(!wait(&cells, id, 100));
        assert!(started.elapsed() >= Duration::from_millis(100));
        std::thread::scope(|scope| {
            scope.spawn(|| when_waited(&cells, id, || drop(send(&cells, "cancel", id))));
            assert!(wait(&cells, id, 30_000));
        });
        assert_eq!(send(&cells, "add", id), json!({"subscription": null}));
        assert!(wait(&cells, id, 30_000));
    }

    #[test]
    fn a_wait_in_progress_when_its_cell_is_disposed_hears_a_later_cancel() {
        let cells = Cells::default();
        let token = ish_ffi_cancellation_token_create();
        let id = new_cell(&cells, token);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                when_waited(&cells, id, || {
                    send(&cells, "dispose", id);
                    ish_ffi_cancellation_token_release(token);
                    send(&cells, "cancel", id);
                })
            });
            assert!(wait(&cells, id, 30_000));
        });
        assert!(cells.state.lock().waiting.is_empty());
    }

    #[test]
    fn a_cell_whose_token_id_is_released_still_waits_and_hears_the_parent() {
        let cells = Cells::default();
        let parent = ish_ffi_cancellation_token_create();
        let child = cancellation_child(parent).unwrap();
        let id = new_cell(&cells, child);
        ish_ffi_cancellation_token_release(child);
        let started = Instant::now();
        assert!(!wait(&cells, id, 100));
        assert!(started.elapsed() >= Duration::from_millis(100));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                when_waited(&cells, id, || {
                    ish_ffi_cancellation_token_cancel_id(parent);
                })
            });
            assert!(wait(&cells, id, 30_000));
        });
        assert_eq!(send(&cells, "add", id), json!({"subscription": null}));
        send(&cells, "dispose", id);
        assert_eq!(send(&cells, "add", id), json!({"subscription": null}));
        assert!(wait(&cells, id, 30_000));
        ish_ffi_cancellation_token_release(parent);
    }

    #[test]
    fn a_host_that_retires_is_never_given_a_subscription_on_a_disposed_cell() {
        let cells = Cells::default();
        let token = ish_ffi_cancellation_token_create();
        let id = new_cell(&cells, token);
        send(&cells, "retire", id);
        send(&cells, "dispose", id);
        assert!(cells.command(json!({"action": "add", "id": id})).is_err());
        assert!(!wait(&cells, id, 1));
        send(&cells, "cancel", id);
        assert_eq!(send(&cells, "add", id), json!({"subscription": null}));
        ish_ffi_cancellation_token_release(token);
    }

    #[test]
    fn disposed_cells_leave_nothing_behind_unless_cancelled() {
        let cells = Cells::default();
        let token = ish_ffi_cancellation_token_create();
        for _ in 0..100 {
            let id = new_cell(&cells, token);
            send(&cells, "add", id);
            send(&cells, "dispose", id);
            assert!(!wait(&cells, id, 0));
        }
        {
            let state = cells.state.lock();
            assert!(state.live.is_empty() && state.waiting.is_empty());
            assert!(state.cancelled.0.is_empty());
        }
        let ids: Vec<u64> = (0..100).map(|_| new_cell(&cells, token)).collect();
        // Out of order, so the ranges have to join from both sides.
        for id in ids.iter().step_by(2).chain(ids.iter().skip(1).step_by(2)) {
            send(&cells, "cancel", *id);
            send(&cells, "dispose", *id);
        }
        assert_eq!(cells.state.lock().cancelled.0.len(), 1);
        assert!(cells.command(json!({"action": "add", "id": 0})).is_err());
        assert!(cells
            .command(json!({"action": "add", "id": 1_000_000}))
            .is_err());
        ish_ffi_cancellation_token_release(token);
    }

    #[test]
    fn wait_observes_parent_cancellation() {
        let parent = ish_ffi_cancellation_token_create();
        let child = cancellation_child(parent).unwrap();
        let listeners = HostListeners::<()>::new(child);
        let cancel = std::thread::spawn(move || {
            crate::ffi::c_api::ish_ffi_cancellation_token_cancel_id(parent);
        });
        assert!(listeners.wait(Duration::from_secs(5)));
        cancel.join().unwrap();
        ish_ffi_cancellation_token_release(child);
        ish_ffi_cancellation_token_release(parent);
    }
}

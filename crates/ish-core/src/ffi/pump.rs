//! Host pumps: a host thread that blocks on a native call while it serves that call's callbacks.
//!
//! A JavaScript host (koffi) can run a callback only on the thread that registered it, and only
//! while that thread is free, so a thread blocked in a native call never receives the callbacks the
//! call makes. A pumped call runs on a Rust thread instead (`ish_ffi_pump_spawn`); its completion
//! requests and notices, the events Rust pulls for it from its agent stream (`agent.stream.*`, the
//! one pull stream of every SDK), and those of any session routed to the pump
//! (`ish_ffi_pump_route`), queue here until the blocked host thread takes them with
//! `ish_ffi_pump_next` and answers each request as usual (`ish_ffi_callback_complete` or
//! `ish_ffi_callback_fail`). The pumped call's final `__ish_done` notice ends the loop.
//!
//! The host's next `ish_ffi_pump_next` acknowledges the stream event it took last: its handler is
//! done. Rust pulls the stream's next event (or its end) only then, so the run settles only after
//! the host handled its last event, and a handler that fails on it (closing the stream with that
//! failure) still decides the run's outcome.

use super::c_api::ish_ffi_spawn_completion;
use super::IshCompletionCallback;
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// One queued notification, and the session it was routed from (re-delivered there if the pump is
/// released before the host took it).
type Item = (Value, Option<(IshCompletionCallback, usize)>);

#[derive(Default)]
struct Queue {
    items: VecDeque<Item>,
    /// An item was queued that the watcher (`ish_ffi_pump_watch`) has not been told of yet.
    unannounced: bool,
    /// The host took a stream event and has not acknowledged it yet (its next `ish_ffi_pump_next`).
    held: bool,
    /// The watcher is calling the host's `notify`, or is about to: set before the lock is dropped for the call.
    telling: bool,
}

#[derive(Default)]
struct Pump {
    queue: Mutex<Queue>,
    /// Signalled when an item is queued, taken or acknowledged, and on release.
    ready: Condvar,
    released: AtomicBool,
    /// The thread that created the pump ended without releasing it (`abandon`): nobody will ever take its items.
    abandoned: AtomicBool,
    /// The calls spawned on the pump so far: each call's notifications carry its number (`"call"`), 1 for the first.
    spawned: AtomicU64,
    /// The threads blocked on another pump that also take from this one.
    takers: AtomicUsize,
    /// The handles the calls spawned on the pump name: what the thread that takes from it waits on (`uses`).
    names: Mutex<Vec<String>>,
}

/// Counts the items queued in any pump and the pumps released: what a thread that waits on two pumps
/// (`ish_ffi_pump_next`) sleeps on.
#[derive(Default)]
struct Changes {
    count: Mutex<u64>,
    changed: Condvar,
}

fn changes() -> &'static Changes {
    static CHANGES: OnceLock<Changes> = OnceLock::new();
    CHANGES.get_or_init(Changes::default)
}

impl Pump {
    fn push(&self, item: Item) {
        let mut queue = self.queue.lock();
        queue.items.push_back(item);
        queue.unannounced = true;
        drop(queue);
        self.queued();
    }

    /// An item was queued: wake the pump's waiter, a waiter on two pumps and the watcher's thread.
    fn queued(&self) {
        self.ready.notify_all();
        *changes().count.lock() += 1;
        changes().changed.notify_all();
    }

    /// Take the next item, if any. A stream event taken is held until the host acknowledges it.
    fn take(&self) -> Option<Value> {
        self.take_item().map(|(item, _)| item)
    }

    fn take_item(&self) -> Option<Item> {
        let mut queue = self.queue.lock();
        let (item, source) = queue.items.pop_front()?;
        // Nothing left to tell the watcher of.
        queue.unannounced &= !queue.items.is_empty();
        queue.held = item.get("event").is_some();
        self.ready.notify_all();
        drop(queue);
        // The host takes a stream event: it is the stream's current event (`agent.stream.event`).
        if let (Some(handle), Some(event)) = (item["stream"].as_str(), item["event"].as_str()) {
            super::stream::take_current(handle, serde_json::from_str(event).ok());
        }
        Some((item, source))
    }

    /// The host handled the stream event it took last.
    fn acknowledge(&self) {
        self.queue.lock().held = false;
        self.ready.notify_all();
    }

    /// Queue `item` unless the pump is released; `false` means the caller must deliver it itself.
    /// The release flag is read under the queue lock, the lock `ish_ffi_pump_release` holds when it sets
    /// it, so an item is either in the queue before the release drains it (and is re-delivered there) or
    /// is refused here: it is never queued behind the drain, where nobody would ever take it.
    fn push_open(&self, item: Item) -> bool {
        let mut queue = self.queue.lock();
        // The host is gone with its thread: its `notify` is never called again, so a request fails here.
        if self.abandoned.load(Ordering::Acquire) {
            drop(queue);
            unserved(item.0["id"].as_u64().unwrap_or_default());
            over(&item);
            return true;
        }
        if self.released.load(Ordering::Acquire) {
            return false;
        }
        queue.items.push_back(item);
        queue.unannounced = true;
        drop(queue);
        self.queued();
        true
    }
}

/// A thread blocked in `ish_ffi_pump_next` that also takes from this pump.
struct Taking<'a>(&'a Pump);

impl<'a> Taking<'a> {
    fn new(pump: &'a Pump) -> Self {
        let _queue = pump.queue.lock();
        pump.takers.fetch_add(1, Ordering::AcqRel);
        Self(pump)
    }
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        let _queue = self.0.queue.lock();
        self.0.takers.fetch_sub(1, Ordering::AcqRel);
        self.0.ready.notify_all();
    }
}

fn raw(item: Value) -> *mut c_char {
    CString::new(item.to_string()).map_or(std::ptr::null_mut(), CString::into_raw)
}

/// Pull the agent stream `handle` for pump `id` one event at a time: the next event (or the end) is
/// pulled only once the host took the previous one and acknowledged it, so the stream's own bounded
/// buffer keeps the back-pressure and the run waits for the handler of its last event.
/// Ends when the stream is done or the pump is released. The thread starts first and pulls once the
/// answer is told (the call was spawned); it ends at once when the answer is dropped. The error
/// when no thread can start.
fn forward_stream(pump: Arc<Pump>, handle: String) -> Result<std::sync::mpsc::Sender<()>, String> {
    let (start, started) = std::sync::mpsc::channel::<()>();
    let forward = move || loop {
        {
            let mut queue = pump.queue.lock();
            while queue.held
                || queue
                    .items
                    .iter()
                    .any(|(item, _)| item.get("event").is_some())
            {
                if pump.released.load(Ordering::Acquire) {
                    return;
                }
                pump.ready.wait(&mut queue);
            }
        }
        if pump.released.load(Ordering::Acquire) {
            return;
        }
        // `next` fails only for a handle that is no longer registered (released or closed and dropped):
        // there is no stream left to end, so `reach_end` would find nothing.
        match super::stream::next(&handle) {
            Ok(Some(event)) => {
                pump.push((json!({"event": event.to_string(), "stream": handle}), None))
            }
            Ok(None) => return super::stream::reach_end(&handle),
            Err(_) => return,
        }
    };
    super::spawn_thread("ish-pump-stream", move || {
        if started.recv().is_ok() {
            forward()
        }
    })?;
    Ok(start)
}

#[derive(Default)]
struct Registry {
    pumps: Mutex<HashMap<u64, Arc<Pump>>>,
    /// Sessions routed to a pump, by (notify function, user data).
    routes: Mutex<HashMap<(usize, usize), u64>>,
    /// The spawned calls whose completion has not ended yet: the user data of each call's notifications
    /// (unique per spawn) -> (its pump, its number on that pump).
    calls: Mutex<HashMap<u64, (u64, u64)>>,
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

fn pump(id: u64) -> Option<Arc<Pump>> {
    registry().pumps.lock().get(&id).cloned()
}

fn text(value: *const c_char) -> String {
    if value.is_null() {
        return String::new();
    }
    // SAFETY: Rust's own callers pass valid NUL-terminated strings.
    unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned()
}

/// Queue a completion notification of a session routed to a pump instead of calling its host
/// `notify`. Returns false when the session is not routed (now), so the sender calls `notify` itself.
///
/// A route that points at a pump that is released (or gone) is stale: it is dropped and the lookup
/// repeats, so a request that raced the release reaches the pump the session was routed to next
/// (a host that blocks again routes the session to a new pump) instead of calling the host's
/// `notify` from the sending thread while that host thread blocks on a pump that never sees it.
/// The loop ends: each pass drops the route it found or finds one re-pointed at a newer pump.
pub(crate) fn routed(
    notify: IshCompletionCallback,
    user: usize,
    id: u64,
    name: &str,
    args: &str,
) -> bool {
    let key = (notify as usize, user);
    loop {
        let Some(target) = registry().routes.lock().get(&key).copied() else {
            return false;
        };
        if let Some(pump) = pump(target) {
            let item = (
                json!({"id": id, "name": name, "args": args, "routed": true, "session": user}),
                Some((notify, user)),
            );
            if pump.push_open(item) {
                return true;
            }
        }
        let mut routes = registry().routes.lock();
        if routes.get(&key) == Some(&target) {
            routes.remove(&key);
        }
    }
}

unsafe extern "C" fn pump_notify(
    id: u64,
    name: *const c_char,
    args: *const c_char,
    user: *mut c_void,
) {
    let key = user as usize as u64;
    let name = text(name);
    // The call's final notice ends it: its entry goes with it.
    let ended = id == 0 && name == "__ish_done";
    let found = {
        let mut calls = registry().calls.lock();
        if ended {
            calls.remove(&key)
        } else {
            calls.get(&key).copied()
        }
    };
    let Some((pump_id, call)) = found else {
        return;
    };
    let item = (
        json!({"id": id, "name": name, "args": text(args), "call": call}),
        None,
    );
    if !pump(pump_id).is_some_and(|pump| pump.push_open(item)) {
        unserved(id);
    }
}

/// A request of a pumped call whose pump is released: the host thread that served the call's callbacks
/// is gone and nobody else can answer, so the request fails now and its call does not wait for it.
fn unserved(id: u64) {
    if id != 0 {
        super::completion::finish(id, Err(UNSERVED.to_owned()));
    }
}

/// The item is refused because its host is gone. The last notice of a routed session (all but a cancel are) ends its route, and the
/// abandoned pump goes with its last one.
fn over((item, source): &Item) {
    let Some((notify, user)) = source else {
        return;
    };
    if item["id"] != 0 || item["name"] == super::completion::CANCEL_NOTICE {
        return;
    }
    let wait = Duration::from_secs(1);
    let registry = registry();
    let target = registry.routes.try_lock_for(wait).and_then(|mut routes| {
        let target = routes.remove(&(*notify as usize, *user))?;
        (!routes.values().any(|other| *other == target)).then_some(target)
    });
    if let (Some(target), Some(mut pumps)) = (target, registry.pumps.try_lock_for(wait)) {
        if pumps
            .get(&target)
            .is_some_and(|pump| pump.abandoned.load(Ordering::Acquire))
        {
            pumps.remove(&target);
        }
    }
}

const UNSERVED: &str = "the host stopped serving this call before it took the request";

/// The pumps a thread created and has not released: they are abandoned when the thread ends.
#[derive(Default)]
struct Owned(HashSet<u64>);

impl Drop for Owned {
    fn drop(&mut self) {
        for id in self.0.drain() {
            // Nothing may unwind out of a thread's teardown.
            let _ = catch_unwind(AssertUnwindSafe(|| abandon(id)));
        }
    }
}

thread_local! {
    static OWNED: RefCell<Owned> = RefCell::default();
}

/// The thread that created pump `id` has ended (a worker the host terminated, which ran no exit
/// handler): the watcher's thread ends, the requests the pump holds fail, and so does every later one
/// of a session routed to it, whose `notify` is not called again. A lock that stays taken is left alone:
/// at process exit Windows ends the threads that may hold it before this runs.
fn abandon(id: u64) {
    let wait = Duration::from_secs(1);
    let registry = registry();
    let Some(pump) = registry
        .pumps
        .try_lock_for(wait)
        .and_then(|pumps| pumps.get(&id).cloned())
    else {
        return;
    };
    let left: Vec<Item> = {
        let Some(mut queue) = pump.queue.try_lock_for(wait) else {
            return;
        };
        pump.abandoned.store(true, Ordering::Release);
        pump.released.store(true, Ordering::Release);
        pump.ready.notify_all();
        queue.items.drain(..).collect()
    };
    left.iter().for_each(over);
    // A pump that sessions are still routed to stays, to refuse their requests.
    let routed = registry
        .routes
        .try_lock_for(wait)
        .is_none_or(|routes| routes.values().any(|target| *target == id));
    if !routed {
        if let Some(mut pumps) = registry.pumps.try_lock_for(wait) {
            pumps.remove(&id);
        }
    }
    for (item, _) in left {
        let id = item["id"].as_u64().unwrap_or_default();
        if id != 0 && super::completion::finish_within(id, Err(UNSERVED.to_owned()), wait).is_none()
        {
            return;
        }
    }
}

/// Create a pump and return its id (never 0). It lives until `ish_ffi_pump_release`, or until the
/// calling thread ends: then its watcher's thread ends and its requests fail, without a call into the host.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_create() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    registry().pumps.lock().insert(id, Arc::default());
    let _ = OWNED.try_with(|owned| owned.borrow_mut().0.insert(id));
    id
}

/// `ish_ffi_spawn_completion` whose notifications queue in pump `pump` instead of reaching a host
/// callback. When `events` is nonzero the payload names an agent stream (`stream_handle`, from
/// `agent.stream.open`): Rust pulls it for the host and queues each event as `{"event"}`, one at a
/// time. Statuses as `ish_ffi_spawn_completion` (4 also when no thread could be started to pull the
/// stream: the call is then not spawned); 3 when `events` is set without a stream handle; 5 for an
/// unknown pump.
///
/// Each call spawned on a pump has a number, 1 for the first, counted on that pump: its notifications
/// carry it as `"call"`, so the host matches the `__ish_done` of the call it waits for by number.
///
/// # Safety
/// `entry` and `payload_json` must be valid NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_pump_spawn(
    pump_id: u64,
    entry: *const c_char,
    payload_json: *const c_char,
    events: u32,
    token_id: u64,
    callback_timeout_ms: u32,
    handlers: u32,
) -> i32 {
    let Some(target) = pump(pump_id) else {
        return 5;
    };
    let stream = if events == 0 {
        None
    } else {
        let payload: Value = serde_json::from_str(&text(payload_json)).unwrap_or(Value::Null);
        match payload.get("stream_handle").and_then(Value::as_str) {
            Some(handle) => Some(handle.to_owned()),
            None => return 3,
        }
    };
    // The thread that pulls the stream starts before the call: a call whose events nobody could
    // pull is never spawned.
    let forward = match stream {
        Some(handle) => match forward_stream(target.clone(), handle) {
            Ok(start) => Some(start),
            Err(_) => return 4,
        },
        None => None,
    };
    // Each spawn's notifications are told apart by the call's number on the pump: the host matches the final
    // `__ish_done` of the call it waits for by that number, never by the shape of the answer.
    static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
    let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
    let call = target.spawned.fetch_add(1, Ordering::AcqRel) + 1;
    let payload = serde_json::from_str(&text(payload_json)).unwrap_or(Value::Null);
    target
        .names
        .lock()
        .extend(super::handles::handles_named(&payload));
    registry().calls.lock().insert(key, (pump_id, call));
    let status = ish_ffi_spawn_completion(
        entry,
        payload_json,
        None,
        Some(pump_notify),
        key as usize as *mut c_void,
        token_id,
        callback_timeout_ms,
        handlers,
    );
    if status != 0 {
        // A call that did not start has no number: the next spawn reuses it.
        registry().calls.lock().remove(&key);
        target.spawned.fetch_sub(1, Ordering::AcqRel);
    }
    if let (0, Some(start)) = (status, forward) {
        let _ = start.send(());
    }
    status
}

/// Route the completion notifications of the session `(notify, user_data)` (a retained session,
/// such as a storage connector) to pump `pump` until the pump is released; pump 0 ends the session's
/// route. Returns 0, or 5 for an unknown pump.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_route(
    pump_id: u64,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
) -> i32 {
    let Some(notify) = notify.filter(|_| pump_id == 0 || pump(pump_id).is_some()) else {
        return 5;
    };
    let key = (notify as usize, user_data as usize);
    let mut routes = registry().routes.lock();
    if pump_id == 0 {
        routes.remove(&key);
    } else {
        routes.insert(key, pump_id);
    }
    0
}

/// Have `notify(0, "__ish_pump", "", user_data)` called after items are queued in pump `pump` (once
/// for those queued since the last call), on a thread of the pump's own, until the pump is released.
/// A host whose one thread serves callbacks only while it is free (JavaScript) routes the sessions any
/// blocking call may need to one such pump: an item reaches either the blocked thread
/// (`ish_ffi_pump_next`) or, through this notice, the free one, which takes until NULL. The sending
/// thread never waits for the host here. Call it once. Returns 0, or 5 for an unknown pump or a NULL
/// `notify`.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_watch(
    pump_id: u64,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
) -> i32 {
    let (Some(pump), Some(notify)) = (pump(pump_id), notify) else {
        return 5;
    };
    let user = user_data as usize;
    // The watcher may still be returning from `notify` when the host that answered it unloads.
    super::pin::pin_callback(notify);
    std::thread::spawn(move || loop {
        {
            let mut queue = pump.queue.lock();
            // A thread blocked on this pump takes what arrives: the host is told only of what none will take.
            while (!queue.unannounced || pump.takers.load(Ordering::Acquire) > 0)
                && !pump.released.load(Ordering::Acquire)
            {
                pump.ready.wait(&mut queue);
            }
            if pump.released.load(Ordering::Acquire) {
                return;
            }
            queue.unannounced = false;
            queue.telling = true;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| {
            super::completion::notify_host(|| unsafe {
                notify(0, c"__ish_pump".as_ptr(), c"".as_ptr(), user as *mut c_void)
            })
        }));
        pump.queue.lock().telling = false;
    });
    0
}

/// Block until pump `pump` or the watched pump `shared` (0: none) has a notification and return it as
/// JSON, those of `pump` first: `{"id","name","args"}` for a completion notification (id 0: a notice
/// such as `__ish_cancel` or the pumped call's `__ish_done`, whose args is its response envelope;
/// `"call"`, the number of the spawned call that sent it, or `"routed": true` with `"session"`, that
/// session's user data, when a session routed to the pump sent it) or `{"event"}` for a stream event.
/// A routed item a thread blocked on `pump` takes from `shared` also has `"needed"`: true when the
/// calls spawned on `pump` can reach a handle that session serves, so they cannot end before it is
/// answered; the host then answers it at once or rejects it (`ish_ffi_callback_reject_async`).
/// Calling it again acknowledges the stream event it returned last (the host handled it): only then
/// does Rust pull the stream's next event or its end. With `pump` 0 it never blocks: it returns the
/// next notification of `shared`, or NULL when there is none. Free the result with `ish_ffi_free`.
/// NULL for an unknown pump, or once `pump` is released.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_next(pump_id: u64, shared_id: u64) -> *mut c_char {
    let shared = pump(shared_id);
    let _taking = shared.as_deref().filter(|_| pump_id != 0).map(Taking::new);
    let also = || shared.as_ref().and_then(|shared| shared.take_item());
    if pump_id == 0 {
        return also().map_or(std::ptr::null_mut(), |(item, _)| raw(item));
    }
    let Some(own) = pump(pump_id) else {
        return std::ptr::null_mut();
    };
    own.acknowledge();
    loop {
        // Read before the queues: an item queued after this is counted, so the wait below does not miss it.
        let seen = *changes().count.lock();
        if let Some(item) = own.take() {
            return raw(item);
        }
        if let Some((mut item, source)) = also() {
            if let Some((notify, user)) = source {
                let needed = super::uses::needed(&own.names.lock(), (notify as usize, user));
                item["needed"] = needed.into();
            }
            return raw(item);
        }
        if own.released.load(Ordering::Acquire) {
            return std::ptr::null_mut();
        }
        let mut count = changes().count.lock();
        while *count == seen {
            changes().changed.wait(&mut count);
        }
    }
}

/// Release pump `pump` and its routes. Notifications of routed sessions it still holds go to
/// their own host `notify`, on this thread; a request of a call spawned on the pump that the host never
/// took fails (nobody can answer it any more). Returns 0; 1 when the pump is released while its watcher
/// (`ish_ffi_pump_watch`) is calling `notify`, so the host must keep that callback registered (after 0 the
/// watcher never calls it again); or 5 for an unknown pump. It does not wait for the watcher.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_release(pump_id: u64) -> i32 {
    let registry = registry();
    let _ = OWNED.try_with(|owned| owned.borrow_mut().0.remove(&pump_id));
    let Some(pump) = registry.pumps.lock().remove(&pump_id) else {
        return 5;
    };
    // Under the queue lock, so a waiter cannot miss it between its check and its wait, and so no routed
    // request is queued after the items are taken (`Pump::push_open` refuses once the flag is set).
    let (left, telling): (Vec<Item>, bool) = {
        let mut queue = pump.queue.lock();
        pump.released.store(true, Ordering::Release);
        pump.ready.notify_all();
        (queue.items.drain(..).collect(), queue.telling)
    };
    *changes().count.lock() += 1;
    changes().changed.notify_all();
    registry
        .routes
        .lock()
        .retain(|_, target| *target != pump_id);
    for (item, source) in left {
        let Some((notify, user)) = source else {
            unserved(item["id"].as_u64().unwrap_or_default());
            continue;
        };
        let (Ok(name), Ok(args)) = (
            CString::new(item["name"].as_str().unwrap_or_default()),
            CString::new(item["args"].as_str().unwrap_or_default()),
        ) else {
            continue;
        };
        let id = item["id"].as_u64().unwrap_or_default();
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            notify(id, name.as_ptr(), args.as_ptr(), user as *mut c_void)
        }));
    }
    i32::from(telling)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::ish_ffi_free;

    fn next(pump: u64) -> Value {
        let raw = ish_ffi_pump_next(pump, 0);
        let value = serde_json::from_str(&text(raw)).expect("json");
        unsafe { ish_ffi_free(raw) };
        value
    }

    unsafe extern "C" fn count(_: u64, _: *const c_char, _: *const c_char, user: *mut c_void) {
        unsafe { &*(user as *const AtomicUsize) }.fetch_add(1, Ordering::SeqCst);
    }

    /// The watcher does not call the host for an item that a thread blocked on the pump takes: a call
    /// queued for a busy host thread would still be queued when its script ends. With nobody taking, it calls.
    #[test]
    fn the_watcher_is_silent_about_what_a_blocked_thread_takes() {
        static TOLD: AtomicUsize = AtomicUsize::new(0);
        let (own, shared) = (ish_ffi_pump_create(), ish_ffi_pump_create());
        let user = std::ptr::from_ref(&TOLD).cast_mut().cast::<c_void>();
        assert_eq!(ish_ffi_pump_watch(shared, Some(count), user), 0);
        let target = pump(shared).expect("pump");
        let taker = std::thread::spawn(move || {
            let raw = ish_ffi_pump_next(own, shared);
            let item = text(raw);
            unsafe { ish_ffi_free(raw) };
            item
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while target.takers.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the thread never blocked"
            );
            std::thread::yield_now();
        }
        assert!(target.push_open((json!({"name": "taken"}), None)));
        assert!(taker.join().expect("taker").contains("taken"));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(TOLD.load(Ordering::SeqCst), 0);
        assert!(target.push_open((json!({"name": "left"}), None)));
        while TOLD.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the watcher never called"
            );
            std::thread::yield_now();
        }
        assert_eq!(ish_ffi_pump_release(own), 0);
        // The watcher may still be returning from the call it was counted by (1).
        assert_ne!(ish_ffi_pump_release(shared), 5);
    }

    /// The release says whether the watcher is calling the host then, without waiting for it: a host unregisters
    /// the callback only after 0, and a watcher that is not calling it never does afterwards.
    #[test]
    fn a_release_says_whether_the_watcher_is_calling_the_host() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static ANSWER: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn busy(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
            CALLS.fetch_add(1, Ordering::SeqCst);
            while !ANSWER.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let wait = |reached: &dyn Fn() -> bool| {
            while !reached() {
                assert!(std::time::Instant::now() < deadline, "never reached");
                std::thread::yield_now();
            }
        };
        let watched = || {
            let id = ish_ffi_pump_create();
            assert_eq!(ish_ffi_pump_watch(id, Some(busy), std::ptr::null_mut()), 0);
            let target = pump(id).expect("pump");
            assert!(target.push_open((json!({"name": "item"}), None)));
            (id, target)
        };

        let (calling, _) = watched();
        wait(&|| CALLS.load(Ordering::SeqCst) == 1);
        assert_eq!(ish_ffi_pump_release(calling), 1);
        ANSWER.store(true, Ordering::SeqCst);

        let (idle, target) = watched();
        wait(&|| CALLS.load(Ordering::SeqCst) == 2 && !target.queue.lock().telling);
        assert_eq!(ish_ffi_pump_release(idle), 0);
        assert!(!target.push_open((json!({"name": "late"}), None)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
    }

    unsafe extern "C" fn never(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}

    /// A request of a pumped call that the host never took fails when the pump is released, and so does
    /// one the call makes afterwards: the call never waits for an answer nobody can give.
    #[test]
    fn a_request_of_a_pumped_call_fails_once_its_pump_is_released() {
        use crate::ffi::completion::CompletionHost;
        let pump_id = ish_ffi_pump_create();
        let key = 9_000_001_u64;
        registry().calls.lock().insert(key, (pump_id, 1));
        let ask = move || {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let host = CompletionHost {
                    notify: pump_notify,
                    user_data: key as usize,
                    token: None,
                    timeout: None,
                    closed: tokio_util::sync::CancellationToken::new(),
                    inflight: Default::default(),
                    answers_failures: false,
                };
                let _ = sender.send(host.request_text("tool", &json!({})));
            });
            receiver
        };
        let queued = ask();
        let target = pump(pump_id).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while target.queue.lock().items.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the request never reached the pump"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(ish_ffi_pump_release(pump_id), 0);
        let wait = std::time::Duration::from_secs(5);
        let answer = queued
            .recv_timeout(wait)
            .expect("the queued request still waits after the release");
        assert!(answer.unwrap_err().contains("stopped serving"));
        let answer = ask()
            .recv_timeout(wait)
            .expect("a request made after the release waits");
        assert!(answer.unwrap_err().contains("stopped serving"));
        registry().calls.lock().remove(&key);
    }

    unsafe extern "C" fn count_wakes(
        _: u64,
        name: *const c_char,
        _: *const c_char,
        user: *mut c_void,
    ) {
        assert_eq!(text(name), "__ish_pump");
        (*(user as *const AtomicU64)).fetch_add(1, Ordering::SeqCst);
    }

    /// A thread that waits on its own pump and a shared one takes what either holds: the request of a
    /// session routed to the shared pump while it blocks, and its own call's end. With no pump of its
    /// own it takes what the shared pump holds without blocking, and the watcher hears of every item.
    #[test]
    fn a_thread_takes_from_its_own_pump_and_a_shared_one() {
        let shared = ish_ffi_pump_create();
        let wakes: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
        let user = wakes as *const AtomicU64 as *mut c_void;
        assert_eq!(ish_ffi_pump_watch(shared, Some(count_wakes), user), 0);
        assert_eq!(ish_ffi_pump_watch(shared, None, user), 5);
        assert!(ish_ffi_pump_next(0, shared).is_null());
        assert_eq!(
            ish_ffi_pump_route(shared, Some(never), 5_001 as *mut c_void),
            0
        );
        assert!(routed(never, 5_001, 3, "__ish_storage", "{}"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while wakes.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the watcher was never told"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let taken = ish_ffi_pump_next(0, shared);
        let item: Value = serde_json::from_str(&text(taken)).unwrap();
        unsafe { ish_ffi_free(taken) };
        assert_eq!((&item["id"], &item["session"]), (&json!(3), &json!(5_001)));
        assert!(ish_ffi_pump_next(0, shared).is_null());

        let own = ish_ffi_pump_create();
        let (took, taken_items) = std::sync::mpsc::channel::<Option<Value>>();
        let waiter = std::thread::spawn(move || loop {
            let taken = ish_ffi_pump_next(own, shared);
            let item = (!taken.is_null()).then(|| {
                let item = serde_json::from_str::<Value>(&text(taken)).unwrap();
                unsafe { ish_ffi_free(taken) };
                item
            });
            let ended = item.is_none();
            took.send(item).unwrap();
            if ended {
                return;
            }
        });
        let wait = std::time::Duration::from_secs(20);
        std::thread::sleep(std::time::Duration::from_millis(50)); // the waiter blocks on both pumps
        assert!(routed(never, 5_001, 4, "__ish_storage", "{}"));
        let item = taken_items.recv_timeout(wait).unwrap().unwrap();
        assert_eq!((&item["routed"], &item["id"]), (&json!(true), &json!(4)));
        let entry = CString::new("ish_ffi_call").unwrap();
        let payload = CString::new(r#"{"operation":"abi.schema","payload":{}}"#).unwrap();
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(own, entry.as_ptr(), payload.as_ptr(), 0, 0, 0, 0) },
            0
        );
        let done = taken_items.recv_timeout(wait).unwrap().unwrap();
        assert_eq!(
            (&done["name"], &done["call"]),
            (&json!("__ish_done"), &json!(1))
        );
        // The route ends: the session's next request is its own again.
        assert_eq!(ish_ffi_pump_route(0, Some(never), 5_001 as *mut c_void), 0);
        assert!(!routed(never, 5_001, 5, "__ish_storage", "{}"));
        assert_eq!(ish_ffi_pump_release(own), 0);
        let ended = taken_items.recv_timeout(wait).unwrap();
        assert!(ended.is_none(), "a released pump still answered its waiter");
        waiter.join().unwrap();
        assert_eq!(ish_ffi_pump_release(shared), 0);
    }

    #[test]
    fn a_pumped_call_delivers_its_response_as_done() {
        let pump = ish_ffi_pump_create();
        let entry = CString::new("ish_ffi_call").unwrap();
        let payload = CString::new(r#"{"operation":"abi.schema","payload":{}}"#).unwrap();
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), payload.as_ptr(), 0, 0, 0, 0) },
            0
        );
        let done = next(pump);
        assert_eq!(done["id"], 0);
        assert_eq!(done["name"], "__ish_done");
        let envelope: Value = serde_json::from_str(done["args"].as_str().unwrap()).unwrap();
        assert_eq!(envelope["ok"], true);
        assert_eq!(ish_ffi_pump_release(pump), 0);
        assert_eq!(ish_ffi_pump_release(pump), 5);
        assert!(ish_ffi_pump_next(pump, 0).is_null());
    }

    #[test]
    fn each_call_spawned_on_a_pump_ends_with_its_own_number() {
        let pump = ish_ffi_pump_create();
        let entry = CString::new("ish_ffi_call").unwrap();
        let schema = CString::new(r#"{"operation":"abi.schema","payload":{}}"#).unwrap();
        let failing = CString::new(r#"{"operation":"no.such.operation","payload":{}}"#).unwrap();
        for payload in [&schema, &failing, &schema] {
            assert_eq!(
                unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), payload.as_ptr(), 0, 0, 0, 0) },
                0
            );
        }
        let mut ended: Vec<(u64, bool)> = (0..3)
            .map(|_| {
                let done = next(pump);
                assert_eq!(done["name"], "__ish_done");
                let envelope: Value = serde_json::from_str(done["args"].as_str().unwrap()).unwrap();
                (done["call"].as_u64().unwrap(), envelope["ok"] == true)
            })
            .collect();
        ended.sort();
        assert_eq!(ended, [(1, true), (2, false), (3, true)]);
        // A spawn that does not start has no number: the next call takes it.
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), schema.as_ptr(), 1, 0, 0, 0) },
            3
        );
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), schema.as_ptr(), 0, 0, 0, 0) },
            0
        );
        assert_eq!(next(pump)["call"], 4);
        assert_eq!(ish_ffi_pump_release(pump), 0);
    }

    #[test]
    fn a_pumped_stream_needs_a_stream_handle_and_ends_with_its_run() {
        let pump = ish_ffi_pump_create();
        let entry = CString::new("ish_ffi_call").unwrap();
        let plain = CString::new(r#"{"operation":"abi.schema","payload":{}}"#).unwrap();
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), plain.as_ptr(), 1, 0, 0, 0) },
            3
        );
        // A stream that is closed before any run attaches is done at once: the forwarder ends.
        let stream = crate::ffi::stream::dispatch("agent.stream.open", &json!({}))
            .unwrap()
            .unwrap()["stream"]
            .as_str()
            .unwrap()
            .to_owned();
        crate::ffi::stream::dispatch("agent.stream.close", &json!({"stream": stream}))
            .unwrap()
            .unwrap();
        let payload = CString::new(
            json!({"operation": "abi.schema", "payload": {}, "stream_handle": stream}).to_string(),
        )
        .unwrap();
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), payload.as_ptr(), 1, 0, 0, 0) },
            0
        );
        assert_eq!(next(pump)["name"], "__ish_done");
        assert_eq!(ish_ffi_pump_release(pump), 0);
    }

    /// When no thread can be started to pull the stream, the call is not spawned (status 4, as
    /// when the call's own thread cannot start), and the pump and the stream serve the next call.
    #[test]
    fn a_pumped_stream_whose_puller_cannot_start_spawns_no_call() {
        let pump = ish_ffi_pump_create();
        let entry = CString::new("ish_ffi_call").unwrap();
        let stream = crate::ffi::stream::dispatch("agent.stream.open", &json!({}))
            .unwrap()
            .unwrap()["stream"]
            .as_str()
            .unwrap()
            .to_owned();
        crate::ffi::stream::dispatch("agent.stream.close", &json!({"stream": stream}))
            .unwrap()
            .unwrap();
        let payload = CString::new(
            json!({"operation": "abi.schema", "payload": {}, "stream_handle": stream}).to_string(),
        )
        .unwrap();
        {
            let _refused = crate::ffi::test_pause::refuse_threads("ish-pump-stream");
            assert_eq!(
                unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), payload.as_ptr(), 1, 0, 0, 0) },
                4
            );
        }
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), payload.as_ptr(), 1, 0, 0, 0) },
            0
        );
        assert_eq!(next(pump)["name"], "__ish_done");
        assert_eq!(ish_ffi_pump_release(pump), 0);
    }

    #[test]
    fn a_pumped_run_settles_only_after_the_host_acknowledged_its_last_event() {
        use crate::ffi::stream;
        use std::time::Duration;
        let open = || {
            stream::dispatch("agent.stream.open", &json!({}))
                .unwrap()
                .unwrap()["stream"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let run_ending_after = |handle: &str, events: &[Value]| {
            let (stream, run) = stream::attach(handle, None).unwrap();
            let events = events.to_vec();
            let ender = std::thread::spawn(move || {
                stream.wait_started();
                for event in events {
                    stream.push(event);
                }
                stream.finish_and_wait_drained();
            });
            (ender, run)
        };

        // The host fails on the last event: the run is still waiting, so the failure decides it.
        let pump_id = ish_ffi_pump_create();
        let handle = open();
        let (ender, run) = run_ending_after(&handle, &[json!({"n": 1})]);
        forward_stream(super::pump(pump_id).unwrap(), handle.clone())
            .unwrap()
            .send(())
            .unwrap();
        assert_eq!(next(pump_id)["event"], json!({"n": 1}).to_string());
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !ender.is_finished(),
            "the run settled while the host held its last event"
        );
        stream::dispatch(
            "agent.stream.close",
            &json!({"stream": handle, "failure": {"type": "Error", "message": "last"}}),
        )
        .unwrap()
        .unwrap();
        ender.join().unwrap();
        assert_eq!(run.failure.lock().as_deref(), Some("last"));
        assert_eq!(ish_ffi_pump_release(pump_id), 0);

        // The host handles every event: its next pull acknowledges each one, and only the
        // acknowledgement of the last lets the run settle.
        let pump_id = ish_ffi_pump_create();
        let handle = open();
        let (ender, run) = run_ending_after(&handle, &[json!({"n": 1}), json!({"n": 2})]);
        forward_stream(super::pump(pump_id).unwrap(), handle.clone())
            .unwrap()
            .send(())
            .unwrap();
        assert_eq!(next(pump_id)["event"], json!({"n": 1}).to_string());
        assert_eq!(next(pump_id)["event"], json!({"n": 2}).to_string());
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !ender.is_finished(),
            "the run settled while the host held its last event"
        );
        let host = std::thread::spawn(move || ish_ffi_pump_next(pump_id, 0).is_null());
        ender.join().unwrap();
        assert!(run.failure.lock().is_none());
        assert_eq!(ish_ffi_pump_release(pump_id), 0);
        assert!(host.join().unwrap(), "a released pump answers NULL");
    }

    /// A request of a routed session that races the release is either re-delivered by the release or
    /// refused to its sender (who then calls the host itself): never queued where nobody takes it.
    #[test]
    fn a_routed_request_that_races_the_release_is_delivered_or_refused() {
        use std::sync::atomic::AtomicUsize;
        static DELIVERED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn count(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
            DELIVERED.fetch_add(1, Ordering::SeqCst);
        }
        for round in 0..300usize {
            DELIVERED.store(0, Ordering::SeqCst);
            let user = 1_000 + round;
            let pump = ish_ffi_pump_create();
            assert_eq!(
                ish_ffi_pump_route(pump, Some(count), user as *mut c_void),
                0
            );
            let senders: Vec<_> = (0..4)
                .map(|_| {
                    std::thread::spawn(move || {
                        let mut accepted = 0usize;
                        for id in 1..=50u64 {
                            if routed(count, user, id, "s", "{}") {
                                accepted += 1;
                            }
                        }
                        accepted
                    })
                })
                .collect();
            assert_eq!(ish_ffi_pump_release(pump), 0);
            let accepted: usize = senders.into_iter().map(|s| s.join().unwrap()).sum();
            assert_eq!(
                DELIVERED.load(Ordering::SeqCst),
                accepted,
                "round {round}: a routed request was queued behind the release"
            );
        }
    }

    /// A route left pointing at a released pump is dropped on the next request, which is then
    /// served by the pump the session is routed to next, or refused when it is routed nowhere.
    #[test]
    fn a_stale_route_is_dropped_and_the_request_follows_the_newer_route() {
        let old = ish_ffi_pump_create();
        assert_eq!(
            ish_ffi_pump_route(old, Some(never), 4_001 as *mut c_void),
            0
        );
        assert_eq!(ish_ffi_pump_release(old), 0);
        // A route inserted behind the release (route racing release) points at a pump that is gone.
        registry()
            .routes
            .lock()
            .insert((never as *const () as usize, 4_001), old);
        assert!(!routed(never, 4_001, 1, "s", "{}"));
        assert!(!registry()
            .routes
            .lock()
            .contains_key(&(never as *const () as usize, 4_001)));
        let newer = ish_ffi_pump_create();
        registry()
            .routes
            .lock()
            .insert((never as *const () as usize, 4_002), old);
        // Routing the session anew replaces the stale route before the request looks.
        assert_eq!(
            ish_ffi_pump_route(newer, Some(never), 4_002 as *mut c_void),
            0
        );
        assert!(routed(never, 4_002, 2, "s", "{}"));
        assert_eq!(next(newer)["id"], json!(2));
        assert_eq!(ish_ffi_pump_release(newer), 0);
    }

    /// Requests racing the release of a pump and the routing of a newer one are never lost and never
    /// queued where nobody takes them: each is re-delivered by a release, refused to its sender, or
    /// queued on the newer pump (re-delivered by its release here).
    #[test]
    fn requests_racing_a_release_and_a_new_route_are_all_accounted_for() {
        use std::sync::atomic::AtomicUsize;
        static DELIVERED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn count(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
            DELIVERED.fetch_add(1, Ordering::SeqCst);
        }
        for round in 0..300usize {
            DELIVERED.store(0, Ordering::SeqCst);
            let user = 50_000 + round;
            let first = ish_ffi_pump_create();
            assert_eq!(
                ish_ffi_pump_route(first, Some(count), user as *mut c_void),
                0
            );
            let senders: Vec<_> = (0..4)
                .map(|_| {
                    std::thread::spawn(move || {
                        for id in 1..=50u64 {
                            if !routed(count, user, id, "s", "{}") {
                                // The sender calls the host itself, as `CompletionHost::send` does.
                                unsafe {
                                    count(
                                        id,
                                        std::ptr::null(),
                                        std::ptr::null(),
                                        std::ptr::null_mut(),
                                    )
                                };
                            }
                        }
                    })
                })
                .collect();
            assert_eq!(ish_ffi_pump_release(first), 0);
            let second = ish_ffi_pump_create();
            assert_eq!(
                ish_ffi_pump_route(second, Some(count), user as *mut c_void),
                0
            );
            for sender in senders {
                sender.join().unwrap();
            }
            assert_eq!(ish_ffi_pump_release(second), 0);
            assert_eq!(
                DELIVERED.load(Ordering::SeqCst),
                200,
                "round {round}: a routed request was lost or queued behind a release"
            );
        }
    }

    /// A pump whose thread ends without releasing it is abandoned: the request it holds fails, so does a
    /// later one of a session routed to it (the host's `notify` is never called), and one with no route goes.
    #[test]
    fn a_pump_ends_with_the_thread_that_created_it() {
        use crate::ffi::completion::{CompletionHost, CANCEL_NOTICE};
        static CALLED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn called(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
            CALLED.fetch_add(1, Ordering::SeqCst);
        }
        let user = 8_800_001_usize;
        let ask = move || {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let host = CompletionHost {
                    notify: called,
                    user_data: user,
                    token: None,
                    timeout: None,
                    closed: tokio_util::sync::CancellationToken::new(),
                    inflight: Default::default(),
                    answers_failures: false,
                };
                let _ = sender.send(host.request_text("tool", &json!({})));
            });
            receiver
        };
        let (made, pumps) = std::sync::mpsc::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let owner = std::thread::spawn(move || {
            let (routed_to, unrouted) = (ish_ffi_pump_create(), ish_ffi_pump_create());
            assert_eq!(
                ish_ffi_pump_route(routed_to, Some(called), user as *mut c_void),
                0
            );
            made.send((routed_to, unrouted)).unwrap();
            ended.recv().unwrap();
        });
        let (routed_to, unrouted) = pumps.recv().unwrap();
        let queued = ask();
        let target = pump(routed_to).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while target.queue.lock().items.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the request never reached the pump"
            );
            std::thread::yield_now();
        }
        end.send(()).unwrap();
        owner.join().unwrap();
        let wait = std::time::Duration::from_secs(20);
        for receiver in [queued, ask()] {
            let answer = receiver
                .recv_timeout(wait)
                .expect("the request still waits");
            assert!(answer.unwrap_err().contains("stopped serving"));
        }
        assert!(pump(unrouted).is_none(), "an abandoned pump stayed");
        // The session's last notice is dropped with the others: its route goes, and the pump with its last route.
        assert!(routed(called, user, 0, CANCEL_NOTICE, "{}"));
        assert!(pump(routed_to).is_some());
        assert!(routed(called, user, 0, "__ish_done", "{}"));
        assert!(
            pump(routed_to).is_none(),
            "the pump of an ended session stayed"
        );
        assert!(!registry()
            .routes
            .lock()
            .contains_key(&(called as *const () as usize, user)));
        assert_eq!(CALLED.load(Ordering::SeqCst), 0);
    }

    /// A thread's teardown waits a bounded time for a lock that another thread keeps, the one of every pending request included.
    #[test]
    fn an_abandoned_pump_does_not_wait_for_a_lock_that_stays_taken() {
        let id = ish_ffi_pump_create();
        let request = crate::ffi::completion::allocate_id();
        assert!(pump(id)
            .unwrap()
            .push_open((json!({"id": request, "name": "tool"}), None)));
        let (started, ended) = std::sync::mpsc::channel();
        crate::ffi::completion::while_every_request_is_locked(|| {
            let teardown = std::thread::spawn(move || {
                abandon(id);
                let _ = started.send(());
            });
            // Far below a wait without a limit, far above the one second of each lock.
            let answered = ended.recv_timeout(Duration::from_secs(15));
            (teardown, answered)
        })
        .1
        .expect("the teardown still waits");
        assert!(pump(id).is_none());
    }

    #[test]
    fn a_routed_session_queues_its_requests_until_release() {
        let pump = ish_ffi_pump_create();
        assert_eq!(ish_ffi_pump_route(pump, Some(never), 77 as *mut c_void), 0);
        assert!(routed(never, 77, 9, "__ish_storage", "{}"));
        assert!(!routed(never, 78, 9, "__ish_storage", "{}"));
        let request = next(pump);
        assert_eq!(
            (request["id"].as_u64(), request["name"].as_str()),
            (Some(9), Some("__ish_storage"))
        );
        assert_eq!(request["routed"], json!(true));
        assert_eq!(ish_ffi_pump_release(pump), 0);
        assert!(!routed(never, 77, 10, "__ish_storage", "{}"));
    }

    /// A host `notify` whose user data is a boxed `Sender<String>` it owns from its first call: the
    /// `__ish_done` notification sends the response and drops the box before `notify` returns, as a host
    /// must. `notify` is still running when the receiving side wakes, so the receiving side must never
    /// free the user data (or drop the channel's last other end) on its own: the call's thread was still
    /// inside `Sender::send`, a use after free.
    unsafe extern "C" fn done_into_sender(
        _: u64,
        name: *const c_char,
        args: *const c_char,
        user: *mut c_void,
    ) {
        if text(name) == "__ish_done" {
            let sender = Box::from_raw(user as *mut std::sync::mpsc::Sender<String>);
            let _ = sender.send(text(args));
            // The receiver is awake now and may drop its end while `notify` is still returning.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A request that found a stale route (to a pump released since) while the session was routed to a newer
    /// pump meanwhile is queued on the newer pump, not delivered directly to the host. The request is held
    /// between its two lookups by the pump registry lock, so the re-pointing happens exactly in between.
    #[test]
    fn a_request_that_met_a_stale_route_follows_a_route_set_meanwhile() {
        let old = ish_ffi_pump_create();
        assert_eq!(ish_ffi_pump_release(old), 0);
        let newer = ish_ffi_pump_create();
        let key = (never as *const () as usize, 4_100);
        registry().routes.lock().insert(key, old);
        let registry_pumps = registry().pumps.lock();
        let started = Arc::new(AtomicBool::new(false));
        let flag = started.clone();
        let request = std::thread::spawn(move || {
            flag.store(true, Ordering::SeqCst);
            routed(never, 4_100, 7, "s", "{}")
        });
        while !started.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        // The request has read the stale route and waits for the pump registry.
        std::thread::sleep(std::time::Duration::from_millis(200));
        registry().routes.lock().insert(key, newer);
        drop(registry_pumps);
        assert!(
            request.join().unwrap(),
            "the request was delivered directly although the session was routed to a live pump"
        );
        assert_eq!(next(newer)["id"], json!(7));
        assert_eq!(ish_ffi_pump_release(newer), 0);
    }

    /// The cancellable operations stop with `stream_cancelled` when the call's token fires, through both
    /// `ish_ffi_pump_spawn` and `ish_ffi_spawn_completion` (entry `ish_ffi_call`): cancelled before the call
    /// started, and cancelled while it waits.
    #[test]
    fn a_cancelled_token_ends_a_cancellable_call_through_the_pump_and_spawn_entry_points() {
        use crate::ffi::c_api::{
            ish_ffi_cancellation_token_cancel_id, ish_ffi_cancellation_token_create,
            ish_ffi_cancellation_token_release, ish_ffi_spawn_completion,
        };
        let bus = crate::ffi::ish_invoke_json("events.create", "{}");
        let bus: Value = serde_json::from_str(&bus).unwrap();
        let handle = bus["data"]["handle"].clone();
        let sub =
            crate::ffi::ish_invoke_json("events.subscribe", &json!({"handle": handle, "pattern": crate::events::DEFAULT_EVENT_SUBSCRIPTION_PATTERN}).to_string());
        let sub: Value = serde_json::from_str(&sub).unwrap();
        let subscription = sub["data"]["subscription"].clone();
        let request = CString::new(
            json!({"operation": "events.poll",
                   "payload": {"subscription": subscription, "wait_ms": 20_000}})
            .to_string(),
        )
        .unwrap();
        let entry = CString::new("ish_ffi_call").unwrap();
        let cancelled_code = |done: Value| -> Value {
            assert_eq!(done["name"], "__ish_done", "{done}");
            serde_json::from_str::<Value>(done["args"].as_str().unwrap()).unwrap()
        };
        for during in [false, true] {
            // The pump entry point.
            let pump = ish_ffi_pump_create();
            let token = ish_ffi_cancellation_token_create();
            if !during {
                assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
            }
            let started = std::time::Instant::now();
            assert_eq!(
                unsafe {
                    ish_ffi_pump_spawn(pump, entry.as_ptr(), request.as_ptr(), 0, token, 0, 0)
                },
                0
            );
            if during {
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
            }
            let answer = cancelled_code(next(pump));
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "{answer}"
            );
            assert_eq!(answer["ok"], false, "{answer}");
            assert_eq!(
                answer["code"], "stream_cancelled",
                "during={during}: {answer}"
            );
            ish_ffi_cancellation_token_release(token);
            ish_ffi_pump_release(pump);

            // The spawn entry point with a host callback.
            let (sender, receiver) = std::sync::mpsc::channel::<String>();
            let user = Box::into_raw(Box::new(sender)) as *mut c_void;
            let done = done_into_sender;
            let token = ish_ffi_cancellation_token_create();
            if !during {
                assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
            }
            let started = std::time::Instant::now();
            assert_eq!(
                unsafe {
                    ish_ffi_spawn_completion(
                        entry.as_ptr(),
                        request.as_ptr(),
                        None,
                        Some(done),
                        user,
                        token,
                        0,
                        0,
                    )
                },
                0
            );
            if during {
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
            }
            let answer: Value = serde_json::from_str(
                &receiver
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap(),
            )
            .unwrap();
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            assert_eq!(
                answer["code"], "stream_cancelled",
                "during={during}: {answer}"
            );
            ish_ffi_cancellation_token_release(token);
        }
    }
}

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

use super::c_api::{finish_start, start_completion};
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
    /// An item was queued that the watcher (`watch`) has not been told of yet.
    unannounced: bool,
    /// The host took a stream event and has not acknowledged it yet (its next `ish_ffi_pump_next`).
    held: bool,
    /// The streams forwarded to this queue that have not reached their end: the release closes them.
    forwarded: HashSet<String>,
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
    spawned: Mutex<u64>,
    /// The threads blocked on another pump that also take from this one.
    takers: AtomicUsize,
    /// The requests of routed sessions the host took and may not have answered yet.
    asked: Mutex<Vec<u64>>,
    /// The handles the calls spawned on the pump name: what the thread that takes from it waits on (`uses`).
    names: Mutex<HashSet<String>>,
    /// The final notice's response of each waited call, and of the pump's own run (its first call), as it is taken:
    /// whichever wait took it, the one for that call gets it when it asks (a wait nested in another takes both).
    finals: Mutex<HashMap<u64, Value>>,
    /// The calls a host waits for, blocked or not: the pump is not released while there is one.
    awaited: Mutex<HashSet<u64>>,
    release_asked: AtomicBool,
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
    /// Queue a forwarded stream event. A released pump takes none: its release closed the stream.
    fn push(&self, item: Item) {
        let mut queue = self.queue.lock();
        if self.released.load(Ordering::Acquire) {
            return;
        }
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

    /// Take the next item, if any. A stream event taken is held until the host acknowledges it. A request that is over
    /// (cancelled, timed out) by the time the host takes from the pump is dropped, and so is one that a cancel keeps
    /// from starting: its function never starts.
    fn take(&self) -> Option<Value> {
        self.take_item().map(|(item, _)| item)
    }

    fn take_item(&self) -> Option<Item> {
        std::iter::from_fn(|| self.pop()).find(|(item, _)| {
            !super::completion::over_before_start(item["id"].as_u64().unwrap_or_default())
        })
    }

    fn pop(&self) -> Option<Item> {
        let mut queue = self.queue.lock();
        let (item, source) = queue.items.pop_front()?;
        // Nothing left to tell the watcher of.
        queue.unannounced &= !queue.items.is_empty();
        queue.held = item.get("event").is_some();
        self.ready.notify_all();
        drop(queue);
        if let (Some(id), Some(_)) = (item["id"].as_u64().filter(|id| *id != 0), &source) {
            let mut asked = self.asked.lock();
            asked.retain(|id| super::completion::waiting(*id));
            asked.push(id);
        }
        // The host takes a stream event: it is the stream's current event (`agent.stream.event`).
        if source.is_none() && item["id"] == 0 && item["name"] == "__ish_done" {
            let call = item["call"].as_u64().unwrap_or_default();
            if call == 1 || self.awaited.lock().contains(&call) {
                self.finals.lock().insert(call, item["args"].clone());
            }
        }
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
    let (registered, stream) = (pump.clone(), handle.clone());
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
            Ok(None) => {
                pump.queue.lock().forwarded.remove(&handle);
                return super::stream::reach_end(&handle);
            }
            Err(_) => return,
        }
    };
    super::spawn_thread("ish-pump-stream", move || {
        if started.recv().is_err() {
            return;
        }
        {
            let mut queue = registered.queue.lock();
            // Released before the stream was here to close: nobody will ever take its events.
            if registered.released.load(Ordering::Acquire) {
                drop(queue);
                return super::stream::stop(&stream);
            }
            queue.forwarded.insert(stream);
        }
        forward()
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
    guarded((), || {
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
    })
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

const UNSERVED: &str = "the host stopped serving this call before it answered the request";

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
/// of a session routed to it, whose `notify` is not called again. The streams of its calls close: nobody
/// takes their events any more, and a run waits for its consumer. A lock that stays taken is left alone:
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
    // Read before the last notices end the routes.
    let streams = served_streams(id, wait);
    if !streams.is_empty() {
        // On a thread of its own, not waited for: closing a stream takes locks that have no time limit.
        let _ = super::spawn_thread("ish-pump-abandon", move || {
            for stream in streams {
                super::stream::close_handle(&stream);
            }
        });
    }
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
    // What the host took and has not answered fails with what it never took.
    let taken = pump
        .asked
        .try_lock_for(wait)
        .map(|mut asked| std::mem::take(&mut *asked));
    let left = left
        .iter()
        .map(|(item, _)| item["id"].as_u64().unwrap_or_default());
    for id in left.chain(taken.unwrap_or_default()) {
        if id != 0 && super::completion::finish_within(id, Err(UNSERVED.to_owned()), wait).is_none()
        {
            return;
        }
    }
}

/// The streams of the calls whose notifications go to pump `id`, its own and the routed ones.
fn served_streams(id: u64, wait: Duration) -> Vec<String> {
    let registry = registry();
    let own = registry.calls.try_lock_for(wait).map(|calls| {
        let own = calls.iter().filter(|(_, (pump, _))| *pump == id);
        own.map(|(key, _)| (pump_notify as *const () as usize, *key as usize))
            .collect::<Vec<_>>()
    });
    let routed = registry.routes.try_lock_for(wait).map(|routes| {
        let routed = routes.iter().filter(|(_, target)| **target == id);
        routed.map(|(host, _)| *host).collect::<Vec<_>>()
    });
    let hosts = own.into_iter().chain(routed).flatten().collect::<Vec<_>>();
    super::uses::streams_within(&hosts, wait)
}

/// The answer of `body`, or `otherwise` when it panics: nothing unwinds into a host.
pub(super) fn guarded<T>(otherwise: T, body: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or(otherwise)
}

/// The id of a new completion session, for a host whose sessions share one `notify` in several environments
/// of the process: Rust knows a session by `notify` and `user_data`, so no two of them may have the same
/// one. Never 0 and never given twice.
#[no_mangle]
pub extern "C" fn ish_ffi_session_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Create a pump and return its id (never 0, which says that none was made). It lives until `ish_ffi_pump_release`, or until the
/// calling thread ends: then its watcher's thread ends and its requests fail, without a call into the host.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_create() -> u64 {
    guarded(0, || {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        registry().pumps.lock().insert(id, Arc::default());
        let _ = OWNED.try_with(|owned| owned.borrow_mut().0.insert(id));
        id
    })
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
    spawn_numbered(
        pump_id,
        entry,
        payload_json,
        events,
        token_id,
        callback_timeout_ms,
        handlers,
    )
    .0
}

unsafe fn spawn_numbered(
    pump_id: u64,
    entry: *const c_char,
    payload_json: *const c_char,
    events: u32,
    token_id: u64,
    callback_timeout_ms: u32,
    handlers: u32,
) -> (i32, Option<u64>) {
    guarded(
        (super::completion::COMPLETION_INVALID_ARGUMENT, None),
        || {
            // A pump whose release waits for a blocked call takes no new call, as a released one takes none.
            let Some(target) =
                pump(pump_id).filter(|pump| !pump.release_asked.load(Ordering::Acquire))
            else {
                return (5, None);
            };
            let stream = if events == 0 {
                None
            } else {
                let payload: Value =
                    serde_json::from_str(&text(payload_json)).unwrap_or(Value::Null);
                match payload.get("stream_handle").and_then(Value::as_str) {
                    Some(handle) => Some(handle.to_owned()),
                    None => return (3, None),
                }
            };
            // The thread that pulls the stream starts before the call: a call whose events nobody could
            // pull is never spawned.
            let forward = match stream {
                Some(handle) => match forward_stream(target.clone(), handle) {
                    Ok(start) => Some(start),
                    Err(_) => return (4, None),
                },
                None => None,
            };
            // Each spawn's notifications are told apart by the call's number on the pump: the host matches the final
            // `__ish_done` of the call it waits for by that number, never by the shape of the answer.
            static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
            let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
            // Held until the call has started or not: a call that does not start takes no number, and no
            // other call can have taken one after it, so the numbers have no gaps and none is used twice.
            let mut spawned = target.spawned.lock();
            let call = *spawned + 1;
            let payload = serde_json::from_str(&text(payload_json)).unwrap_or(Value::Null);
            target
                .names
                .lock()
                .extend(super::handles::handles_named(&payload));
            registry().calls.lock().insert(key, (pump_id, call));
            super::test_pause::at("pump.spawn.numbered", &pump_id.to_string());
            // The host's thread takes from the pump until the call ends: its event loop is blocked meanwhile.
            let (status, pins) = start_completion(
                entry,
                payload_json,
                None,
                Some(pump_notify),
                key as usize as *mut c_void,
                token_id,
                callback_timeout_ms,
                handlers,
                super::loops::current(),
            );
            if status != 0 {
                registry().calls.lock().remove(&key);
            } else {
                *spawned = call;
            }
            drop(spawned);
            // Without the lock: a pin dropped here can run the host's close, which may spawn on this pump.
            finish_start(status, payload_json, pins);
            if let (0, Some(start)) = (status, forward) {
                let _ = start.send(());
            }
            (status, (status == 0).then_some(call))
        },
    )
}

/// Spawn a call and return its native pump number together with its status.
/// What a host that serves a pump without blocking asks about it. `await` marks a call it is about to wait for and
/// `got` ends that wait; `release` releases the pump once nothing is waited for; `run` is the state of the pump's own
/// run. `done` is the response envelope of the call asked about (`await`), or of the run, once its notice was taken,
/// by whichever wait; `released` that nothing more will come.
pub(super) fn host_pump(input: Value) -> Result<Value, String> {
    let id = input["pump"].as_u64().ok_or("pump must be an integer")?;
    let call = || input["call"].as_u64().ok_or("call must be an integer");
    let found = registry().pumps.lock().get(&id).cloned();
    let Some(pump) = found else {
        return Ok(json!({"released": true}));
    };
    let done = |call: u64| pump.finals.lock().get(&call).cloned();
    let mut asked = 1;
    let release = match input["action"].as_str() {
        Some("run") => false,
        Some("await") => {
            asked = call()?;
            // A run whose notice was taken is not waited for.
            if asked != 1 || done(1).is_none() {
                pump.awaited.lock().insert(asked);
            }
            false
        }
        Some("got") => {
            let call = call()?;
            if call != 1 {
                pump.finals.lock().remove(&call);
            }
            let mut awaited = pump.awaited.lock();
            awaited.remove(&call);
            awaited.is_empty() && pump.release_asked.load(Ordering::Acquire)
        }
        Some("release") => {
            let awaited = pump.awaited.lock();
            pump.release_asked.store(true, Ordering::Release);
            awaited.is_empty()
        }
        _ => return Err("unknown pump action".into()),
    };
    // after the action: a release asked by this call is answered as one
    let mut answer = json!({"released": pump.release_asked.load(Ordering::Acquire)});
    if release {
        ish_ffi_pump_release(id);
    } else if let Some(done) = done(asked) {
        answer["done"] = done;
    }
    Ok(answer)
}

pub(super) fn host_pump_spawn(input: Value) -> Result<Value, String> {
    use std::ffi::CString;
    let entry = CString::new(input["entry"].as_str().ok_or("entry must be text")?)
        .map_err(|_| "entry contains a null byte")?;
    let payload = CString::new(input["payload"].as_str().ok_or("payload must be text")?)
        .map_err(|_| "payload contains a null byte")?;
    let pump = input["pump"].as_u64().ok_or("pump must be an integer")?;
    let token = input["token"].as_u64().ok_or("token must be an integer")?;
    let handlers = u32::try_from(
        input["handlers"]
            .as_u64()
            .ok_or("handlers must be an integer")?,
    )
    .map_err(|_| "handlers out of range")?;
    let (status, call) = unsafe {
        spawn_numbered(
            pump,
            entry.as_ptr(),
            payload.as_ptr(),
            0,
            token,
            0,
            handlers,
        )
    };
    Ok(serde_json::json!({"status": status, "call": call}))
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
    guarded(super::completion::COMPLETION_INVALID_ARGUMENT, || {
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
    })
}

/// The name of the thread of [`watch`].
#[cfg(any(feature = "node-api", test))]
pub(super) const WATCHER: &str = "ish-pump-watch";

/// Have `wake` called after items are queued in pump `pump` (once for those queued since the last call),
/// on a thread of the pump's own, until the pump is released or `wake` answers `false`. A host whose one
/// thread serves callbacks only while it is free (JavaScript) routes its sessions to one such pump: an
/// item reaches either the blocked thread (`ish_ffi_pump_next`) or, through `wake`, the free one, which
/// takes until NULL. Call it once per pump. Returns 0, or as `ish_ffi_spawn_completion` 4 when no thread could
/// be started, and 5 for an unknown or released pump; `wake` is then never called.
#[cfg(any(feature = "node-api", test))]
pub(super) fn watch(pump_id: u64, wake: impl Fn() -> bool + Send + 'static) -> i32 {
    let Some(pump) = pump(pump_id) else {
        return 5;
    };
    let watcher = super::spawn_thread(WATCHER, move || loop {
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
        }
        if super::completion::notify_host(&wake) != Some(true) {
            return;
        }
    });
    watcher.map_or(4, |_| 0)
}

/// The `notify` of the sessions of a host that only takes from its pump (`node_api`). They are routed to
/// the pump for as long as they live, so this is called only for one whose pump is released: nobody
/// answers its requests any more, so they fail. A notice is dropped.
#[cfg(any(feature = "node-api", test))]
pub(super) unsafe extern "C" fn ended(id: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
    guarded((), || {
        unserved(id);
    })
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
    guarded(std::ptr::null_mut(), || {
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
                    let needed = super::uses::needed(&*own.names.lock(), (notify as usize, user));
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
    })
}

/// Release pump `pump` and its routes. Notifications of routed sessions it still holds go to
/// their own host `notify`, on this thread; a request of a call spawned on the pump that the host never
/// took fails (nobody can answer it any more), and so does one of a routed session it took and has not
/// answered. A stream the pump still forwards is closed, as by `agent.stream.close`: its events have no
/// way to the host any more, and its run would wait for them to be taken. Returns 0, or 5 for an unknown
/// pump.
#[no_mangle]
pub extern "C" fn ish_ffi_pump_release(pump_id: u64) -> i32 {
    guarded(super::completion::COMPLETION_INVALID_ARGUMENT, || {
        let registry = registry();
        let _ = OWNED.try_with(|owned| owned.borrow_mut().0.remove(&pump_id));
        let Some(pump) = registry.pumps.lock().remove(&pump_id) else {
            return 5;
        };
        // Under the queue lock, so a waiter cannot miss it between its check and its wait, and so no routed
        // request is queued after the items are taken (`Pump::push_open` refuses once the flag is set).
        let (left, forwarded): (Vec<Item>, HashSet<String>) = {
            let mut queue = pump.queue.lock();
            pump.released.store(true, Ordering::Release);
            pump.ready.notify_all();
            let forwarded = std::mem::take(&mut queue.forwarded);
            (queue.items.drain(..).collect(), forwarded)
        };
        // Before the queued items are answered or delivered: those calls into the host may wait.
        for stream in forwarded {
            super::stream::stop(&stream);
        }
        *changes().count.lock() += 1;
        changes().changed.notify_all();
        registry
            .routes
            .lock()
            .retain(|_, target| *target != pump_id);
        for id in std::mem::take(&mut *pump.asked.lock()) {
            unserved(id);
        }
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
            // As when the host takes it: the function of a request that is over never starts.
            if super::completion::over_before_start(id) {
                continue;
            }
            let _ = catch_unwind(AssertUnwindSafe(|| {
                super::completion::notify_host(|| unsafe {
                    notify(id, name.as_ptr(), args.as_ptr(), user as *mut c_void)
                })
            }));
        }
        0
    })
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

    /// A request that waits for its answer until this is dropped: a pump hands out only such a request.
    struct Asked {
        id: u64,
        waits: Option<std::thread::JoinHandle<()>>,
    }

    impl Asked {
        fn new() -> Self {
            use crate::ffi::completion::CompletionHost;
            unsafe extern "C" fn tell(
                id: u64,
                _: *const c_char,
                _: *const c_char,
                user: *mut c_void,
            ) {
                let _ = (*(user as *const std::sync::mpsc::Sender<u64>)).send(id);
            }
            let (sender, id) = std::sync::mpsc::channel::<u64>();
            let waits = std::thread::spawn(move || {
                let host = CompletionHost {
                    notify: tell,
                    user_data: &sender as *const _ as usize,
                    token: None,
                    timeout: None,
                    closed: tokio_util::sync::CancellationToken::new(),
                    inflight: Default::default(),
                    answers_failures: false,
                };
                let _ = host.request_text("tool", &json!({}));
            });
            Self {
                id: id.recv_timeout(Duration::from_secs(20)).unwrap(),
                waits: Some(waits),
            }
        }
    }

    impl Drop for Asked {
        fn drop(&mut self) {
            crate::ffi::completion::finish(self.id, Ok("null".into()));
            let _ = self.waits.take().map(std::thread::JoinHandle::join);
        }
    }

    /// No number of pumps made before gives two sessions the same id (past 2^21 of them an id built from the
    /// pump's own is no exact number in JavaScript), and none leaves what a JavaScript number holds.
    #[test]
    fn a_session_id_is_given_once_however_many_pumps_there_were() {
        let mut ids = HashSet::new();
        for _ in 0..(1 << 21) + 3 {
            assert!(ids.insert(ish_ffi_session_id()));
        }
        assert!(!ids.contains(&0));
        let before = ish_ffi_pump_create();
        assert_eq!(ish_ffi_pump_release(before), 0);
        let from_threads: Vec<u64> = (0..4)
            .map(|_| std::thread::spawn(|| (0..1000).map(|_| ish_ffi_session_id()).collect()))
            .collect::<Vec<std::thread::JoinHandle<Vec<u64>>>>()
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect();
        for id in from_threads {
            assert!(ids.insert(id));
            assert!(id < 1 << 53);
        }
    }

    /// The watcher does not call the host for an item that a thread blocked on the pump takes: a call
    /// queued for a busy host thread would still be queued when its script ends. With nobody taking, it calls.
    #[test]
    fn the_watcher_is_silent_about_what_a_blocked_thread_takes() {
        static TOLD: AtomicUsize = AtomicUsize::new(0);
        let (own, shared) = (ish_ffi_pump_create(), ish_ffi_pump_create());
        let watched = watch(shared, || {
            TOLD.fetch_add(1, Ordering::SeqCst);
            true
        });
        assert_eq!(watched, 0);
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
        assert_eq!(ish_ffi_pump_release(shared), 0);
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

    /// A request Rust gave up while the host was busy is never handed out, so its function never starts; what was queued
    /// after it is.
    #[test]
    fn a_request_given_up_before_the_host_took_it_is_not_handed_out() {
        use crate::ffi::completion::CompletionHost;
        let shared = ish_ffi_pump_create();
        let user = 9_200_001_usize;
        assert_eq!(
            ish_ffi_pump_route(shared, Some(ended), user as *mut c_void),
            0
        );
        let cancelled = tokio_util::sync::CancellationToken::new();
        let host = |token, timeout| CompletionHost {
            notify: ended,
            user_data: user,
            token,
            timeout,
            closed: tokio_util::sync::CancellationToken::new(),
            inflight: Default::default(),
            answers_failures: false,
        };
        let timed_out = host(None, Some(Duration::from_millis(20)));
        assert!(timed_out.request_text("late", &json!({})).is_err());
        let stopped = host(Some(cancelled.clone()), None);
        std::thread::scope(|scope| {
            let call = scope.spawn(|| stopped.request_text("stopped", &json!({})));
            let queued = pump(shared).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while queued.queue.lock().items.len() < 3 {
                assert!(std::time::Instant::now() < deadline, "never asked");
                std::thread::sleep(Duration::from_millis(5));
            }
            cancelled.cancel();
            assert!(call.join().unwrap().is_err());
        });
        let mut taken = Vec::new();
        loop {
            let raw = ish_ffi_pump_next(0, shared);
            if raw.is_null() {
                break;
            }
            let item: Value = serde_json::from_str(&text(raw)).unwrap();
            unsafe { ish_ffi_free(raw) };
            taken.push(item["name"].as_str().unwrap().to_owned());
        }
        assert_eq!(taken, ["__ish_cancel", "__ish_cancel"]);
        assert_eq!(ish_ffi_pump_release(shared), 0);
    }

    /// Neither is a tool request whose run is cancelled while it waits for the host.
    #[test]
    fn a_tool_the_host_takes_after_the_cancel_is_not_handed_out() {
        use crate::ffi::completion::{CompletionHost, AWAITED_THROUGH_CANCEL};
        let shared = ish_ffi_pump_create();
        let user = 9_200_002_usize;
        assert_eq!(
            ish_ffi_pump_route(shared, Some(ended), user as *mut c_void),
            0
        );
        let cancelled = tokio_util::sync::CancellationToken::new();
        let token = cancelled.clone();
        let call = std::thread::spawn(move || {
            AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
            let host = CompletionHost {
                notify: ended,
                user_data: user,
                token: Some(token),
                timeout: None,
                closed: tokio_util::sync::CancellationToken::new(),
                inflight: Default::default(),
                answers_failures: false,
            };
            host.request_text("mutating", &json!({}))
        });
        let queued = pump(shared).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while queued.queue.lock().items.is_empty() {
            assert!(std::time::Instant::now() < deadline, "never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        cancelled.cancel();
        loop {
            let raw = ish_ffi_pump_next(0, shared);
            if raw.is_null() {
                break;
            }
            let item: Value = serde_json::from_str(&text(raw)).unwrap();
            unsafe { ish_ffi_free(raw) };
            assert_ne!(item["name"], "mutating");
        }
        let error = call.join().unwrap().unwrap_err();
        assert!(error.contains("before the call started"), "{error}");
        assert_eq!(ish_ffi_pump_release(shared), 0);
    }

    /// A released pump gives what it holds to the hosts, but not a request that is over.
    #[test]
    fn a_released_pump_starts_no_request_that_is_over() {
        use crate::ffi::completion::CompletionHost;
        static STARTED: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn started(
            id: u64,
            name: *const c_char,
            _: *const c_char,
            _: *mut c_void,
        ) {
            STARTED.lock().push((id, text(name)));
        }
        let shared = ish_ffi_pump_create();
        let user = 9_200_003_usize;
        assert_eq!(
            ish_ffi_pump_route(shared, Some(started), user as *mut c_void),
            0
        );
        let host = CompletionHost {
            notify: started,
            user_data: user,
            token: None,
            timeout: Some(Duration::from_millis(20)),
            closed: tokio_util::sync::CancellationToken::new(),
            inflight: Default::default(),
            answers_failures: false,
        };
        assert!(host.request_text("late", &json!({})).is_err());
        assert_eq!(ish_ffi_pump_release(shared), 0);
        assert_eq!(*STARTED.lock(), [(0, "__ish_cancel".to_owned())]);
    }

    /// The host's thread ends while it streams a run: the stream closes, so the run does not wait for good
    /// for a consumer that is gone.
    #[test]
    fn a_run_does_not_wait_for_the_stream_of_a_host_that_has_ended() {
        use crate::ffi::{stream, uses};
        let opened = stream::dispatch("agent.stream.open", &json!({}))
            .unwrap()
            .unwrap();
        let handle = opened["stream"].as_str().unwrap().to_owned();
        let (events, run) = stream::attach(&handle, None).unwrap();
        let user = 9_200_004_usize;
        let named = handle.clone();
        std::thread::spawn(move || {
            let shared = ish_ffi_pump_create();
            assert_eq!(
                ish_ffi_pump_route(shared, Some(ended), user as *mut c_void),
                0
            );
            uses::spawned((ended as *const () as usize, user), vec![named]);
        })
        .join()
        .unwrap();
        let (over, ends) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for n in 0..=stream::STREAM_CAPACITY {
                events.push(json!({ "n": n }));
            }
            events.finish_and_wait_drained();
            let _ = over.send(());
        });
        ends.recv_timeout(Duration::from_secs(20))
            .expect("the run waits for a consumer that is gone");
        assert!(run.token.is_cancelled());
        uses::served((ended as *const () as usize, user));
        ish_ffi_pump_route(0, Some(ended), user as *mut c_void);
    }

    /// The host's environment ends (a Node worker that is terminated): a request it took and never
    /// answered fails, one it never took fails, and so does one made afterwards. An answered one stays answered.
    #[test]
    fn the_requests_of_a_routed_session_fail_once_its_host_has_ended() {
        use crate::ffi::completion::{finish, CompletionHost};
        let shared = ish_ffi_pump_create();
        let user = 9_100_001_usize;
        assert_eq!(
            ish_ffi_pump_route(shared, Some(ended), user as *mut c_void),
            0
        );
        let ask = move || {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let host = CompletionHost {
                    notify: ended,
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
        let target = pump(shared).unwrap();
        let queued = |count: usize| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while target.queue.lock().items.len() < count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the request never reached the pump"
                );
                std::thread::yield_now();
            }
        };
        let take = || {
            let raw = ish_ffi_pump_next(0, shared);
            let item: Value = serde_json::from_str(&text(raw)).unwrap();
            unsafe { ish_ffi_free(raw) };
            item["id"].as_u64().unwrap()
        };
        let wait = std::time::Duration::from_secs(20);
        let answered = ask();
        queued(1);
        assert_eq!(finish(take(), Ok("1".to_owned())), 0);
        assert_eq!(answered.recv_timeout(wait).unwrap().unwrap(), "1");
        let taken = ask();
        queued(1);
        take();
        assert_eq!(target.asked.lock().len(), 1, "an answered request is kept");
        let left = ask();
        queued(1);
        assert_eq!(ish_ffi_pump_release(shared), 0);
        for request in [taken, left, ask()] {
            let answer = request
                .recv_timeout(wait)
                .expect("a request waits for a host that ended");
            assert!(answer.unwrap_err().contains("stopped serving"));
        }
    }

    /// The watcher ends when the host says that it cannot be woken any more.
    #[test]
    fn the_watcher_ends_with_its_host() {
        let shared = ish_ffi_pump_create();
        let (told, wakes) = std::sync::mpsc::channel();
        assert_eq!(watch(shared, move || told.send(()).is_err()), 0);
        let target = pump(shared).unwrap();
        assert!(target.push_open((json!({"name": "a"}), None)));
        let wait = std::time::Duration::from_secs(20);
        wakes.recv_timeout(wait).expect("the watcher never called");
        assert_eq!(
            wakes.recv_timeout(wait),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(ish_ffi_pump_release(shared), 0);
    }

    /// A thread that waits on its own pump and a shared one takes what either holds: the request of a
    /// session routed to the shared pump while it blocks, and its own call's end. With no pump of its
    /// own it takes what the shared pump holds without blocking, and the watcher hears of every item.
    #[test]
    fn a_thread_takes_from_its_own_pump_and_a_shared_one() {
        let shared = ish_ffi_pump_create();
        let wakes: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
        let watched = watch(shared, || {
            wakes.fetch_add(1, Ordering::SeqCst);
            true
        });
        assert_eq!(watched, 0);
        assert!(ish_ffi_pump_next(0, shared).is_null());
        assert_eq!(
            ish_ffi_pump_route(shared, Some(never), 5_001 as *mut c_void),
            0
        );
        let (first, second) = (Asked::new(), Asked::new());
        assert!(routed(never, 5_001, first.id, "__ish_storage", "{}"));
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
        assert_eq!(
            (&item["id"], &item["session"]),
            (&json!(first.id), &json!(5_001))
        );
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
        assert!(routed(never, 5_001, second.id, "__ish_storage", "{}"));
        let item = taken_items.recv_timeout(wait).unwrap().unwrap();
        assert_eq!(
            (&item["routed"], &item["id"]),
            (&json!(true), &json!(second.id))
        );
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
    fn a_spawn_that_fails_beside_another_leaves_no_number_to_two_calls() {
        use std::sync::mpsc;
        let pump = ish_ffi_pump_create();
        let spawn = move |token: u64| {
            let entry = CString::new("ish_ffi_call").unwrap();
            let schema = CString::new(r#"{"operation":"abi.schema","payload":{}}"#).unwrap();
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), schema.as_ptr(), 0, token, 0, 0) }
        };
        // The first spawn waits, its number taken, until the second one is through, or for as long as
        // the second one is held back by it.
        let (numbered, is_numbered) = mpsc::channel();
        let (other_done, is_other_done) = mpsc::channel::<()>();
        let gate = parking_lot::Mutex::new(Some((numbered, is_other_done)));
        super::super::test_pause::set("pump.spawn.numbered", &pump.to_string(), move || {
            let taken = gate.lock().take();
            if let Some((numbered, is_other_done)) = taken {
                numbered.send(()).unwrap();
                let _ = is_other_done.recv_timeout(std::time::Duration::from_secs(2));
            }
        });
        // No such token: the call does not start.
        let failing = std::thread::spawn(move || spawn(u64::MAX));
        is_numbered.recv().unwrap();
        let other = std::thread::spawn(move || {
            let status = spawn(0);
            let _ = other_done.send(());
            status
        });
        assert_eq!(failing.join().unwrap(), 2);
        assert_eq!(other.join().unwrap(), 0);
        assert_eq!(spawn(0), 0);
        let mut numbers: Vec<u64> = (0..2)
            .map(|_| next(pump)["call"].as_u64().unwrap())
            .collect();
        numbers.sort_unstable();
        assert_eq!(numbers, [1, 2]);
        super::super::test_pause::clear(&pump.to_string());
        assert_eq!(ish_ffi_pump_release(pump), 0);
    }

    /// A call that no thread can be started for drops its pins, which closes a handle released
    /// meanwhile and so runs the host's close: a close that spawns on the same pump is not held up.
    #[test]
    fn the_close_a_failed_spawn_runs_can_spawn_on_the_same_pump() {
        use std::os::raw::{c_char, c_void};
        use std::sync::mpsc;
        unsafe extern "C" fn storage(
            _: *const c_char,
            _: *mut *const c_char,
            _: *mut c_void,
        ) -> i32 {
            1
        }
        unsafe extern "C" fn free(_: *const c_char, _: *mut c_void) {}
        /// Spawns on the pump `user_data` names, from a thread of its own so that a held lock fails
        /// the test instead of hanging it.
        unsafe extern "C" fn close(user_data: *mut c_void) {
            let seen = &*(user_data as *const (u64, mpsc::Sender<bool>));
            let pump = seen.0;
            let (done, is_done) = mpsc::channel();
            std::thread::spawn(move || {
                let entry = CString::new("ish_ffi_call").unwrap();
                let schema = CString::new(r#"{"operation":"abi.schema","payload":{}}"#).unwrap();
                let status = unsafe {
                    ish_ffi_pump_spawn(pump, entry.as_ptr(), schema.as_ptr(), 0, 0, 0, 0)
                };
                let _ = done.send(status == 0);
            });
            let spawned = is_done.recv_timeout(std::time::Duration::from_secs(5));
            seen.1.send(spawned == Ok(true)).unwrap();
        }
        let pump = ish_ffi_pump_create();
        let (closed, was_closed) = mpsc::channel();
        let seen = Box::leak(Box::new((pump, closed)));
        let opened = unsafe {
            crate::ffi::c_api::ish_ffi_persistence_open_connector(
                std::ptr::null(),
                Some(storage),
                Some(free),
                Some(close),
                seen as *mut (u64, mpsc::Sender<bool>) as *mut c_void,
            )
        };
        let envelope: Value = serde_json::from_str(&text(opened)).unwrap();
        unsafe { ish_ffi_free(opened) };
        let handle = envelope["data"]["handle"].as_str().unwrap().to_string();
        let released = handle.clone();
        super::super::test_pause::set("spawn.pinned", &handle, move || {
            crate::ffi::handles::release_handle(crate::ffi::global_registry(), &released)
                .expect("released");
        });
        let entry = CString::new("ish_ffi_call").unwrap();
        let payload = CString::new(
            json!({"operation": "persistence.records.get", "payload": {"handle": handle}})
                .to_string(),
        )
        .unwrap();
        // As when the process has no thread left: neither the call's nor one to close the handle on, so
        // the close runs on the thread that spawns.
        let refused = [
            super::super::test_pause::refuse_threads("ish-spawned-call"),
            super::super::test_pause::refuse_threads("ish-handle-release"),
        ];
        assert_eq!(
            unsafe { ish_ffi_pump_spawn(pump, entry.as_ptr(), payload.as_ptr(), 0, 0, 0, 0) },
            4
        );
        drop(refused);
        super::super::test_pause::clear(&handle);
        assert_eq!(was_closed.try_recv(), Ok(true));
        // The call that did not start took no number.
        assert_eq!(next(pump)["call"], 1);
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

    /// A pumped stream spawns a call for every pull, each naming the same stream: it is kept once.
    #[test]
    fn a_pump_keeps_each_handle_its_calls_name_once() {
        let pump_id = ish_ffi_pump_create();
        let entry = CString::new("ish_ffi_call").unwrap();
        let payload = CString::new(
            json!({"operation": "agent.stream.demand", "payload": {"stream": "agent_stream_named"}})
                .to_string(),
        )
        .unwrap();
        for _ in 0..3 {
            let status = unsafe {
                ish_ffi_pump_spawn(pump_id, entry.as_ptr(), payload.as_ptr(), 0, 0, 0, 0)
            };
            assert_eq!(status, 0);
            assert_eq!(next(pump_id)["name"], "__ish_done");
        }
        assert_eq!(super::pump(pump_id).unwrap().names.lock().len(), 1);
        assert_eq!(ish_ffi_pump_release(pump_id), 0);
    }

    /// A release while the run still sends events closes the forwarded stream, whether the forwarder waits
    /// for the next event, the host holds one, or the forwarder has not started yet. One that reached its
    /// end is left alone.
    #[test]
    fn a_released_pump_closes_the_streams_it_still_forwards() {
        use crate::ffi::stream;
        use std::time::{Duration, Instant};
        let open = || {
            stream::dispatch("agent.stream.open", &json!({}))
                .unwrap()
                .unwrap()["stream"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let cancelled = |token: &tokio_util::sync::CancellationToken| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !token.is_cancelled() {
                assert!(
                    Instant::now() < deadline,
                    "the released pump left its stream open"
                );
                std::thread::yield_now();
            }
        };
        for (held, started_first) in [(false, true), (true, true), (false, false)] {
            let pump_id = ish_ffi_pump_create();
            let handle = open();
            let (producer, run) = stream::attach(&handle, None).unwrap();
            let start = forward_stream(super::pump(pump_id).unwrap(), handle.clone()).unwrap();
            if started_first {
                start.send(()).unwrap();
                // The forwarder is at work once the run sees it pull.
                producer.wait_started();
                if held {
                    producer.push(json!({"n": 1}));
                    assert_eq!(next(pump_id)["event"], json!({"n": 1}).to_string());
                }
                assert_eq!(ish_ffi_pump_release(pump_id), 0);
            } else {
                assert_eq!(ish_ffi_pump_release(pump_id), 0);
                start.send(()).unwrap();
            }
            cancelled(&run.token);
            // Nothing more is taken, and the run ends without a consumer to wait for.
            producer.push(json!({"n": 2}));
            producer.finish_and_wait_drained();
            let end = stream::dispatch("agent.stream.advance", &stream::behind(handle.as_str()))
                .unwrap()
                .unwrap();
            assert!(end["event"].is_null(), "{end}");
        }
        // The end was reached: the release has nothing to close.
        let pump_id = ish_ffi_pump_create();
        let handle = open();
        let (producer, run) = stream::attach(&handle, None).unwrap();
        forward_stream(super::pump(pump_id).unwrap(), handle)
            .unwrap()
            .send(())
            .unwrap();
        producer.wait_started();
        producer.finish_and_wait_drained();
        let target = super::pump(pump_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !target.queue.lock().forwarded.is_empty() {
            assert!(Instant::now() < deadline, "the forwarder never ended");
            std::thread::yield_now();
        }
        assert_eq!(ish_ffi_pump_release(pump_id), 0);
        assert!(!run.token.is_cancelled());
    }

    /// Request ids of no request Rust made: one it made and ended is not delivered at a release.
    const NEVER_ISSUED: u64 = 1 << 40;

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
                        for id in NEVER_ISSUED..NEVER_ISSUED + 50 {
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
        let asked = Asked::new();
        assert!(routed(never, 4_002, asked.id, "s", "{}"));
        assert_eq!(next(newer)["id"], json!(asked.id));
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
                        for id in NEVER_ISSUED..NEVER_ISSUED + 50 {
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
        let asked = Asked::new();
        assert!(routed(never, 77, asked.id, "__ish_storage", "{}"));
        assert!(!routed(never, 78, asked.id, "__ish_storage", "{}"));
        let request = next(pump);
        assert_eq!(
            (request["id"].as_u64(), request["name"].as_str()),
            (Some(asked.id), Some("__ish_storage"))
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
        let asked = Asked::new();
        let id = asked.id;
        let request = std::thread::spawn(move || {
            flag.store(true, Ordering::SeqCst);
            routed(never, 4_100, id, "s", "{}")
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
        assert_eq!(next(newer)["id"], json!(asked.id));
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

    unsafe extern "C" fn unheeded(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}

    /// The entries the registry keeps for `pump`: its own and the routes to it.
    fn entries(pump: u64) -> usize {
        let routes = registry().routes.lock();
        let routed = routes.values().filter(|target| **target == pump).count();
        routed + usize::from(registry().pumps.lock().contains_key(&pump))
    }

    fn ask(pump: u64, action: &str, call: u64) {
        host_pump(json!({"action": action, "pump": pump, "call": call})).unwrap();
    }

    #[test]
    fn a_released_pump_leaves_no_entry_once_its_blocked_calls_were_waited_for() {
        // nothing is waited for (a loop left): released at once
        let left = ish_ffi_pump_create();
        let answer = host_pump(json!({"action": "release", "pump": left})).unwrap();
        assert_eq!(answer["released"], true);
        assert_eq!(entries(left), 0);

        // two blocked calls and a routed session: the release waits for the last of them
        let pump = ish_ffi_pump_create();
        let user = std::ptr::without_provenance_mut(usize::try_from(pump).unwrap());
        assert_eq!(ish_ffi_pump_route(pump, Some(unheeded), user), 0);
        ask(pump, "await", 2);
        ask(pump, "await", 3);
        ask(pump, "release", 0);
        let spawn = json!({"pump": pump, "entry": "ish_ffi_call", "payload": "{}", "token": 0, "handlers": 0});
        assert_eq!(host_pump_spawn(spawn).unwrap()["status"], 5, "a new call");
        ask(pump, "got", 3);
        assert_eq!(entries(pump), 2);
        ask(pump, "got", 2);
        assert_eq!(entries(pump), 0);

        // the host never comes back: its thread's end removes it
        let abandoned = std::thread::spawn(|| {
            let pump = ish_ffi_pump_create();
            ask(pump, "await", 2);
            ask(pump, "release", 0);
            pump
        })
        .join()
        .unwrap();
        assert_eq!(entries(abandoned), 0);
    }

    #[test]
    fn a_final_notice_is_handed_to_the_wait_for_its_call_whichever_took_it() {
        let id = ish_ffi_pump_create();
        let held = pump(id).unwrap();
        let ended = |call: u64| {
            let notice =
                json!({"id": 0, "name": "__ish_done", "args": call.to_string(), "call": call});
            assert!(held.push_open((notice, None)));
            held.take().expect("the notice is taken");
        };
        let asked = |action: &str, call: u64| {
            host_pump(json!({"action": action, "pump": id, "call": call})).unwrap()["done"].clone()
        };
        // two nested waits and the run: the innermost takes every notice, in any order
        assert_eq!(asked("await", 2), Value::Null);
        assert_eq!(asked("await", 3), Value::Null);
        ended(2);
        ended(1);
        ended(3);
        assert_eq!(asked("await", 3), "3");
        ask(id, "got", 3);
        assert_eq!(asked("await", 2), "2");
        assert_eq!(asked("run", 0), "1");
        // a release asked while both waited leaves the outer one its notice until it ended its wait
        ask(id, "release", 0);
        assert_eq!(asked("await", 2), "2");
        ask(id, "got", 2);
        assert_eq!(entries(id), 0);
        // a notice nobody waits for is not kept
        let other = ish_ffi_pump_create();
        let held = pump(other).unwrap();
        let notice = json!({"id": 0, "name": "__ish_done", "args": "4", "call": 4});
        assert!(held.push_open((notice, None)));
        held.take().expect("the notice is taken");
        assert!(held.finals.lock().is_empty());
        ask(other, "release", 0);
    }
}

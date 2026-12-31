//! The drop of the last SDK reference to an object sends `handle.release`: an object no core user pins closes at once, a clone keeps it
//! open, a fleet whose handler is still running is released without waiting for it, and a release after `close()` is harmless.

use crate::runtime::native_call;
use crate::{Cancellation, Context, ContextOptions, Fleet, FleetOptions, Subagent};
use serde_json::{json, Map, Value as Json};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Whether Rust still knows the context handle `id` (asked by id, past the SDK object).
fn context_open(id: &str) -> bool {
    native_call(
        "context.get",
        &json!({"handle": id, "key": "k"}).to_string(),
    )
    .is_ok()
}

/// Whether Rust still serves the fleet handle `id` (asked by id).
fn fleet_open(id: &str) -> bool {
    native_call("async_fleet.list", &json!({"handle": id}).to_string()).is_ok()
}

/// What Rust answers a `handle.release` of `id` with: whether that call closed it.
fn release(id: &str) -> bool {
    native_call("handle.release", &json!({"handle": id}).to_string()).unwrap()["closed"]
        .as_bool()
        .unwrap()
}

#[test]
fn dropping_the_last_reference_to_an_object_releases_its_handle() {
    let context = Context::new(ContextOptions::new()).unwrap();
    let id = context.handle_id().unwrap();
    let clone = context.clone();
    drop(context);
    assert!(
        context_open(&id),
        "dropping one clone released the handle another clone still uses"
    );
    clone.set("k", 1).unwrap();
    drop(clone);
    assert!(
        !context_open(&id),
        "the handle of a dropped object no core user pins stayed open"
    );
}

#[test]
fn dropping_a_fleet_whose_handler_is_running_returns_at_once_and_releases_it() {
    let (started, began) = mpsc::channel::<()>();
    let (release_handler, released) = mpsc::channel::<()>();
    let (started, released) = (Mutex::new(started), Mutex::new(released));
    let worker = Subagent::new(
        "worker",
        "Blocks until released.",
        move |_: Map<String, Json>, _: Cancellation| -> Result<Json, crate::errors::Error> {
            let _ = started.lock().unwrap().send(());
            let _ = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(60));
            Ok(json!("done"))
        },
    );
    let fleet = Fleet::new([worker], FleetOptions::new()).unwrap();
    let id = fleet.handle_id().unwrap();
    fleet.launch("worker", "p").unwrap();
    began
        .recv_timeout(Duration::from_secs(20))
        .expect("the job never started");
    // Well under the 10 s a close waits for a cancelled handler (CANCELLED_CALL_GRACE): a drop that closed would still be waiting.
    let (dropped, done) = mpsc::channel();
    std::thread::spawn(move || {
        drop(fleet);
        let _ = dropped.send(());
    });
    let outcome = done.recv_timeout(Duration::from_secs(5));
    let deadline = Instant::now() + Duration::from_secs(5);
    while fleet_open(&id) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let open = fleet_open(&id);
    let _ = release_handler.send(());
    assert!(
        outcome.is_ok(),
        "dropping the fleet waited for its running handler"
    );
    assert!(!open, "the dropped fleet stayed open while its handler ran");
}

#[test]
fn releasing_a_handle_after_its_close_is_harmless() {
    // A release of a closed handle (the drop of an object closed before) answers closed=false, every time, and touches no other handle;
    // the closed object stays closed.
    let first = Context::new(ContextOptions::new()).unwrap();
    let id = first.handle_id().unwrap();
    first.close().unwrap();
    let second = Context::new(ContextOptions::new()).unwrap();
    second.set("k", 1).unwrap();
    assert!(
        !release(&id) && !release(&id),
        "a release of the closed handle answered closed"
    );
    assert_eq!(first.get("k").unwrap_err().code(), Some("handle_closed"));
    drop(first);
    assert_eq!(
        second.get("k").unwrap().map(|entry| entry.value),
        Some(json!(1))
    );
    assert!(
        !release(&id),
        "a release of the closed handle answered closed"
    );
    second.close().unwrap();
}

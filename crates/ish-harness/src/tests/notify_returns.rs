//! Rust's notify returns at once: the user code a notice triggers (a handler's on-cancel callbacks, a closed hook) runs on a
//! thread of its own, never on the thread that delivers the notice.

use crate::runtime::{notify, Route, Session, Work};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

#[test]
fn on_cancel_callbacks_and_the_closed_hook_run_off_the_notifying_thread() {
    let (ran, seen) = mpsc::channel::<(&'static str, ThreadId)>();
    let (registered, ready) = mpsc::channel::<()>();
    let (on_cancel, registered) = (Mutex::new(ran.clone()), Mutex::new(registered));
    let route: Route = Arc::new(move |_, _, cancel, _| {
        let sender = on_cancel.lock().unwrap().clone();
        let _unsubscribe = cancel.on_cancel(move || {
            let _ = sender.send(("cancel", std::thread::current().id()));
        });
        let _ = registered.lock().unwrap().send(());
        let _ = cancel.wait(Some(10.0));
        Work::Ready(Ok(Json::Null))
    });
    let session = Session::new(
        HashMap::from([("work".to_string(), route)]),
        None,
        true,
        vec!["__ish_test_closed".to_string()],
    );
    session.on_closed(Box::new(move || {
        let _ = ran.send(("closed", std::thread::current().id()));
    }));
    let user_data = session.user_data(); // the count the closed notice releases
    let names = [
        "work",
        "{}",
        "__ish_cancel",
        &format!("{{\"id\":{}}}", super::cancel_notice::NEVER_ISSUED),
        "__ish_test_closed",
    ]
    .map(|text| CString::new(text).unwrap());
    unsafe {
        notify(
            super::cancel_notice::NEVER_ISSUED,
            names[0].as_ptr(),
            names[1].as_ptr(),
            user_data,
        )
    };
    ready
        .recv_timeout(Duration::from_secs(10))
        .expect("the handler never ran");
    unsafe {
        notify(0, names[2].as_ptr(), names[3].as_ptr(), user_data);
        notify(0, names[4].as_ptr(), names[1].as_ptr(), user_data);
    }
    let here = std::thread::current().id();
    for _ in 0..2 {
        let (what, thread) = seen
            .recv_timeout(Duration::from_secs(10))
            .expect("a hook never ran");
        assert_ne!(
            thread, here,
            "the {what} hook ran on the thread that delivered the notice"
        );
    }
}

//! A `__ish_cancel` notice delivered right after the request it names reaches the handler: the request is registered on the
//! notifying thread, not by its worker.

use crate::runtime::{notify, Route, Session, Work};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn a_cancel_notice_delivered_right_after_its_request_reaches_the_handler() {
    let (seen, answer) = std::sync::mpsc::channel();
    let seen = Mutex::new(seen);
    let route: Route = Arc::new(move |_, _, cancel, _| {
        let cancelled = cancel.wait(Some(5.0)).unwrap_or(false);
        let _ = seen.lock().map(|seen| seen.send(cancelled));
        Work::Ready(Ok(Json::Null))
    });
    let session = Session::new(
        HashMap::from([("work".to_string(), route)]),
        None,
        true,
        Vec::new(),
    );
    let user_data = session.user_data();
    let (work, request, cancel_name, cancel_args) = (
        CString::new("work").unwrap(),
        CString::new("{}").unwrap(),
        CString::new("__ish_cancel").unwrap(),
        CString::new("{\"id\":7}").unwrap(),
    );
    unsafe {
        notify(7, work.as_ptr(), request.as_ptr(), user_data);
        notify(0, cancel_name.as_ptr(), cancel_args.as_ptr(), user_data);
    }
    let cancelled = answer.recv_timeout(Duration::from_secs(10));
    unsafe { Arc::decrement_strong_count(user_data as *const Session) };
    assert!(cancelled.unwrap_or(false), "the handler's Cancellation was not cancelled by a notice delivered right after its request");
}

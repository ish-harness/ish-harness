//! A `__ish_cancel` notice delivered right after the request it names reaches the handler: the request is registered on the
//! notifying thread, not by its worker.

use crate::runtime::{notify, Route, Session, Work};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// An id no request has: a request that is over is not started.
pub(super) const NEVER_ISSUED: u64 = 1 << 62;

/// Rust can give a request up before its thread runs: its function is not started.
#[test]
fn a_request_that_is_over_before_its_thread_runs_starts_no_handler() {
    let model = |_: crate::types::HostModelRequest, _: crate::ModelChunks| {
        Ok(crate::types::ModelResponse::new().content("done"))
    };
    crate::Agent::new().model_handler(model).run("x").unwrap();
    // Request 1 may be that of a test that runs beside this one: it ends with its test.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while ish_core::ffi::ish_ffi_callback_on_loop(1, 0) != 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "request 1 is not over"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let (ran, seen) = std::sync::mpsc::channel();
    let ran = Mutex::new(ran);
    let route: Route = Arc::new(move |name, _, _, _| {
        let _ = ran.lock().unwrap().send(name.to_string());
        Work::Ready(Ok(Json::Null))
    });
    let session = Session::new(HashMap::new(), Some(route), Vec::new());
    let user_data = session.user_data();
    unsafe {
        for _ in 0..20 {
            notify(1, c"work".as_ptr(), c"{}".as_ptr(), user_data);
        }
        notify(NEVER_ISSUED, c"last".as_ptr(), c"{}".as_ptr(), user_data);
    }
    let first = seen.recv_timeout(Duration::from_secs(10));
    let second = seen.recv_timeout(Duration::from_millis(200));
    unsafe { Arc::decrement_strong_count(user_data as *const Session) };
    assert_eq!(first.as_deref(), Ok("last"));
    assert!(
        second.is_err(),
        "the function of a request that is over was started"
    );
}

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
        Vec::new(),
    );
    let user_data = session.user_data();
    let (work, request, cancel_name, cancel_args) = (
        CString::new("work").unwrap(),
        CString::new("{}").unwrap(),
        CString::new("__ish_cancel").unwrap(),
        CString::new(format!("{{\"id\":{NEVER_ISSUED}}}")).unwrap(),
    );
    unsafe {
        notify(NEVER_ISSUED, work.as_ptr(), request.as_ptr(), user_data);
        notify(0, cancel_name.as_ptr(), cancel_args.as_ptr(), user_data);
    }
    let cancelled = answer.recv_timeout(Duration::from_secs(10));
    unsafe { Arc::decrement_strong_count(user_data as *const Session) };
    assert!(cancelled.unwrap_or(false), "the handler's Cancellation was not cancelled by a notice delivered right after its request");
}

#[test]
fn a_callback_that_panics_on_a_cancel_notice_is_one_warning_and_the_others_run() {
    use super::pull_fault::{warnings_of, UNHEARD};
    let name = "a_callback_that_panics_on_a_cancel_notice_is_one_warning_and_the_others_run";
    let written = warnings_of(name, || {
        let (registered, is_registered) = std::sync::mpsc::channel();
        let (second, ran) = std::sync::mpsc::channel();
        let ends = Mutex::new((registered, second));
        let route: Route = Arc::new(move |_, _, cancel, _| {
            let (registered, second) = ends.lock().unwrap().clone();
            let _ = cancel.on_cancel(|| panic!("first callback"));
            let _ = cancel.on_cancel(move || {
                let _ = second.send(());
            });
            let _ = registered.send(());
            let _ = cancel.wait(Some(10.0));
            Work::Ready(Ok(Json::Null))
        });
        let session = Session::new(
            HashMap::from([("work".to_string(), route)]),
            None,
            Vec::new(),
        );
        let user_data = session.user_data();
        let (work, request, cancel_name, cancel_args) = (
            CString::new("work").unwrap(),
            CString::new("{}").unwrap(),
            CString::new("__ish_cancel").unwrap(),
            CString::new(format!("{{\"id\":{NEVER_ISSUED}}}")).unwrap(),
        );
        unsafe { notify(NEVER_ISSUED, work.as_ptr(), request.as_ptr(), user_data) };
        is_registered
            .recv_timeout(Duration::from_secs(10))
            .expect("the handler did not run");
        unsafe { notify(0, cancel_name.as_ptr(), cancel_args.as_ptr(), user_data) };
        ran.recv_timeout(Duration::from_secs(10))
            .expect("the second callback did not run");
        unsafe { Arc::decrement_strong_count(user_data as *const Session) };
    });
    if let Some(written) = written {
        assert_eq!(written.matches(UNHEARD).count(), 1, "{written}");
        assert!(
            written
                .lines()
                .any(|line| line.contains(UNHEARD) && line.contains("first callback")),
            "{written}"
        );
    }
}

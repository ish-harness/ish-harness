//! The Cancellation a handler receives reads its call's token too: once the call is cancelled, `wait` returns at once and
//! `on_cancel` runs at once, before (or without) the request's own cancel notice.

use crate::runtime::Cancellation;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn a_handlers_wait_and_on_cancel_see_a_call_that_is_already_cancelled() {
    let call = Cancellation::new();
    call.cancel();
    let request = Cancellation::of_request(call.token_id()).unwrap();
    let began = Instant::now();
    assert!(request.wait(Some(10.0)).unwrap());
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "wait slept although the call was cancelled"
    );
    let ran = Arc::new(AtomicBool::new(false));
    let seen = ran.clone();
    let _unsubscribe = request.on_cancel(move || seen.store(true, Ordering::SeqCst));
    assert!(
        ran.load(Ordering::SeqCst),
        "on_cancel did not run although the call was cancelled"
    );
}

/// The call can end, and its token be released, while `wait` reads it: the request's own notice follows at once, so `wait` never
/// answers "not cancelled" in between. The rounds race the release against the read: a round can miss the moment, so this test may pass
/// on a `wait` that reads twice, but it never fails on a right one.
#[test]
fn a_wait_during_which_the_cancelled_call_ends_reports_the_cancel() {
    for round in 0..20_000 {
        let call = Cancellation::new();
        call.cancel();
        let request = Cancellation::of_request(call.token_id()).unwrap();
        let (waiting, about_to_wait) = (request.clone(), Arc::new(AtomicBool::new(false)));
        let started = about_to_wait.clone();
        let waiter = std::thread::spawn(move || {
            started.store(true, Ordering::SeqCst);
            waiting.wait(Some(10.0)).unwrap()
        });
        while !about_to_wait.load(Ordering::SeqCst) {
            std::hint::spin_loop();
        }
        // The release lands at another point of the wait in each round.
        for _ in 0..round % 2_000 {
            std::hint::spin_loop();
        }
        drop(call);
        for _ in 0..500 {
            std::hint::spin_loop();
        }
        request.cancel();
        assert!(waiter.join().unwrap(), "round {round}");
    }
}

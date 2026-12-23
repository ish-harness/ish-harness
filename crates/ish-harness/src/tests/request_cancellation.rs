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
    let request = Cancellation::of_request(call.token_id());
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

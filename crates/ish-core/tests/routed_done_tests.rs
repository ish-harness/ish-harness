//! A spawned call of a routed session hands out its notices and its `__ish_done` on the pump, in the
//! order it made them: a request still pending when the run is cancelled gets `__ish_cancel` before
//! the host hears that the call is over.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::{
    ish_ffi_cancellation_token_cancel_id, ish_ffi_cancellation_token_create, ish_ffi_free,
    ish_ffi_pump_create, ish_ffi_pump_next, ish_ffi_pump_release, ish_ffi_pump_route,
    ish_ffi_spawn_completion,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static DIRECT: AtomicUsize = AtomicUsize::new(0);

/// Counts what reaches the host's own callback: a routed session's notifications never do.
unsafe extern "C" fn notify(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
    DIRECT.fetch_add(1, Ordering::SeqCst);
}

/// The next notification of `shared`, polled until one is there.
fn next(shared: u64) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let raw = ish_ffi_pump_next(0, shared);
        if !raw.is_null() {
            let item = serde_json::from_str(unsafe { CStr::from_ptr(raw) }.to_str().unwrap());
            unsafe { ish_ffi_free(raw) };
            return item.unwrap();
        }
        assert!(Instant::now() < deadline, "no notification arrived");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_routed_call_that_ends_with_a_request_pending_queues_the_cancel_before_the_end() {
    let payload = CString::new(
        serde_json::json!({
            "name": "routed",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture"},
        })
        .to_string(),
    )
    .unwrap();
    let pump = ish_ffi_pump_create();
    let user = std::ptr::without_provenance_mut::<c_void>(7);
    assert_eq!(ish_ffi_pump_route(pump, Some(notify), user), 0);
    let token = ish_ffi_cancellation_token_create();
    // The model handler mask of an agent run.
    let status = unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_agent_run_completion_v2".as_ptr(),
            payload.as_ptr(),
            None,
            Some(notify),
            user,
            token,
            0,
            1 << 2,
        )
    };
    assert_eq!(status, 0);
    let request = next(pump);
    assert_ne!(request["id"], 0, "{request}");
    assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
    assert_eq!(next(pump)["name"], "__ish_cancel");
    assert_eq!(next(pump)["name"], "__ish_done");
    assert_eq!(DIRECT.load(Ordering::SeqCst), 0);
    assert_eq!(ish_ffi_pump_release(pump), 0);
}

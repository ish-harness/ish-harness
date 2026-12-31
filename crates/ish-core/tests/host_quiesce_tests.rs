//! `ish_ffi_host_quiesce` is for a host runtime that is shutting down while a run is still alive (a
//! Python interpreter that finalizes): it ends the calls that are still open with an error, and once
//! it returned, Rust never calls a host's `notify` again.
//! It holds for the whole process and for good, so this test has a test binary of its own.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::{
    ish_ffi_callback_complete, ish_ffi_cancellation_token_cancel_id,
    ish_ffi_cancellation_token_create, ish_ffi_free, ish_ffi_host_quiesce,
    ish_ffi_persistence_open_connector_completion, ish_ffi_spawn_completion,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static QUIESCED: AtomicBool = AtomicBool::new(false);
static LATE_CALLS: AtomicUsize = AtomicUsize::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicUsize = AtomicUsize::new(0);
static ENVELOPE: Mutex<String> = Mutex::new(String::new());

/// Holds the model request back (a handler that never answers) and counts every call made after the
/// quiesce returned.
unsafe extern "C" fn notify(id: u64, name: *const c_char, args: *const c_char, _: *mut c_void) {
    if QUIESCED.load(Ordering::SeqCst) {
        LATE_CALLS.fetch_add(1, Ordering::SeqCst);
    }
    if id != 0 {
        HELD.store(id, Ordering::SeqCst);
    } else if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
        DONE.fetch_add(1, Ordering::SeqCst);
        *ENVELOPE.lock().unwrap() = CStr::from_ptr(args).to_string_lossy().into_owned();
    }
}

fn eventually(check: impl Fn() -> bool) -> bool {
    (0..2000).any(|_| {
        let held = check();
        if !held {
            std::thread::sleep(Duration::from_millis(5));
        }
        held
    })
}

/// `ish_ffi_spawn_completion`'s status once the hosts are quiesced.
const SPAWN_HOSTS_QUIESCED: i32 = 6;

/// The model handler mask of an agent run (`handlers` of the completion entry points).
const HANDLER_MODEL: u32 = 1 << 2;

#[test]
fn a_quiesced_process_never_calls_a_host_again() {
    let payload = CString::new(
        serde_json::json!({
            "name": "quiesce",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture"},
        })
        .to_string(),
    )
    .unwrap();
    let token = ish_ffi_cancellation_token_create();
    let spawn = || unsafe {
        ish_ffi_spawn_completion(
            c"ish_ffi_agent_run_completion_v2".as_ptr(),
            payload.as_ptr(),
            None,
            Some(notify),
            std::ptr::null_mut(),
            token,
            0,
            HANDLER_MODEL,
        )
    };
    assert_eq!(spawn(), 0);
    assert!(
        eventually(|| HELD.load(Ordering::SeqCst) != 0),
        "the model request never reached the host"
    );
    let held = HELD.load(Ordering::SeqCst);

    ish_ffi_host_quiesce();
    QUIESCED.store(true, Ordering::SeqCst);

    // The open call ended before the quiesce returned, as a call spawned later is refused.
    assert_eq!(DONE.load(Ordering::SeqCst), 1);
    let envelope: serde_json::Value =
        serde_json::from_str(&ENVELOPE.lock().unwrap()).expect("the answer is an envelope");
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["code"], "spawn_failed", "{envelope}");
    assert_eq!(envelope["details"]["status"], SPAWN_HOSTS_QUIESCED);

    // Everything that makes Rust notify a live call: its cancellation (the pending request's
    // `__ish_cancel`, and the end of the call), a late answer, and a new call's first request.
    assert_eq!(ish_ffi_cancellation_token_cancel_id(token), 0);
    let _ = unsafe { ish_ffi_callback_complete(held, c"{}".as_ptr()) };
    assert_eq!(
        spawn(),
        SPAWN_HOSTS_QUIESCED,
        "nothing that would call the host is started"
    );
    // A retained open is refused with a catalogue code.
    let answer = unsafe {
        let out = ish_ffi_persistence_open_connector_completion(
            c"{}".as_ptr(),
            Some(notify),
            std::ptr::null_mut(),
            0,
        );
        let text = CStr::from_ptr(out).to_string_lossy().into_owned();
        ish_ffi_free(out);
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    assert_eq!(answer["code"], "interrupted", "{answer}");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        LATE_CALLS.load(Ordering::SeqCst),
        0,
        "Rust called the host after the quiesce returned"
    );
    assert_eq!(DONE.load(Ordering::SeqCst), 1, "a call ends once");
}

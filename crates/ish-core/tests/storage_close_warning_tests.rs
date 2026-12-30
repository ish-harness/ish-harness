//! What a connector store says on stderr when it closes: nothing after `ish_ffi_host_quiesce`, whose close request is
//! cancelled on purpose, nothing when the caller of the close receives the failure, and one warning when nobody does.
//! No subscriber is set, so each case runs in a process of its own and its stderr is read.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::c_api::{ish_ffi_host_quiesce, ish_ffi_persistence_open_connector_completion};
use ish_core::ffi::{ish_ffi_callback_fail, ish_ffi_free, ish_invoke_json};
use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr};

const CASE: &str = "ISH_STORAGE_CLOSE_CASE";
const WARNING: &str = "ish: warning: storage connector close failed";

unsafe extern "C" fn fails_the_close(
    id: u64,
    name: *const c_char,
    _: *const c_char,
    _: *mut c_void,
) {
    if id != 0 && CStr::from_ptr(name).to_bytes() == b"__ish_storage_close" {
        ish_ffi_callback_fail(id, c"the disk is gone".as_ptr());
    }
}

/// Opens a connector store, closes it with `operation` and answers what the close said.
fn close_a_store(operation: &str, quiesce_first: bool) -> Value {
    let handle = unsafe {
        let text = ish_ffi_persistence_open_connector_completion(
            c"{}".as_ptr(),
            Some(fails_the_close),
            std::ptr::null_mut(),
            0,
        );
        let opened: Value = serde_json::from_str(&CStr::from_ptr(text).to_string_lossy()).unwrap();
        ish_ffi_free(text);
        assert_eq!(opened["ok"], true, "{opened}");
        opened["data"]["handle"].clone()
    };
    if quiesce_first {
        ish_ffi_host_quiesce();
    }
    let request = json!({ "handle": handle }).to_string();
    serde_json::from_str(&ish_invoke_json(operation, &request)).unwrap()
}

/// The stderr of this test program run for `case` alone.
fn stderr_of(case: &str) -> String {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_case_of_its_own_process", "--nocapture"])
        .env(CASE, case)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&child.stderr).into_owned();
    assert!(child.status.success(), "{case}: {stderr}");
    stderr
}

/// Does nothing unless one of the tests below runs it in a process of its own.
#[test]
fn a_case_of_its_own_process() {
    match std::env::var(CASE).as_deref() {
        Ok("quiesced") => {
            let closed = close_a_store("handle.close", true);
            assert_eq!(closed["data"]["closed"], true, "{closed}");
        }
        Ok("failing") => {
            let closed = close_a_store("handle.close", false);
            assert_eq!(closed["ok"], false, "{closed}");
            assert!(closed.to_string().contains("the disk is gone"), "{closed}");
        }
        Ok("released") => {
            let released = close_a_store("handle.release", false);
            assert_eq!(released["data"]["closed"], true, "{released}");
            // nobody waits for the connector's close: it runs on a thread of its own
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        _ => {}
    }
}

#[test]
fn a_store_closed_after_quiesce_warns_of_nothing() {
    let stderr = stderr_of("quiesced");
    assert!(!stderr.contains("ish: warning:"), "{stderr}");
}

#[test]
fn a_failure_the_caller_receives_is_not_warned_of() {
    let stderr = stderr_of("failing");
    assert!(!stderr.contains("ish: warning:"), "{stderr}");
}

#[test]
fn a_failure_nobody_takes_is_warned_of_once() {
    let stderr = stderr_of("released");
    assert_eq!(stderr.matches("ish: warning:").count(), 1, "{stderr}");
    assert!(stderr.contains(WARNING), "{stderr}");
    assert!(stderr.contains("the disk is gone"), "{stderr}");
}

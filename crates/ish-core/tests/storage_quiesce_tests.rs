//! A connector store closed after `ish_ffi_host_quiesce`. Its own test program: quiescing is for
//! the whole process.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::c_api::{ish_ffi_host_quiesce, ish_ffi_persistence_open_connector_completion};
use ish_core::ffi::{ish_ffi_free, ish_invoke_json};
use serde_json::Value;
use std::ffi::{c_char, c_void, CStr};

unsafe extern "C" fn no_answer(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}

#[test]
fn a_store_closed_after_quiesce_reports_no_failure() {
    let opened = unsafe {
        let text = ish_ffi_persistence_open_connector_completion(
            c"{}".as_ptr(),
            Some(no_answer),
            std::ptr::null_mut(),
            0,
        );
        let opened: Value = serde_json::from_str(&CStr::from_ptr(text).to_string_lossy()).unwrap();
        ish_ffi_free(text);
        opened
    };
    assert_eq!(opened["ok"], true, "{opened}");
    ish_ffi_host_quiesce();
    let request = serde_json::json!({"handle": opened["data"]["handle"]}).to_string();
    let closed: Value = serde_json::from_str(&ish_invoke_json("handle.close", &request)).unwrap();
    assert_eq!(closed["data"]["closed"], true, "{closed}");
}

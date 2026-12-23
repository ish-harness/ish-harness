//! Every refusal of `ish_ffi_callback_chunk` has its status, and `ish_ffi_host_error("chunk_refused", {status})`
//! turns that status into the catalogued error with the reason Rust names.

use super::c_api::{ish_ffi_callback_chunk, ish_ffi_free, ish_ffi_host_error};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};

fn refused(status: i32) -> Value {
    let code = CString::new("chunk_refused").unwrap();
    let details = CString::new(json!({"status": status}).to_string()).unwrap();
    // SAFETY: both strings are valid and NUL-terminated; the answer is released below.
    unsafe {
        let answer = ish_ffi_host_error(code.as_ptr(), details.as_ptr());
        let envelope = serde_json::from_str(&CStr::from_ptr(answer).to_string_lossy()).unwrap();
        ish_ffi_free(answer);
        envelope
    }
}

fn assert_refused(status: i32, reason: &str) {
    let envelope = refused(status);
    assert_eq!(
        envelope,
        json!({
            "ok": false,
            "error": format!("the model stream chunk was refused: {reason} (ish_ffi_callback_chunk status {status})"),
            "code": "chunk_refused",
            "details": {"status": status, "reason": reason}
        })
    );
}

#[test]
fn a_chunk_for_an_id_never_issued_is_unknown_request() {
    let text = CString::new("hi").unwrap();
    // SAFETY: `text` is a valid NUL-terminated string.
    let status = unsafe { ish_ffi_callback_chunk(u64::MAX, text.as_ptr()) };
    assert_eq!(status, 1);
    assert_refused(status, "unknown_request");
}

#[test]
fn a_chunk_for_a_finished_request_is_request_finished() {
    let id = super::completion::allocate_id();
    let text = CString::new("hi").unwrap();
    // SAFETY: `text` is a valid NUL-terminated string.
    let status = unsafe { ish_ffi_callback_chunk(id, text.as_ptr()) };
    assert_eq!(status, 2);
    assert_refused(status, "request_finished");
}

#[test]
fn a_null_or_non_utf8_chunk_is_invalid_text() {
    let id = super::completion::allocate_id();
    // SAFETY: a null text is allowed; the second text is NUL-terminated.
    let null = unsafe { ish_ffi_callback_chunk(id, std::ptr::null()) };
    let bytes = [0x66u8, 0xff, 0x00];
    let invalid = unsafe { ish_ffi_callback_chunk(id, bytes.as_ptr().cast()) };
    assert_eq!((null, invalid), (3, 3));
    assert_refused(invalid, "invalid_text");
}

#[test]
fn any_other_status_is_unknown_status() {
    assert_refused(9, "unknown_status");
}

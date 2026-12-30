//! The conformance hooks (`ISH_ABI_FAULT_INJECT`, `ISH_ABI_MUTATE`) act in a library built with the cargo feature
//! `abi-mutation-hook` and in no other: run with and without the feature.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use std::ffi::{CStr, CString};

fn host_call(operation: &str, payload: &str) -> serde_json::Value {
    let (operation, payload) = (
        CString::new(operation).unwrap(),
        CString::new(payload).unwrap(),
    );
    // SAFETY: both pointers are valid NUL-terminated strings for the call; the answer is freed once copied.
    let text = unsafe {
        let answer = ish_core::ffi::ish_ffi_call(operation.as_ptr(), payload.as_ptr());
        let text = CStr::from_ptr(answer).to_string_lossy().into_owned();
        ish_core::ffi::ish_ffi_free(answer);
        text
    };
    serde_json::from_str(&text).unwrap()
}

#[test]
fn only_a_library_built_for_the_sweeps_obeys_the_hooks() {
    // the only test of this binary, so both variables are set before any operation runs
    std::env::set_var("ISH_ABI_FAULT_INJECT", "otel.resolve_exporter");
    std::env::set_var("ISH_ABI_MUTATE", "context.create");
    let resolved = host_call("otel.resolve_exporter", "{}").to_string();
    let created = host_call("context.create", "{}");
    assert_eq!(created["ok"], true, "{created}");
    let handle = created["data"].to_string();
    if cfg!(feature = "abi-mutation-hook") {
        assert!(resolved.contains("fault injected"), "{resolved}");
        assert!(handle.contains("~MUTATED"), "{handle}");
    } else {
        assert!(!resolved.contains("fault injected"), "{resolved}");
        assert!(!handle.contains("~MUTATED"), "{handle}");
    }
}

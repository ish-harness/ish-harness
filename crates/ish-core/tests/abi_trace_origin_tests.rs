//! The ABI trace (`ISH_ABI_TRACE_FILE`) tells an operation a host called through the C ABI from one the core called
//! itself: conformance counts an operation as reached by an SDK only from the first kind. A host call is written under
//! its own name; a call the core makes while running it, or on its own, is written as `~core:<operation>`.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use std::ffi::{CStr, CString};

fn host_call(operation: &str, payload: &str) -> String {
    let (operation, payload) = (
        CString::new(operation).unwrap(),
        CString::new(payload).unwrap(),
    );
    // SAFETY: both pointers are valid NUL-terminated strings for the call; the answer is freed once copied.
    unsafe {
        let answer = ish_core::ffi::ish_ffi_call(operation.as_ptr(), payload.as_ptr());
        let text = CStr::from_ptr(answer).to_string_lossy().into_owned();
        ish_core::ffi::ish_ffi_free(answer);
        text
    }
}

fn rows(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| line.split('\t').next().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn the_trace_names_host_calls_and_marks_the_calls_the_core_makes_itself() {
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("trace.tsv");
    // the only test of this binary, so both variables are read before any operation runs
    std::env::set_var("ISH_ABI_TRACE_FILE", &trace);
    std::env::set_var("ISH_ABI_FAULT_INJECT", "otel.resolve_exporter");

    // a host call that makes a call of its own: otel.exporter.create resolves its exporter through otel.resolve_exporter;
    // the fault hook fails host calls only, so the core's own call is not failed
    let created = host_call(
        "otel.exporter.create",
        r#"{"endpoint":"http://127.0.0.1:1/v1/traces"}"#,
    );
    assert!(created.contains("\"ok\":true"), "{created}");
    assert_eq!(
        rows(&trace),
        ["otel.exporter.create", "~core:otel.resolve_exporter"]
    );

    // the core calling an operation outside any host call is the core's call
    let _ = ish_core::ffi::ish_invoke_json("context.create", "{}");
    // and the next host call on this thread is the host's again
    let _ = host_call("context.create", "{}");
    assert_eq!(
        rows(&trace)[2..],
        ["~core:context.create", "context.create"],
        "{:?}",
        rows(&trace)
    );

    // the same operation called by a host is the host's, and the fault hook (in a library that has it) fails it
    let answer = host_call("otel.resolve_exporter", "{}");
    assert_eq!(
        answer.contains("fault injected"),
        cfg!(feature = "abi-mutation-hook"),
        "{answer}"
    );
    assert_eq!(rows(&trace)[4..], ["otel.resolve_exporter"]);
}

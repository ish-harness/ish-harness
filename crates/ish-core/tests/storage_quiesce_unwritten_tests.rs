//! Stores closed after `ish_ffi_host_quiesce` while they still buffer writes: a connector's are
//! lost with the host, which is warned of, and a SQLite store's are written. Its own test program:
//! quiescing and the warning subscriber are for the whole process.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::c_api::{ish_ffi_host_quiesce, ish_ffi_persistence_open_connector_completion};
use ish_core::ffi::{ish_ffi_free, ish_invoke_json};
use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr};
use std::fmt::Debug;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

static REQUESTS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn no_answer(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {
    REQUESTS.fetch_add(1, Ordering::SeqCst);
}

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Visit for Warnings {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

impl Subscriber for Warnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::WARN
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

fn invoke(operation: &str, request: Value) -> Value {
    let answer: Value =
        serde_json::from_str(&ish_invoke_json(operation, &request.to_string())).unwrap();
    assert_eq!(answer["ok"], true, "{operation}: {answer}");
    answer["data"].clone()
}

fn save(handle: &Value) {
    invoke(
        "persistence.session.save_message",
        json!({"handle": handle, "session_id": "s", "content": "kept"}),
    );
}

#[test]
fn a_store_with_unwritten_data_closes_after_quiesce() {
    let warnings = Warnings::default();
    tracing::subscriber::set_global_default(warnings.clone()).unwrap();

    let connector = unsafe {
        let text = ish_ffi_persistence_open_connector_completion(
            c"{\"mode\":\"tiered\"}".as_ptr(),
            Some(no_answer),
            std::ptr::null_mut(),
            0,
        );
        let opened: Value = serde_json::from_str(&CStr::from_ptr(text).to_string_lossy()).unwrap();
        ish_ffi_free(text);
        assert_eq!(opened["ok"], true, "{opened}");
        opened["data"]["handle"].clone()
    };
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("store.db");
    let options = json!({"path": path, "mode": "tiered"});
    let sqlite = invoke("persistence.create", options.clone())["handle"].clone();
    save(&connector);
    save(&sqlite);
    assert_eq!(REQUESTS.load(Ordering::SeqCst), 0, "the write is buffered");

    ish_ffi_host_quiesce();

    let closed = invoke("handle.close", json!({"handle": connector}));
    assert_eq!(closed["closed"], true, "{closed}");
    let again = invoke("handle.close", json!({"handle": connector}));
    assert_eq!(again["closed"], false, "the handle was released: {again}");
    let warned = warnings.0.lock().unwrap().join("\n");
    assert!(
        warned.contains("unwritten operations (1), which are lost"),
        "{warned}"
    );

    let closed = invoke("handle.close", json!({"handle": sqlite}));
    assert_eq!(closed["closed"], true, "{closed}");
    let reopened = invoke("persistence.create", options)["handle"].clone();
    let read = invoke(
        "persistence.session.get_messages",
        json!({"handle": reopened, "session_id": "s"}),
    );
    assert_eq!(read["messages"][0]["content"], "kept", "{read}");
    invoke("handle.close", json!({"handle": reopened}));
}

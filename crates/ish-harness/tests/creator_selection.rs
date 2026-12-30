#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::{Persistence, PersistenceOptions, Sandbox, SandboxOptions};

#[test]
fn storage_creator_ignores_file_path() {
    let store = Persistence::new(
        PersistenceOptions::new()
            .path("missing-directory/ignored.db")
            .capacity(8_i64)
            .storage(|_| Ok(serde_json::Value::Null)),
    )
    .unwrap();
    store.close().unwrap();
}

#[test]
fn creator_member_of_closed_sandbox() {
    let dir = std::env::temp_dir();
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir(dir.to_string_lossy())).unwrap();
    assert!(sandbox.root_dir().unwrap().is_some());
    sandbox.close().unwrap();
    assert_eq!(
        sandbox.root_dir().unwrap_err().code(),
        Some("handle_closed")
    );
}

/// The SDK words no refusal of its own: a closed object's error is the failure the core answers for its handle.
#[test]
fn a_closed_handle_is_refused_in_the_cores_words() {
    let sandbox =
        Sandbox::new(SandboxOptions::new().root_dir(std::env::temp_dir().to_str().unwrap()))
            .unwrap();
    sandbox.close().unwrap();
    let refused = sandbox.root_dir().unwrap_err();
    let core = ish_core::ffi::HostHandle::open("h".into(), serde_json::Value::Null, "Sandbox");
    core.release(|_| {});
    let answered: serde_json::Value = serde_json::from_str(&core.read().unwrap_err()).unwrap();
    assert_eq!(refused.code(), answered["code"].as_str());
    assert_eq!(refused.message(), answered["error"].as_str().unwrap());
}

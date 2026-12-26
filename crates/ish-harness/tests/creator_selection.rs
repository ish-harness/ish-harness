use ish_harness::{Persistence, PersistenceOptions};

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

//! `GET /api/blobs` finds a blob in the user's own store, under the home directory the platform
//! names: `HOME`, or `USERPROFILE` where `HOME` is not set (Windows).

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

const ADMIN: &str = "user-blobs-test-admin-key-at-least-32-characters";

/// The server process, killed when the test ends.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A test's own folder, removed when the test ends (also when it panics).
struct Root(std::path::PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn the_users_blob_store_is_found_without_home() {
    let root = Root(std::env::temp_dir().join(format!("ish-user-blobs-{}", uuid::Uuid::new_v4())));
    let workspace = root.0.join("workspace");
    let profile = root.0.join("profile");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = profile.join(".ish").join("blobs");
    let handle = ish_data_plane::BlobTable::new(Some(store))
        .store(b"kept in the user's store")
        .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_ish-server"))
        .args(["serve", "--host", "127.0.0.1", "--port", "0", "--workspace"])
        .arg(&workspace)
        .current_dir(&workspace)
        .env("ISH_ADMIN_API_KEY", ADMIN)
        .env("USERPROFILE", &profile)
        .env_remove("HOME")
        .env_remove("ISH_BLOB_DIR")
        .env_remove("ISH_STUDIO_PORT")
        .env_remove("ISH_DB_PATH")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let _server = Server(child);
    let mut lines = BufReader::new(stdout).lines();
    let base = loop {
        let line = lines
            .next()
            .expect("the server prints its address")
            .unwrap();
        if let Some(address) = line.strip_prefix("ish-server listening at ") {
            break address.to_string();
        }
    };

    let body: Value = reqwest::Client::new()
        .get(format!("{base}/api/blobs"))
        .query(&[("handle", handle.as_str())])
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["content"], "kept in the user's store", "{body}");

    let status = |handle: String| {
        let request = reqwest::Client::new()
            .get(format!("{base}/api/blobs"))
            .query(&[("handle", handle)])
            .bearer_auth(ADMIN);
        async move { request.send().await.unwrap().status().as_u16() }
    };
    // the listing of a store is kept: it is not read again for a handle it answers (a second
    // file with the same short name would make a new listing call the handle ambiguous)
    let short = handle.trim_start_matches("$BLOB:");
    let twin = format!("{short}{}.bin", "0".repeat(64 - short.len()));
    std::fs::write(profile.join(".ish").join("blobs").join(twin), "twin").unwrap();
    assert_eq!(status(handle.clone()).await, 200);
    // a read creates no store: the workspace has none
    assert_eq!(status("$BLOB:0000000000000000".into()).await, 404);
    assert!(!workspace.join(".ish").join("blobs").exists());
}

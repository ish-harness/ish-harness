//! A failed close of a connector store is told once: `close()` returns it and nothing is warned; a store nobody closed
//! is one warning.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::errors::Error;
use ish_harness::*;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

const CHILD: &str = "ISH_TEST_STORE_CLOSE_CHILD";

/// The child's part: what it does in any other test run is nothing.
#[test]
fn store_close_child() {
    let Some(part) = std::env::var_os(CHILD) else {
        return;
    };
    let (closing, closed) = mpsc::channel();
    let store = Persistence::new(
        PersistenceOptions::new()
            .storage(|_| Ok(serde_json::Value::Null))
            .storage_close(move || {
                let _ = closing.send(());
                Err(Error::new(
                    "disk close failed",
                    None,
                    serde_json::Map::new(),
                    None,
                ))
            }),
    )
    .unwrap();
    if part == "close" {
        let refused = store.close().expect_err("the failed close");
        assert!(
            refused.to_string().contains("disk close failed"),
            "{refused}"
        );
        return;
    }
    drop::<Persistence>(store);
    closed.recv_timeout(Duration::from_secs(10)).unwrap();
    std::thread::sleep(Duration::from_secs(1)); // the warning follows the close function
}

#[test]
fn a_failed_store_close_is_told_once() {
    for (part, warnings) in [("close", 0), ("drop", 1)] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store_close_child", "--nocapture"])
            .env(CHILD, part)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{part}: {stderr}");
        assert_eq!(
            stderr.matches("ish: warning:").count(),
            warnings,
            "{part}: {stderr}"
        );
        assert!(
            warnings == 0 || stderr.contains("disk close failed"),
            "{stderr}"
        );
    }
}

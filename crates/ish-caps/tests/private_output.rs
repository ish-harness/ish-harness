//! Stored output, shell output files and background logs are owner-only (Unix), whatever the umask.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::{LocalSandbox, ProcessGroupLauncher, ToolSelection};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

async fn run(sandbox: &LocalSandbox, command: &str) -> String {
    let tools = sandbox.coding_tools(&ToolSelection::default()).tools;
    let bash: Arc<dyn ToolBackend> = tools.into_iter().find(|t| t.name() == "bash").unwrap();
    bash.call(json!({"command": command})).await.unwrap()
}

async fn check(sandbox: LocalSandbox, label: &str, folder_mode: u32) {
    // A capped result: the stored full output.
    let capped = run(&sandbox, "seq 1 5000").await;
    assert!(capped.contains("characters omitted"), "{label}: {capped}");
    let out = sandbox.last_output_path.lock().clone().unwrap();
    let folder = out.parent().unwrap().to_path_buf();
    assert_eq!(mode(&out), 0o600, "{label}: shell output file");
    assert_eq!(mode(&folder), folder_mode, "{label}: output folder");
    // A stored result of a search tool, written by the sandbox itself.
    let (_, record) = sandbox
        .store_and_cap("grep", "x".repeat(20_000).as_bytes())
        .unwrap();
    assert_eq!(
        mode(&record.unwrap().raw_output_path),
        0o600,
        "{label}: stored output"
    );
    // A background log: the job prints after the call returned.
    run(
        &sandbox,
        "(sleep 0.5; echo late-output) > /dev/stdout 2>&1 &\necho returned",
    )
    .await;
    let out = sandbox.last_output_path.lock().clone().unwrap();
    let log = folder.join("jobs").join(
        out.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .replace(".out", ".log"),
    );
    let started = Instant::now();
    while !std::fs::read_to_string(&log).is_ok_and(|text| text.contains("late-output")) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{label}: no log"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(mode(&log), 0o600, "{label}: background log");
    assert_eq!(mode(&out), 0o600, "{label}: second output file");
    assert_eq!(mode(&folder.join("jobs")), 0o700, "{label}: jobs folder");
}

#[tokio::test]
async fn output_folders_are_0700_and_files_0600_under_umask_022() {
    let old = unsafe { libc::umask(0o022) };
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().to_str().unwrap();
    for process_group in [false, true] {
        let label = if process_group {
            "process group"
        } else {
            "supervisor"
        };
        // The default output folder, created by ish in the temp folder.
        let mut sandbox = LocalSandbox::new(root);
        if process_group {
            sandbox = sandbox.with_shell_launcher(Arc::new(ProcessGroupLauncher));
        }
        check(sandbox.clone(), label, 0o700).await;
        let _ = std::fs::remove_dir_all(&sandbox.output_dir);

        // A caller's folder that already exists keeps its mode; the files inside are still 0600.
        let given = tempfile::tempdir().unwrap();
        std::fs::set_permissions(given.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut sandbox = LocalSandbox::new(root).with_output_dir(given.path());
        if process_group {
            sandbox = sandbox.with_shell_launcher(Arc::new(ProcessGroupLauncher));
        }
        check(sandbox, &format!("{label}, given folder"), 0o755).await;
        assert_eq!(mode(given.path()), 0o755);
    }
    unsafe { libc::umask(old) };
}

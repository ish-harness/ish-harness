//! A stored full output stays reachable by `read` (and `grep`) in both modes, read-only, and the
//! output folder is never writable through `write` or `edit`.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::{LocalSandbox, ToolSelection};
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::json;
#[cfg(unix)]
use serde_json::Value;
use std::sync::Arc;

#[path = "support/output_folder.rs"]
mod output_folder;

fn sandbox(dir: &tempfile::TempDir) -> output_folder::Sandbox {
    output_folder::Sandbox::new(dir.path())
}

fn tool(tools: &[Arc<dyn ToolBackend>], name: &str) -> Arc<dyn ToolBackend> {
    tools
        .iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("tool {name} not mounted"))
        .clone()
}

fn readonly(sb: &LocalSandbox) -> Vec<Arc<dyn ToolBackend>> {
    sb.coding_tools(&ToolSelection {
        read_only_mode: true,
        ..Default::default()
    })
    .tools
}

/// A workspace with a file of numbered rows (and one with long lines whose `grep` result is over
/// the inline limit).
fn big_workspace() -> (tempfile::TempDir, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<String> = (1..=3200)
        .map(|i| format!("row {i:05} {}", "x".repeat(88)))
        .collect();
    std::fs::write(dir.path().join("big.txt"), rows.join("\n") + "\n").unwrap();
    let long: Vec<String> = (1..=150)
        .map(|i| format!("wide {i:03} {}", "y".repeat(300)))
        .collect();
    std::fs::write(dir.path().join("wide.txt"), long.join("\n") + "\n").unwrap();
    (dir, rows)
}

/// Stores `rows` the way a tool call over the cap does and returns the file's path.
fn store(sb: &LocalSandbox, rows: &[String]) -> String {
    let (capped, record) = sb
        .store_and_cap("bash", (rows.join("\n") + "\n").as_bytes())
        .unwrap();
    assert!(capped.contains("characters omitted"), "{capped}");
    let record = record.expect("stored");
    assert_eq!(
        stored_path(&capped),
        record.raw_output_path.to_string_lossy()
    );
    record.raw_output_path.to_string_lossy().into_owned()
}

fn stored_path(capped: &str) -> String {
    let after = capped.split("full output: ").nth(1).expect("a path");
    after.split(" — use").next().unwrap().to_string()
}

/// Reads `path` page by page with `read`, following each `continue with` note to the end.
async fn read_to_the_end(read: &Arc<dyn ToolBackend>, path: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let (mut offset, mut byte) = (1u64, 0u64);
    loop {
        let page = read
            .call(json!({"path": path, "offset": offset, "byte_offset": byte}))
            .await
            .unwrap_or_else(|e| panic!("read {path} at {offset}: {e}"));
        let (body, note) = match page.rfind("[continue with offset=") {
            Some(i) => (&page[..i], Some(&page[i..])),
            None => (page.as_str(), None),
        };
        for line in body.lines() {
            let (_, text) = line.split_once(": ").expect("numbered line");
            lines.push(text.to_string());
        }
        match note {
            None => return lines,
            Some(note) => {
                let note = note.trim_end_matches(']');
                let field = |name: &str| {
                    note.split(name)
                        .nth(1)
                        .map(|rest| rest.split(' ').next().unwrap().parse::<u64>().unwrap())
                };
                offset = field("offset=").unwrap();
                byte = field("byte_offset=").unwrap_or(0);
            }
        }
    }
}

#[tokio::test]
async fn a_readonly_agent_pages_through_a_stored_output_to_its_last_byte_not_isolated() {
    let (dir, rows) = big_workspace();
    let sb = sandbox(&dir);
    assert!(!sb.isolated);
    let tools = readonly(&sb);
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, ["read", "grep", "glob"]);
    let path = store(&sb, &rows);
    let stored = std::fs::read_to_string(&path).unwrap();
    assert!(stored.len() > 300_000, "{}", stored.len());
    let lines = read_to_the_end(&tool(&tools, "read"), &path).await;
    assert_eq!(lines, stored.lines().collect::<Vec<_>>());
    assert!(lines.last().unwrap().contains("row 03200"));
}

#[tokio::test]
async fn grep_searches_the_stored_output_in_both_modes() {
    let (dir, _) = big_workspace();
    for isolated in [false, true] {
        let sb = sandbox(&dir).with_isolated(isolated);
        let tools = readonly(&sb);
        let capped = tool(&tools, "grep")
            .call(json!({"pattern": "wide", "path": "wide.txt"}))
            .await
            .unwrap();
        assert!(capped.contains("characters omitted"), "{capped}");
        let path = stored_path(&capped);
        let found = tool(&tools, "grep")
            .call(json!({"pattern": "wide 100", "path": path}))
            .await
            .unwrap();
        assert!(found.contains("wide 100"), "isolated={isolated}: {found}");
    }
}

#[tokio::test]
async fn write_and_edit_still_refuse_the_output_folder() {
    let (dir, rows) = big_workspace();
    let sb = sandbox(&dir);
    let all = sb
        .coding_tools(&ToolSelection {
            grep: true,
            ..Default::default()
        })
        .tools;
    let path = store(&sb, &rows);
    let before = std::fs::read(&path).unwrap();
    let read = tool(&all, "read").call(json!({"path": path})).await;
    assert!(read.is_ok(), "{read:?}");
    let write = tool(&all, "write")
        .call(json!({"path": path, "content": "overwritten"}))
        .await;
    assert!(write.unwrap_err().contains("Access denied"));
    let edit = tool(&all, "edit")
        .call(json!({"path": path, "edits": [{"old_string": "row 00001", "new_string": "ROW"}]}))
        .await;
    assert!(edit.unwrap_err().contains("Access denied"));
    let new_file = format!("{}/new.txt", sb.output_folder().unwrap().display());
    let created = tool(&all, "write")
        .call(json!({"path": new_file, "content": "x"}))
        .await;
    assert!(created.unwrap_err().contains("Access denied"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!std::path::Path::new(&new_file).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_out_of_the_output_folder_and_other_outside_paths_stay_refused() {
    let (dir, _) = big_workspace();
    let sb = sandbox(&dir);
    let tools = readonly(&sb);
    let folder = sb.output_folder().unwrap();
    let secret = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(secret.path(), "outside both").unwrap();
    let link = folder.join("link.out");
    std::os::unix::fs::symlink(secret.path(), &link).unwrap();
    for path in [
        link.to_string_lossy().into_owned(),
        secret.path().to_string_lossy().into_owned(),
        format!("{}/..", folder.display()),
    ] {
        for name in ["read", "grep"] {
            let args: Value = if name == "read" {
                json!({"path": path})
            } else {
                json!({"pattern": ".", "path": path})
            };
            let result = tool(&tools, name).call(args).await;
            let error = result.expect_err(&format!("{name} {path}"));
            assert!(error.contains("Access denied"), "{name} {path}: {error}");
        }
    }
}

//! An interactive `ish code --db PATH` session keeps its stored tool outputs beside the database,
//! so the paths its saved tool results name still exist after ish exits, and a later session with
//! the same database can read them.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use ish_code::cli::{parse_options_from, run_with_model};
use ish_data_plane::types::{ChatMessage, ModelResponse, ToolCall};
use ish_models::{MockModel, ModelBackend};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const KEY_VAR: &str = "ISH_TEST_INTERACTIVE_OUTPUT_KEY";

fn reply(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

/// A mock model that keeps, as JSON, every history it is asked to answer.
struct Recording {
    model: MockModel,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelBackend for Recording {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.seen
            .lock()
            .unwrap()
            .push(serde_json::to_string(history).unwrap());
        self.model.generate(history).await
    }
}

/// Removes a test's folder when the test ends, also when it panics.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs one interactive session (`go`, then `/exit`) with `--db database` and the model's
/// `replies`, and returns every history the model saw.
async fn session(workspace: &Path, database: &str, replies: Vec<ModelResponse>) -> Vec<String> {
    let options = parse_options_from(
        [
            "code",
            "--api-key-env",
            KEY_VAR,
            "--workspace",
            &workspace.to_string_lossy(),
            "--db",
            database,
            "--config-dir",
            &workspace.with_file_name("config").to_string_lossy(),
        ]
        .into_iter()
        .map(str::to_owned),
    )
    .unwrap();
    let model = Arc::new(Recording {
        model: MockModel::new(replies),
        seen: Mutex::new(Vec::new()),
    });
    let input = std::io::Cursor::new(b"go\n/exit\n".to_vec());
    // The key comes from this lookup, not the process environment, so a developer's own ISH_*
    // variables never redirect the test.
    let env = Arc::new(|name: &str| {
        (name == KEY_VAR).then(|| "fake-key-for-the-interactive-test".to_string())
    });
    assert_eq!(
        run_with_model(options, Some(model.clone()), input, env).await,
        0
    );
    let seen = model.seen.lock().unwrap().clone();
    seen
}

#[tokio::test]
async fn an_interactive_session_keeps_its_stored_outputs_beside_the_database() {
    let base = RemoveOnDrop(std::env::temp_dir().join(format!(
        "ish-code-interactive-output-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    let (workspace, state) = (base.0.join("workspace"), base.0.join("state"));
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let database = state.join("sessions.db");

    // First session: a `bash` result over the cap is stored, and the result names the file.
    let seen = session(
        &workspace,
        &database.to_string_lossy(),
        vec![
            reply(
                None,
                vec![ToolCall {
                    id: "b1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "seq 1 5000"}),
                }],
            ),
            reply(Some("done"), vec![]),
        ],
    )
    .await;
    let named = seen
        .iter()
        .find_map(|history| {
            let start = history.find("full output: ")? + "full output: ".len();
            let end = history[start..].find(" — use")?;
            // The history is JSON: a Windows path's backslashes are escaped in it.
            Some(PathBuf::from(
                history[start..end + start].replace("\\\\", "\\"),
            ))
        })
        .expect("no tool result named a stored output");

    // After ish exited the file is still there, beside the database, owner-only like it.
    let folder = state.join(format!(
        "sessions.db{}",
        ish_code::headless::KEPT_OUTPUT_SUFFIX
    ));
    // Resolved on both sides: Windows may give the temp folder a short name (RUNNER~1).
    let resolved = named.canonicalize().expect("the stored output is gone");
    assert!(
        resolved.starts_with(folder.canonicalize().unwrap()),
        "{} is not in {}",
        named.display(),
        folder.display()
    );
    let stored = std::fs::read_to_string(&named).expect("the stored output is gone");
    assert!(
        stored.ends_with("\n4999\n5000\n"),
        "{}",
        &stored[stored.len() - 40..]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&named), mode(&database));
    }

    // A later session with the same database reads it with `read`.
    let seen = session(
        &workspace,
        &database.to_string_lossy(),
        vec![
            reply(
                None,
                vec![ToolCall {
                    id: "r1".into(),
                    name: "read".into(),
                    arguments: json!({"path": named.to_string_lossy(), "offset": 4998}),
                }],
            ),
            reply(Some("done"), vec![]),
        ],
    )
    .await;
    let last = seen.last().expect("the model was not asked");
    assert!(
        last.contains("4999") && last.contains("5000") && !last.contains("Access denied"),
        "{last}"
    );

    // And with `read_output_file`, through a sandbox over the same folder.
    let sandbox =
        ish_caps::LocalSandbox::new(&workspace.to_string_lossy()).with_output_dir(&folder);
    let page = sandbox
        .read_output_file(&named.to_string_lossy(), 4998, 10, 0)
        .unwrap();
    assert!(page.contains("4999") && page.contains("5000"), "{page}");
}

#[tokio::test]
async fn a_database_output_folder_that_is_a_link_is_not_used() {
    let base = RemoveOnDrop(std::env::temp_dir().join(format!(
        "ish-code-interactive-link-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    let (workspace, state, elsewhere) = (
        base.0.join("workspace"),
        base.0.join("state"),
        base.0.join("elsewhere"),
    );
    for dir in [&workspace, &state, &elsewhere] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let database = state.join("sessions.db");
    let link = state.join(format!(
        "sessions.db{}",
        ish_code::headless::KEPT_OUTPUT_SUFFIX
    ));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&elsewhere, &link).unwrap();
    let seen = session(
        &workspace,
        &database.to_string_lossy(),
        vec![
            reply(
                None,
                vec![ToolCall {
                    id: "b1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "seq 1 5000"}),
                }],
            ),
            reply(Some("done"), vec![]),
        ],
    )
    .await;
    // The call still works (its output is stored in a temp folder) and nothing went through the
    // link.
    assert!(
        seen.iter().any(|history| history.contains("full output: ")),
        "{seen:?}"
    );
    assert!(
        std::fs::read_dir(&elsewhere).unwrap().next().is_none(),
        "outputs were written through the link"
    );
}

#[tokio::test]
async fn a_database_named_by_a_file_uri_keeps_the_outputs_beside_its_file() {
    let base = RemoveOnDrop(std::env::temp_dir().join(format!(
        "ish-code-interactive-uri-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    let (workspace, state) = (base.0.join("workspace"), base.0.join("state"));
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let database = state.join("sessions.db");
    // `file:///C:/...` on Windows, `file:/...` elsewhere.
    let uri = if cfg!(windows) {
        format!(
            "file:///{}?mode=rwc",
            database.to_string_lossy().replace('\\', "/")
        )
    } else {
        format!("file:{}?mode=rwc", database.to_string_lossy())
    };
    let seen = session(
        &workspace,
        &uri,
        vec![
            reply(
                None,
                vec![ToolCall {
                    id: "b1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "seq 1 5000"}),
                }],
            ),
            reply(Some("done"), vec![]),
        ],
    )
    .await;
    let named = seen
        .iter()
        .find_map(|history| {
            let start = history.find("full output: ")? + "full output: ".len();
            let end = history[start..].find(" — use")?;
            // The history is JSON: a Windows path's backslashes are escaped in it.
            Some(PathBuf::from(
                history[start..end + start].replace("\\\\", "\\"),
            ))
        })
        .expect("no tool result named a stored output");
    assert!(
        database.exists(),
        "the store did not open {}",
        database.display()
    );
    let folder = state
        .join(format!(
            "sessions.db{}",
            ish_code::headless::KEPT_OUTPUT_SUFFIX
        ))
        .canonicalize()
        .expect("no output folder beside the database");
    let named = named.canonicalize().expect("the stored output is gone");
    assert!(
        named.starts_with(&folder),
        "{} is not in {}",
        named.display(),
        folder.display()
    );
    let stored = std::fs::read_to_string(&named).expect("the stored output is gone");
    assert!(stored.ends_with("\n4999\n5000\n"));
}

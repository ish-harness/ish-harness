use super::store::SessionStore;
use super::tests::{collect, response, text, ScriptModel, TestFactory};
use super::SessionFactory;
use crate::history_shape::check_tool_pairing;
use crate::types::ChatMessage;
use ish_data_plane::events::kind;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn owner() -> String {
    TestFactory::new(ScriptModel::new(vec![]), vec![])
        .agent_info()
        .0
}

/// The table of a 0.2.0 control database.
const TABLE: &str = "CREATE TABLE session_messages(session_id TEXT, role TEXT, content TEXT, \
                     tool_calls_json TEXT, tool_call_id TEXT, name TEXT, created_at REAL)";

fn add(database: &Path, id: Option<&str>, role: &str, content: Option<&str>, at: f64) {
    add_call(database, id, role, content, None, None, at);
}

fn add_call(
    database: &Path,
    id: Option<&str>,
    role: &str,
    content: Option<&str>,
    calls: Option<&str>,
    call_id: Option<&str>,
    at: f64,
) {
    Connection::open(database)
        .unwrap()
        .execute(
            "INSERT INTO session_messages VALUES (?1,?2,?3,?4,?5,NULL,?6)",
            params![id, role, content, calls, call_id, at],
        )
        .unwrap();
}

fn database(folder: &Path) -> PathBuf {
    let database = folder.join("ish-control-plane.sqlite3");
    Connection::open(&database)
        .unwrap()
        .execute_batch(TABLE)
        .unwrap();
    let calls = r#"[{"id":"c1","name":"search","arguments":{"q":"owls"}}]"#;
    add(&database, Some("old-1"), "system", Some("Be brief."), 10.0);
    add(
        &database,
        Some("old-1"),
        "user",
        Some("Find the owls"),
        11.0,
    );
    add_call(
        &database,
        Some("old-1"),
        "assistant",
        None,
        Some(calls),
        None,
        12.0,
    );
    add_call(
        &database,
        Some("old-1"),
        "tool",
        Some("three"),
        None,
        Some("c1"),
        13.0,
    );
    add(
        &database,
        Some("old-1"),
        "assistant",
        Some("Three owls."),
        14.0,
    );
    database
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sessions_of_a_0_2_0_database_are_listed_loaded_and_continued() {
    let folder = tempfile::tempdir().unwrap();
    let source = database(folder.path());
    let before = std::fs::read(&source).unwrap();
    let store = Arc::new(SessionStore::open(&folder.path().join("sessions.db")).unwrap());

    let report = store.import_control_database(&source, &owner()).unwrap();
    assert_eq!(report.imported, ["old-1"]);
    assert!(report.not_imported.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(&source).unwrap(), before, "only read");

    let (listed, _) = store.listed(&owner(), None, None, 10).unwrap();
    assert_eq!(listed[0].summary.session_id, "old-1");

    let state = store.load_state("old-1").unwrap().expect("stored");
    assert_eq!(state.title.as_deref(), Some("Find the owls"));
    let history: Vec<ChatMessage> = state
        .history
        .iter()
        .map(|message| serde_json::from_value(message.as_ref().clone()).unwrap())
        .collect();
    let roles: Vec<&str> = history.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "assistant"]);
    check_tool_pairing(&history).unwrap();
    let events = store.events_after("old-1", 0, 100).unwrap();
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            kind::TURN_START,
            kind::TOOL_START,
            kind::TOOL_END,
            kind::TOKEN,
            kind::TURN_END
        ]
    );

    let host = super::SessionHost::new(super::SessionHostConfig {
        store: store.clone(),
        factory: TestFactory::new(
            ScriptModel::new(vec![response(Some("Still three."), vec![])]),
            vec![],
        ),
        jobs: super::ProcessJobs::new(),
    });
    let session = host.load_session("old-1", None).await.unwrap().session;
    let turn = session.prompt(text("And now?")).await.unwrap();
    let events = collect(turn).await;
    assert_eq!(events.last().unwrap().kind, kind::TURN_END);
    let state = store.load_state("old-1").unwrap().unwrap();
    assert_eq!(state.history.len(), 7);
}

#[test]
fn an_import_is_done_once_and_names_what_it_leaves_out() {
    let folder = tempfile::tempdir().unwrap();
    let source = database(folder.path());
    add(&source, None, "user", Some("nobody's"), 1.0);
    add(&source, Some("odd"), "narrator", Some("meanwhile"), 2.0);
    add(&source, Some("part"), "user", Some("hello"), 3.0);
    add_call(
        &source,
        Some("part"),
        "assistant",
        Some("hi"),
        Some("{"),
        None,
        4.0,
    );
    let store = SessionStore::open(&folder.path().join("sessions.db")).unwrap();

    let first = store.import_control_database(&source, &owner()).unwrap();
    assert_eq!(first.imported, ["old-1", "part"]);
    let all = first.not_imported.join("\n");
    assert!(all.contains("1 messages that name no session"), "{all}");
    assert!(all.contains("session odd: none of its messages"), "{all}");
    assert!(
        all.contains("session part: the tool calls of message 2"),
        "{all}"
    );
    let log = store.events_after("old-1", 0, 100).unwrap();

    let again = store.import_control_database(&source, &owner()).unwrap();
    assert!(again.imported.is_empty());
    assert_eq!(again.not_imported, first.not_imported);
    assert_eq!(store.events_after("old-1", 0, 100).unwrap(), log);

    add(
        &source,
        Some("part"),
        "user",
        Some("written by 0.2.0 again"),
        5.0,
    );
    let later = store.import_control_database(&source, &owner()).unwrap();
    let all = later.not_imported.join("\n");
    assert!(all.contains("session part: 1 messages added"), "{all}");

    // a session that was deleted stays deleted
    Connection::open(folder.path().join("sessions.db"))
        .unwrap()
        .execute("DELETE FROM ui_sessions WHERE id='old-1'", [])
        .unwrap();
    assert!(store
        .import_control_database(&source, &owner())
        .unwrap()
        .imported
        .is_empty());
    assert!(!store.exists("old-1").unwrap());
}

/// What `/api/chat` and `Persistence` of this release add to the message table is theirs: it is
/// neither imported nor reported, on a database 0.2.0 wrote and on a new one.
#[test]
fn what_this_release_writes_in_the_message_table_is_never_imported() {
    for upgraded in [true, false] {
        let folder = tempfile::tempdir().unwrap();
        let source = if upgraded {
            database(folder.path())
        } else {
            folder.path().join("ish-control-plane.sqlite3")
        };
        let copy = folder.path().join("restored.sqlite3");
        if upgraded {
            std::fs::copy(&source, &copy).unwrap();
        }
        let store = SessionStore::open(&folder.path().join("sessions.db")).unwrap();
        let first = store.import_control_database(&source, &owner()).unwrap();
        assert_eq!(first.imported.len(), usize::from(upgraded), "{first:?}");

        let logger = crate::SqliteWalLogger::new(&source).unwrap();
        for id in ["new", "old-1"] {
            logger
                .save_session_message(
                    id,
                    "user",
                    &[crate::types::MessagePart::text("written by this release")],
                    None,
                    None,
                    None,
                    20.0,
                )
                .unwrap();
        }
        logger.flush().unwrap();
        drop(logger);
        for _ in 0..2 {
            let again = store.import_control_database(&source, &owner()).unwrap();
            assert_eq!(again, super::import::ImportReport::default(), "{upgraded}");
        }
        assert!(!store.exists("new").unwrap());

        // the copy of the database as 0.2.0 wrote it, restored, is still imported
        if upgraded {
            let restored = SessionStore::open(&folder.path().join("restored-sessions.db")).unwrap();
            let report = restored.import_control_database(&copy, &owner()).unwrap();
            assert_eq!(report.imported, ["old-1"], "{report:?}");
        }
    }
}

/// A database that cannot be written, in a folder that cannot be written, is read all the same.
#[cfg(unix)]
#[test]
fn a_read_only_database_is_imported() {
    use std::os::unix::fs::PermissionsExt;
    for journal in ["delete", "wal"] {
        let folder = tempfile::tempdir().unwrap();
        let kept = folder.path().join("kept #1?");
        std::fs::create_dir(&kept).unwrap();
        let source = database(&kept);
        Connection::open(&source)
            .unwrap()
            .query_row(&format!("PRAGMA journal_mode={journal}"), [], |_| Ok(()))
            .unwrap();
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&source, 0o400);
        mode(&kept, 0o500);
        let store = SessionStore::open(&folder.path().join("sessions.db")).unwrap();
        let report = store.import_control_database(&source, &owner());
        mode(&kept, 0o700);
        assert_eq!(report.unwrap().imported, ["old-1"], "{journal}");
    }
}

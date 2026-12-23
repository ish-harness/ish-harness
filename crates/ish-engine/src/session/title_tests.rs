use super::super::tests::{host_with, response, text, ScriptModel, TestFactory};
use super::super::{SessionHost, SessionHostConfig, SessionStore};
use super::*;
use ish_data_plane::events::{SessionOptions, UiErrorCode};
use std::sync::Arc;

fn titled(prompt: &str) -> Option<String> {
    title_of(&text(prompt))
}

fn image(uri: Option<&str>) -> ContentPart {
    ContentPart::Image {
        data: "aGVsbG8gd29ybGQ=".into(),
        mime_type: "image/png".into(),
        uri: uri.map(str::to_string),
    }
}

fn link(name: &str) -> ContentPart {
    ContentPart::ResourceLink {
        uri: format!("file:///w/{name}"),
        name: name.into(),
        mime_type: None,
        description: None,
    }
}

#[test]
fn a_title_is_the_first_line_that_says_something() {
    for (prompt, title) in [
        ("Fix the login page", "Fix the login page"),
        (
            "\n\n  Fix   the\tlogin page \n\nIt fails on Safari",
            "Fix the login page",
        ),
        ("# Fix the login page\nmore", "Fix the login page"),
        ("- first point\n- second", "first point"),
        ("---\nFix it", "Fix it"),
        (
            "Fix\u{0}\u{1b}[31m it \u{202E}now\u{200B}",
            "Fix[31m it now",
        ),
        ("修复登录页面", "修复登录页面"),
    ] {
        assert_eq!(titled(prompt).as_deref(), Some(title), "{prompt:?}");
    }
    assert_eq!(titled(" \n\t\n"), None);
    assert_eq!(titled("---\n!!!"), None);
    assert_eq!(title_of(&[]), None);
}

#[test]
fn a_code_fence_is_not_the_title_and_what_it_holds_can_be() {
    assert_eq!(
        titled("```rust\nfn main() {}\n```\nWhy does this panic?").as_deref(),
        Some("fn main() {}")
    );
    assert_eq!(titled("~~~\n```"), None);
}

#[test]
fn a_long_prompt_is_cut_after_a_word_and_a_script_without_spaces_after_a_character() {
    let title = titled(&"alpha beta, ".repeat(20)).unwrap();
    assert!(title.chars().count() <= DERIVED_CHARS, "{title}");
    assert_eq!(
        title,
        "alpha beta, alpha beta, alpha beta, alpha beta, alpha beta, alpha beta, alpha…"
    );
    let title = titled(&"错误".repeat(100)).unwrap();
    assert_eq!(title.chars().count(), DERIVED_CHARS);
    assert!(title.ends_with("误错…"), "{title}");
    // exactly as long as a title may be: nothing is cut
    let whole = "x y ".repeat(20).replace(' ', "-");
    assert_eq!(whole.chars().count(), DERIVED_CHARS);
    assert_eq!(titled(&whole).as_deref(), Some(whole.as_str()));
}

#[test]
fn a_cut_leaves_no_mark_that_joined_a_character_to_the_next() {
    // the family is joined by U+200D: the cut falls right after a joiner
    let prompt = format!("{}👩\u{200D}👩\u{200D}👧 and more text", "a".repeat(77));
    let title = titled(&prompt).unwrap();
    assert_eq!(title, format!("{}👩…", "a".repeat(77)));
}

#[test]
fn a_title_holds_no_secret() {
    let secrets = [
        "sk-abcdefghijklmnopqrstuvwx",
        "sk-ant-api03-AbCd_efGh-ijklmnop",
        "sk_live_abcdefghijklmnopqrst",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "github_pat_11ABCDEFG0abcdefghijkl",
        "glpat-abcdefghijklmnopqrst",
        "xoxb-123456789012-abcdefghij",
        "AKIAIOSFODNN7EXAMPLE",
        "AIzaSyA1234567890abcdefghijklmnopqrstu",
        "hf_abcdefghijklmnopqrstuv",
        "npm_abcdefghijklmnopqrstuv",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc-def_123",
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b",
    ];
    for secret in secrets {
        assert_eq!(
            titled(&format!("Use {secret} to log in")).as_deref(),
            Some("Use [redacted] to log in"),
            "{secret}"
        );
    }
    for (prompt, title) in [
        (
            "curl -H 'Authorization: Bearer abcdefghijkl.mnop'",
            "curl -H 'Authorization: Bearer [redacted]'",
        ),
        (
            "clone https://bob:hunter2@example.com/x",
            "clone https://[redacted]@example.com/x",
        ),
        (
            "run with API_KEY=abcdef now",
            "run with API_KEY=[redacted] now",
        ),
        (
            "run with DB_PASSWORD='two words' now",
            "run with DB_PASSWORD=[redacted] now",
        ),
        (
            "why is {\"client_secret\": \"abc def\"} refused",
            "why is {\"client_secret\": [redacted]} refused",
        ),
        (
            "the password is hunter2, log in",
            "the password is [redacted], log in",
        ),
        (
            "password: 1234 does not work",
            "password: [redacted] does not work",
        ),
    ] {
        assert_eq!(titled(prompt).as_deref(), Some(title), "{prompt}");
    }
    // nothing but a secret on the line: the next one is the title
    assert_eq!(
        titled("sk-abcdefghijklmnopqrstuvwx\nis my key").as_deref(),
        Some("is my key")
    );
    assert_eq!(titled("sk-abcdefghijklmnopqrstuvwx"), None);
    let pem = "-----BEGIN RSA PRIVATE KEY----- MIIEpAIBAAKCAQEA";
    assert_eq!(titled(pem), None);
    let pem = "Install this:\n-----BEGIN PRIVATE KEY-----\nMIIE/pAI+BAAKCA\nab/cd\n-----END PRIVATE KEY-----\nplease";
    assert_eq!(titled(pem).as_deref(), Some("Install this:"));
    let pem = pem.trim_start_matches("Install this:\n");
    assert_eq!(titled(pem).as_deref(), Some("please"));
    // a secret that a cut would have made too short to be known is taken out before it
    let title = titled(&format!("{} sk-abcdefghijklmnopqrstuvwx", "a".repeat(45))).unwrap();
    assert!(!title.contains("sk-"), "{title}");
}

#[test]
fn ordinary_words_paths_and_settings_are_not_taken_for_secrets() {
    for prompt in [
        "Fix token: it expires",
        "Explain the token refresh and the password reset",
        "Set max_tokens=4096 for the summary",
        "The token is valid for one hour",
        "Read src/components/v2/UserProfileCard.tsx",
        "Rename my-long-feature-branch-2024-12",
        "Why does internationalizationConfiguration fail",
        "Ask task-runner-of-the-build to stop",
        "/usr/bin/env is missing",
    ] {
        assert_eq!(titled(prompt).as_deref(), Some(prompt));
    }
}

#[test]
fn a_command_gives_no_title_and_text_that_begins_with_a_slash_does() {
    for command in [
        "/review the login page",
        "  /my:skill-1\nthe login page",
        "/compact",
    ] {
        assert_eq!(titled(command), None, "{command}");
    }
    assert_eq!(
        titled("/usr/bin is broken").as_deref(),
        Some("/usr/bin is broken")
    );
    assert_eq!(titled("/ is full").as_deref(), Some("/ is full"));
}

#[test]
fn a_prompt_without_text_is_titled_by_what_it_attaches() {
    for (parts, title) in [
        (vec![image(None)], "Image"),
        (
            vec![image(Some("file:///w/a%20b/shot.png?x=1"))],
            "Image: shot.png",
        ),
        (vec![image(Some("data:image/png;base64,AAAA"))], "Image"),
        (vec![image(None), image(None)], "2 images"),
        (vec![link("notes.md")], "File: notes.md"),
        (vec![link("notes.md"), image(None)], "Image"),
        (
            vec![ContentPart::Resource {
                uri: "file:///w/src/main.rs".into(),
                text: Some("fn main() {}".into()),
                blob: None,
                mime_type: None,
            }],
            "File: main.rs",
        ),
    ] {
        assert_eq!(title_of(&parts).as_deref(), Some(title));
    }
    let mut parts = vec![image(None)];
    parts.extend(text("What is this?"));
    assert_eq!(title_of(&parts).as_deref(), Some("What is this?"));
}

fn named(session: &Session) -> Option<(String, TitleSource)> {
    let state = session.state.lock();
    Some((state.title.clone()?, state.title_source.unwrap()))
}

fn hosted(store: SessionStore) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: TestFactory::new(ScriptModel::new(vec![response(Some("ok"), vec![])]), vec![]),
        jobs: Arc::new(super::super::NoJobs),
    })
}

#[tokio::test]
async fn the_first_prompt_titles_the_session_and_the_title_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let host = hosted(SessionStore::open(&path).unwrap());
    let options = SessionOptions {
        cwd: Some("/w".into()),
        ..Default::default()
    };
    let session = host.start_session(options).await.unwrap();
    let id = session.id().to_string();
    assert_eq!(named(&session), None);
    let turn = session.prompt(text("Fix the login page")).await.unwrap();
    // it is there as soon as the turn runs, and listed
    let stored = host.store().load_state(&id).unwrap().unwrap();
    assert_eq!(stored.title.as_deref(), Some("Fix the login page"));
    turn.finish().await.unwrap();
    session
        .prompt(text("Now the other one"))
        .await
        .unwrap()
        .finish()
        .await;
    let listed = host.list_sessions().unwrap();
    assert_eq!(listed[0].title.as_deref(), Some("Fix the login page"));
    host.close_session(&id).await.unwrap();
    drop(session);
    drop(host);

    let host = hosted(SessionStore::open(&path).unwrap());
    let session = host.load_session(&id, None).await.unwrap().session;
    let title = Some(("Fix the login page".to_string(), TitleSource::Auto));
    assert_eq!(named(&session), title);
    session
        .prompt(text("A third"))
        .await
        .unwrap()
        .finish()
        .await;
    assert_eq!(named(&session), title);
}

#[tokio::test]
async fn a_prompt_that_says_nothing_leaves_the_title_to_the_next() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.prompt(text("???")).await.unwrap().finish().await;
    assert_eq!(named(&session), None);
    session
        .prompt(text("Explain"))
        .await
        .unwrap()
        .finish()
        .await;
    assert_eq!(named(&session).unwrap().0, "Explain");
}

#[tokio::test]
async fn the_users_title_stays_whatever_else_would_title_the_session() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    // before the first prompt
    assert_eq!(
        host.set_title(session.id(), "  My\n work ").await.unwrap(),
        "My work"
    );
    session.prompt(text("Fix it")).await.unwrap().finish().await;
    let stored = host.store().load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.title.as_deref(), Some("My work"));
    assert_eq!(stored.title_source, Some(TitleSource::User));
    // the user can change it
    host.set_title(session.id(), "Other work").await.unwrap();
    assert_eq!(named(&session).unwrap().0, "Other work");
}

#[tokio::test]
async fn a_rename_to_nothing_or_too_much_is_refused_and_one_with_a_secret_loses_it() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    host.set_title(session.id(), "Kept").await.unwrap();
    for title in [
        "",
        " \n\t",
        "\u{200B}\u{202E}",
        &"é".repeat(limits::TITLE_CHARS + 1),
    ] {
        let error = host.set_title(session.id(), title).await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::InvalidArgument, "{title:?}");
        assert_eq!(named(&session).unwrap().0, "Kept");
    }
    let longest = "é".repeat(limits::TITLE_CHARS);
    assert_eq!(
        host.set_title(session.id(), &longest).await.unwrap(),
        longest
    );
    host.set_title(session.id(), "key sk-abcdefghijklmnopqrstuvwx")
        .await
        .unwrap();
    let stored = host.store().load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.title.as_deref(), Some("key [redacted]"));
}

#[tokio::test]
async fn the_first_prompt_that_is_no_command_titles_the_session() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    for (prompt, title) in [
        ("/review the login page", None),
        ("Fix the login page", Some("Fix the login page")),
        ("Another", Some("Fix the login page")),
    ] {
        session.prompt(text(prompt)).await.unwrap().finish().await;
        assert_eq!(named(&session).map(|t| t.0).as_deref(), title);
    }
}

#[tokio::test]
async fn a_title_the_store_refuses_is_an_error_and_the_old_one_stays() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    host.set_title(session.id(), "Old").await.unwrap();
    host.store().execute_batch(REFUSE_TITLES);
    let error = host.set_title(session.id(), "New").await.unwrap_err();
    assert!(error.message.contains("disk full"), "{}", error.message);
    assert_eq!(named(&session), Some(("Old".into(), TitleSource::User)));
    host.store().execute_batch("DROP TRIGGER refuse_titles");
    // a session whose log lacks something is closed; nothing left over goes out with that
    host.close_session(session.id()).await.unwrap();
    let stored = host.store().load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.title.as_deref(), Some("Old"));
    host.set_title(session.id(), "New").await.unwrap();
}

/// The store takes every write but that of a title.
pub(in crate::session) const REFUSE_TITLES: &str =
    "CREATE TRIGGER refuse_titles BEFORE UPDATE ON ui_sessions WHEN NEW.title IS NOT OLD.title \
     BEGIN SELECT RAISE(ABORT, 'disk full'); END;";

/// The title comes with the start of the first turn, in one write, and a rename is an event too.
#[tokio::test]
async fn a_title_is_told_as_it_changes() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.prompt(text("Fix it")).await.unwrap().finish().await;
    session.prompt(text("Again")).await.unwrap().finish().await;
    host.set_title(session.id(), "Mine").await.unwrap();
    let renamed = session.last_sequence();
    session.close().await;
    // one that is only stored
    let id = session.id().to_string();
    drop(session);
    assert_eq!(
        host.set_title(&id, " Its\nname ").await.unwrap(),
        "Its name"
    );
    let events = host.stored_events(&id, 0).unwrap();
    let titles: Vec<(u64, Value)> = events
        .iter()
        .filter(|event| event.kind == "session_info_changed")
        .map(|event| (event.sequence, event.payload.clone()))
        .collect();
    let start = events.iter().find(|e| e.kind == "turn_start").unwrap();
    assert_eq!(
        titles,
        [
            (
                // after the turn's checkpoint, which stands before the start
                start.sequence + 2,
                json!({"title": "Fix it", "title_source": "auto"})
            ),
            (renamed, json!({"title": "Mine", "title_source": "user"})),
            (
                events.len() as u64,
                json!({"title": "Its name", "title_source": "user"})
            ),
        ]
    );
    // nobody holds it, and it goes on from there
    let loaded = host.load_session(&id, None).await.unwrap();
    assert_eq!(
        named(&loaded.session),
        Some(("Its name".into(), TitleSource::User))
    );
    let start = loaded.session.last_sequence();
    let mut turn = loaded.session.prompt(text("Go on")).await.unwrap();
    assert_eq!(turn.next().await.unwrap().sequence, start + 1);
}

/// A session that another host has open is not renamed from here.
#[tokio::test]
async fn a_session_open_elsewhere_is_not_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let [first, second] = [(); 2].map(|()| hosted(SessionStore::open(&path).unwrap()));
    let session = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let error = second.set_title(session.id(), "Mine").await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::Conflict);
    first.set_title(session.id(), "Mine").await.unwrap();
    first.close_session(session.id()).await.unwrap();
    second.set_title(session.id(), "Yours").await.unwrap();
    let error = second.set_title("nope", "Mine").await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::SessionNotFound);
}

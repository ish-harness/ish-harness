use super::super::fork::ForkPoint;
use super::super::store::{SessionOwner, SessionState};
use super::super::tests::{host_with, response, text, ScriptModel, TestFactory};
use super::*;
use crate::session::{SessionContext, SessionFactory, SessionOptions, TurnAgent, TurnBuild};
use ish_data_plane::events::UiErrorCode;
use serde_json::json;
use std::sync::Arc;

const AGENT: &str = "agent";

/// A host of this process, which runs only once it is in `live_hosts`.
fn host(name: &str) -> SessionOwner {
    let (pid, start_token) = crate::session::this_process();
    SessionOwner {
        host: name.into(),
        pid,
        start_token,
    }
}

/// The host that writes the sessions of these tests; it runs.
fn owner() -> SessionOwner {
    crate::session::live_hosts().lock().insert("test".into());
    host("test")
}

fn state(cwd: &str) -> SessionState {
    SessionState {
        agent_name: Some(AGENT.into()),
        cwd: Some(cwd.into()),
        ..Default::default()
    }
}

/// A session being written: each event takes the next number, which is its time too.
struct Log<'a> {
    store: &'a SessionStore,
    id: &'a str,
    next: u64,
}

impl<'a> Log<'a> {
    fn new(store: &'a SessionStore, id: &'a str, state: &SessionState) -> Self {
        store.create_session(id, state).unwrap();
        Self::go_on(store, id)
    }

    fn go_on(store: &'a SessionStore, id: &'a str) -> Self {
        store.claim(id, &owner(), |_| false).unwrap();
        let next = store.last_sequence(id).unwrap() + 1;
        Self { store, id, next }
    }

    fn write(
        &mut self,
        kind: &str,
        payload: Value,
        parent: Option<&str>,
    ) -> Result<u64, StoreError> {
        let sequence = self.next;
        self.store.append_event(
            &CoreEvent {
                event_id: CoreEvent::event_id_for(self.id, sequence),
                session_id: self.id.into(),
                sequence,
                kind: kind.into(),
                payload,
                time_ms: sequence as i64,
                parent_tool_call_id: parent.map(Into::into),
                child_sequence: None,
            },
            "test",
        )?;
        self.next += 1;
        Ok(sequence)
    }

    fn add(&mut self, kind: &str, payload: Value) -> u64 {
        self.write(kind, payload, None).unwrap()
    }

    fn prompt(&mut self, text: &str) -> u64 {
        self.add(
            "turn_start",
            json!({"turn_id": "t", "prompt": [{"type": "text", "text": text}]}),
        )
    }

    /// The reply in two chunks; the sequence of the first.
    fn say(&mut self, text: &str) -> u64 {
        let middle = text.chars().count() / 2;
        let head: String = text.chars().take(middle).collect();
        let tail: String = text.chars().skip(middle).collect();
        let first = self.add("token", json!({"text": head, "attempt": 1}));
        self.add("token", json!({"text": tail, "attempt": 1}));
        first
    }

    fn end(&mut self) -> u64 {
        self.add(
            "turn_end",
            json!({"turn_id": "t", "stop_reason": "end_turn"}),
        )
    }

    fn turn(&mut self, prompt: &str, reply: &str) -> (u64, u64) {
        let sequences = (self.prompt(prompt), self.say(reply));
        self.end();
        sequences
    }
}

fn memory() -> SessionStore {
    SessionStore::open_in_memory().unwrap()
}

fn query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        ..Default::default()
    }
}

/// Of texts without a secret.
const PLAIN: fn(&str) -> String = str::to_string;

fn page(store: &SessionStore, query: &SearchQuery) -> SearchPage {
    store.search(AGENT, query, &PLAIN).unwrap().unwrap()
}

/// `(session, source, sequence)` of what a search finds, in its order.
fn found(store: &SessionStore, text: &str) -> Vec<(String, &'static str, Option<u64>)> {
    let page = page(store, &query(text));
    assert!(!page.truncated, "{text}");
    page.hits
        .into_iter()
        .map(|hit| (hit.session_id, hit.source.as_str(), hit.sequence))
        .collect()
}

fn count(store: &SessionStore, sql: &str) -> i64 {
    store.conn.lock().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Whether the full-text index and the texts it indexes agree.
fn check(store: &SessionStore) {
    store.execute_batch(
        "INSERT INTO ui_search_index(ui_search_index, rank) VALUES ('integrity-check', 1)",
    );
}

#[test]
fn titles_prompts_and_replies_are_found_with_their_event() {
    let store = memory();
    let titled = SessionState {
        title: Some("Parser rewrite".into()),
        ..state("/w")
    };
    let mut log = Log::new(&store, "s", &titled);
    let (prompt, reply) = log.turn("please mend the tokenizer", "The lexer lost a newline.");
    assert_eq!(found(&store, "rewrite"), [("s".into(), "title", None)]);
    assert_eq!(
        found(&store, "tokenizer"),
        [("s".into(), "prompt", Some(prompt))]
    );
    // the word lies across the edge of two chunks
    assert_eq!(
        found(&store, "lexer lost"),
        [("s".into(), "reply", Some(reply))]
    );
    assert_eq!(found(&store, "nowhere"), []);
    let hit = page(&store, &query("lexer")).hits.remove(0);
    assert_eq!(hit.sequence, Some(reply));
    assert_eq!(hit.title.as_deref(), Some("Parser rewrite"));
    assert_eq!(hit.cwd.as_deref(), Some("/w"));
    assert_eq!(hit.at.time_ms, reply as i64);
    assert_eq!(hit.snippet.text, "The lexer lost a newline.");
    check(&store);
}

#[test]
fn each_stretch_of_a_reply_between_tool_calls_is_found_at_its_own_event() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.prompt("go");
    let first = log.say("reading the manifest");
    log.add("tool_start", json!({"id": "c1", "name": "read"}));
    log.add("tool_start", json!({"id": "c2", "name": "read"}));
    log.add(
        "tool_end",
        json!({"id": "c1", "result": "zebra in a tool result"}),
    );
    log.add("tool_end", json!({"id": "c2", "result": ""}));
    let second = log.say("writing the answer");
    // found once the stretch is over
    assert_eq!(
        found(&store, "manifest"),
        [("s".into(), "reply", Some(first))]
    );
    assert_eq!(found(&store, "writing"), []);
    log.end();
    assert_eq!(
        found(&store, "writing"),
        [("s".into(), "reply", Some(second))]
    );
    assert_eq!(found(&store, "zebra"), [], "tool results are not searched");
    assert_eq!(
        found(&store, "manifest answer"),
        [],
        "one stretch holds all terms"
    );
}

#[test]
fn chunks_a_retry_superseded_and_a_subagents_text_are_not_found() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.prompt("go");
    log.say("mistaken beginning");
    log.add("stream_retry", json!({"attempt": 2}));
    let right = log.add("token", json!({"text": "correct answer", "attempt": 2}));
    log.write(
        "token",
        json!({"text": "child words", "attempt": 1}),
        Some("c1"),
    )
    .unwrap();
    log.write("turn_end", json!({}), Some("c1")).unwrap();
    log.end();
    assert_eq!(found(&store, "mistaken"), []);
    assert_eq!(found(&store, "child"), []);
    assert_eq!(
        found(&store, "correct"),
        [("s".into(), "reply", Some(right))]
    );
}

#[test]
fn a_reply_that_was_not_streamed_is_found_at_the_end_of_its_turn() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.turn("first", "streamed words");
    log.prompt("second");
    let end = log.add("turn_end", json!({"result": {"content": "whole answer"}}));
    assert_eq!(found(&store, "whole"), [("s".into(), "reply", Some(end))]);
    // the partial text of a turn whose chunks are indexed is not indexed again
    log.prompt("third");
    let said = log.say("partial thought");
    log.add("tool_start", json!({"id": "c1", "name": "read"}));
    log.add(
        "turn_end",
        json!({"result": {"content": "partial thought"}}),
    );
    assert_eq!(
        found(&store, "partial"),
        [("s".into(), "reply", Some(said))]
    );
}

#[test]
fn a_prompt_is_found_by_its_text_and_by_the_names_of_what_it_attaches() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let at = log.add(
        "turn_start",
        json!({"prompt": [
            {"type": "text", "text": "compare these"},
            {"type": "image", "data": "aW1hZ2VieXRlcw==", "media_type": "image/png"},
            {"type": "resource_link", "uri": "file:///w/notes.md", "name": "meeting"},
            {"type": "resource", "uri": "file:///w/log.txt", "text": "buried content"},
        ]}),
    );
    for text in ["compare", "meeting", "notes.md", "log.txt"] {
        assert_eq!(
            found(&store, text),
            [("s".into(), "prompt", Some(at))],
            "{text}"
        );
    }
    for text in ["aW1hZ2", "buried"] {
        assert_eq!(found(&store, text), [], "{text}");
    }
}

#[test]
fn every_term_must_match_and_quotes_keep_words_together() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let (at, _) = log.turn("Rename the user table", "done");
    let hit = [("s".to_string(), "prompt", Some(at))];
    for text in [
        "table user",
        "RENAME",
        "\"user table\"",
        "na\"user tab\"",
        "able",
        "the us",
        "e u",
        "\"e u\"",
    ] {
        assert_eq!(found(&store, text), hit, "{text}");
    }
    for text in ["table missing", "\"table user\"", "user zz", "\"eu\""] {
        assert_eq!(found(&store, text), [], "{text}");
    }
}

#[test]
fn what_the_index_takes_for_syntax_is_searched_for_as_text() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let odd = "a AND b* NOT(c) NEAR ^col:umn {x} 100% under_score say \"hi\" it's";
    let (at, _) = log.turn(odd, "done");
    for text in [
        "AND",
        "b*",
        "NOT(c)",
        "^col:umn",
        "{x}",
        "100%",
        "under_score",
        "\"",
        "it's",
        "say \"hi",
    ] {
        assert_eq!(
            found(&store, text),
            [("s".into(), "prompt", Some(at))],
            "{text}"
        );
    }
    for text in [
        "col-umn",
        "underXscore",
        "1000%",
        "b*c",
        "OR zz",
        "text:done",
        "*",
    ] {
        let found = found(&store, text);
        assert!(found.len() == usize::from(text == "*"), "{text}: {found:?}");
    }
}

#[test]
fn other_scripts_and_code_are_found_by_any_part() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let (chinese, _) = log.turn("修复登录页面的错误", "好的");
    let (russian, _) = log.turn("Исправь ошибку входа", "готово");
    let (code, _) = log.turn(
        "why does crates/ish-engine/src/lib.rs call parseHTTPRequest::<T>()",
        "ok",
    );
    for (text, at) in [
        ("登录页面", chinese),
        ("登录", chinese),
        ("错", chinese),
        ("ОШИБКУ", russian),
        ("ОШ", russian),
        ("src/lib.rs", code),
        ("httprequest", code),
        ("::<T>", code),
    ] {
        assert_eq!(
            found(&store, text),
            [("s".into(), "prompt", Some(at))],
            "{text}"
        );
    }
    let page = page(&store, &query("ОШ"));
    assert_eq!(page.hits[0].snippet.text, "Исправь ошибку входа");
    check(&store);
}

#[test]
fn a_query_without_terms_or_with_too_many_is_refused() {
    let store = memory();
    let refused = |text: &str| {
        store
            .search(AGENT, &query(text), &PLAIN)
            .unwrap()
            .unwrap_err()
    };
    for text in ["", "  \n", "\"\"", "\0"] {
        assert_eq!(refused(text), QueryError::Empty, "{text:?}");
    }
    let many: Vec<String> = (0..=MAX_TERMS).map(|n| format!("w{n}")).collect();
    assert_eq!(refused(&many.join(" ")), QueryError::TooLong);
    assert_eq!(
        refused(&"x".repeat(MAX_QUERY_CHARS + 1)),
        QueryError::TooLong
    );
}

#[test]
fn folder_and_time_narrow_a_search() {
    let store = memory();
    Log::new(&store, "a", &state("/w/one")).turn("needle", "x");
    let mut later = Log::new(&store, "b", &state("/w/two"));
    later.next = 100;
    later.turn("needle", "x");
    Log::new(
        &store,
        "c",
        &SessionState {
            cwd: None,
            ..state("")
        },
    )
    .turn("needle", "x");
    let ids = |query: SearchQuery| -> Vec<String> {
        let mut ids: Vec<String> = page(&store, &query)
            .hits
            .into_iter()
            .map(|hit| hit.session_id)
            .collect();
        ids.sort();
        ids
    };
    for text in ["needle", "ne"] {
        let base = query(text);
        assert_eq!(ids(base.clone()), ["a", "b", "c"]);
        for (folder, expected) in [
            ("/w/one", vec!["a"]),
            ("/w/two/", vec!["b"]),
            ("/w", vec!["a", "b"]),
            ("/", vec!["a", "b"]),
            ("/w/o", vec![]),
            ("/w/one/more", vec![]),
        ] {
            let cwd = Some(folder.to_string());
            assert_eq!(
                ids(SearchQuery {
                    cwd,
                    ..base.clone()
                }),
                expected
            );
        }
        let since = |at| SearchQuery {
            since_ms: Some(at),
            ..base.clone()
        };
        let until = |at| SearchQuery {
            until_ms: Some(at),
            ..base.clone()
        };
        assert_eq!(ids(since(100)), ["b"]);
        assert_eq!(ids(since(101)), [""; 0]);
        assert_eq!(ids(until(100)), ["a", "c"]);
        assert_eq!(ids(until(101)), ["a", "b", "c"]);
    }
}

#[test]
fn pages_hold_every_hit_once_the_newest_first() {
    let store = memory();
    // the same times in both sessions: the order of equal times is fixed too
    for id in ["a", "b"] {
        let mut log = Log::new(&store, id, &state("/w"));
        for _ in 0..10 {
            log.turn("needle here", "nothing");
        }
    }
    for text in ["needle", "ee"] {
        let all = page(&store, &query(text));
        assert_eq!((all.hits.len(), all.next), (20, None));
        let times: Vec<i64> = all.hits.iter().map(|hit| hit.at.time_ms).collect();
        assert!(times.is_sorted_by(|a, b| a >= b));
        for limit in [1, 3, 7, 20] {
            let mut together = Vec::new();
            let mut after = None;
            loop {
                let most = Some(limit);
                let part = page(
                    &store,
                    &SearchQuery {
                        limit: most,
                        after,
                        ..query(text)
                    },
                );
                assert!(!part.hits.is_empty() && part.hits.len() <= limit);
                together.extend(part.hits);
                after = part.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(together, all.hits, "{text}, pages of {limit}");
        }
    }
}

#[test]
fn a_page_has_a_least_a_default_and_a_most() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    for _ in 0..MAX_HITS + 1 {
        log.turn("needle", "x");
    }
    for (limit, expected) in [
        (None, DEFAULT_HITS),
        (Some(0), 1),
        (Some(usize::MAX), MAX_HITS),
    ] {
        let page = page(
            &store,
            &SearchQuery {
                limit,
                ..query("needle")
            },
        );
        assert_eq!(page.hits.len(), expected);
        assert!(page.next.is_some() && !page.truncated);
    }
}

/// `count` stored texts, each later than those there are.
fn fill(store: &SessionStore, count: usize, text: &str) {
    store
        .conn
        .lock()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1) INSERT INTO ui_search_docs(session_id, sequence, source, time_ms, text) SELECT 's', t+i, 'reply', t+i, ?2 FROM n, (SELECT COALESCE(MAX(time_ms), 1000) AS t FROM ui_search_docs)",
            params![count as i64, text],
        )
        .unwrap();
}

/// Every page of a search whose time is always up, and how many there were.
fn step_by_step(store: &SessionStore, query: &SearchQuery) -> (Vec<SearchHit>, usize) {
    let mut query = query.clone();
    let mut hits = Vec::new();
    for pages in 1..100 {
        let page = store.search_while(AGENT, &query, &PLAIN, &mut || false);
        let page = page.unwrap().unwrap();
        hits.extend(page.hits);
        assert!(page.next.is_some() || !page.truncated);
        if page.next.is_none() {
            return (hits, pages);
        }
        query.after = page.next;
    }
    panic!("a search that does not come to an end")
}

#[test]
fn a_scan_whose_time_is_up_goes_on_from_its_cursor_without_gaps() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let at = log.prompt("修复 first");
    fill(&store, SLICE_TEXTS * 2, "其他 修复 other");
    fill(&store, SLICE_TEXTS, "nothing");
    let limit = Some(MAX_HITS);
    for text in ["修复", "其他 other", "fi", "修"] {
        let ask = SearchQuery {
            limit,
            ..query(text)
        };
        let first = store
            .search_while(AGENT, &ask, &PLAIN, &mut || false)
            .unwrap()
            .unwrap();
        assert!(first.truncated && first.next.is_some(), "{text}");
        assert_eq!(first.scanned, SLICE_TEXTS);
        let mut whole = Vec::new();
        let mut after = None;
        loop {
            let part = page(
                &store,
                &SearchQuery {
                    after,
                    ..ask.clone()
                },
            );
            assert!(!part.truncated);
            whole.extend(part.hits);
            after = part.next;
            if after.is_none() {
                break;
            }
        }
        let (stepped, pages) = step_by_step(&store, &ask);
        assert_eq!(stepped, whole, "{text}");
        assert!(pages >= 4, "{text}: {pages}");
    }
    assert_eq!(found(&store, "fi"), [("s".into(), "prompt", Some(at))]);
}

#[test]
fn a_slice_of_long_texts_is_bounded_by_its_bytes() {
    let store = memory();
    let _log = Log::new(&store, "s", &state("/w"));
    fill(&store, 9, &"x".repeat(DOC_BYTES));
    let page = store.search_while(AGENT, &query("修"), &PLAIN, &mut || false);
    let page = page.unwrap().unwrap();
    assert_eq!(
        (page.scanned, page.truncated),
        (SLICE_BYTES / DOC_BYTES, true)
    );
}

/// The store is free between two slices: an event is stored, and a search answered, meanwhile.
#[test]
fn a_write_gets_through_while_texts_are_read() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let at = log.prompt("修复");
    fill(&store, SLICE_TEXTS * 3, "other");
    let mut written = 0;
    let page = store.search_while(AGENT, &query("修复"), &PLAIN, &mut || {
        assert!(!store.conn.is_locked());
        log.prompt("修复 later");
        written += 1;
        true
    });
    let page = page.unwrap().unwrap();
    assert_eq!(written, 3);
    assert_eq!(store.last_sequence("s").unwrap(), at + 3);
    // what is written behind the cursor is not lost: a new search has it
    assert_eq!(
        page.hits
            .iter()
            .filter(|hit| hit.sequence == Some(at))
            .count(),
        1
    );
    assert_eq!(found(&store, "修复").len(), 4);
}

#[test]
fn scripts_without_spaces_are_found_without_the_index() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let texts = [
        ("请修复登录页面的错误", "登录页面", "录"),
        ("ログインのエラーを直す", "ログイン", "を"),
        ("ひらがなだけのぶん", "らがな", "ぶ"),
        ("ﾛｸﾞｲﾝ画面", "ｸﾞｲﾝ", "ﾛ"),
        ("로그인오류를 고쳐줘", "로그인", "쳐"),
        ("แก้ไขหน้าเข้าสู่ระบบ", "เข้าสู่ระบบ", "ห"),
        ("ແກ້ໄຂໜ້າລະບົບ", "ລະບົບ", "ໜ"),
        ("ជួសជុលទំព័រចូល", "ទំព័រ", "ជ"),
        ("အမှားကိုပြင်ပါ", "ပြင်ပါ", "က"),
        ("ནོར་འཁྲུལ་བཅོས", "འཁྲུལ", "ན"),
        ("𠀋𠮟𡌛𠮷", "𠮟𡌛𠮷", "𠀋"),
    ];
    let expected: Vec<u64> = texts
        .iter()
        .map(|(text, ..)| log.turn(text, "ok").0)
        .collect();
    let mixed = log.turn("why does parse_login 登录 fail", "ok").0;
    // an index that holds nothing finds nothing, and is not asked
    store.execute_batch("INSERT INTO ui_search_index(ui_search_index) VALUES ('delete-all')");
    assert_eq!(found(&store, "parse_login"), []);
    assert_eq!(page(&store, &query("parse_login")).scanned, 0);
    for ((_, word, character), at) in texts.iter().zip(expected) {
        for text in [word, character] {
            let page = page(&store, &query(text));
            let at_all: Vec<_> = page.hits.iter().map(|hit| hit.sequence).collect();
            assert!(at_all.contains(&Some(at)), "{text}: {at_all:?}");
            assert!(at_all.len() == 1 || *text == "录", "{text}: {at_all:?}");
            assert!(page.scanned > 0 && !page.truncated);
        }
    }
    for text in ["登录 PARSE_login", "parse_login 录", "fail does 登录"] {
        assert_eq!(
            found(&store, text),
            [("s".into(), "prompt", Some(mixed))],
            "{text}"
        );
    }
    assert_eq!(found(&store, "登录 missing"), []);
    assert_eq!(found(&store, "登录 页面 parse_login"), []);
}

#[test]
fn another_agents_sessions_are_never_found() {
    let store = memory();
    for (id, name) in [("theirs", Some("other")), ("nobodys", None)] {
        let state = SessionState {
            agent_name: name.map(Into::into),
            title: Some("needle".into()),
            ..state("/w")
        };
        Log::new(&store, id, &state).turn("needle", "needle");
    }
    for text in ["needle", "ne"] {
        assert_eq!(found(&store, text), []);
    }
    assert_eq!(page(&store, &query("ne")).scanned, 0, "nor counted");
    let theirs = store
        .search("other", &query("needle"), &PLAIN)
        .unwrap()
        .unwrap();
    assert_eq!(theirs.hits.len(), 3);
}

#[test]
fn a_deleted_session_leaves_the_index() {
    let store = memory();
    for id in ["a", "b", "kept"] {
        let titled = SessionState {
            title: Some("needle".into()),
            ..state("/w")
        };
        Log::new(&store, id, &titled).turn("needle", "needle");
    }
    store.delete("a", "test").unwrap();
    store.delete_record("b", "test").unwrap();
    assert!(found(&store, "needle").iter().all(|(id, ..)| id == "kept"));
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM ui_search_docs WHERE session_id<>'kept'"
        ),
        0
    );
    assert_eq!(count(&store, "SELECT COUNT(*) FROM ui_search_sessions"), 1);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM ui_search_index('needle')"),
        3
    );
    check(&store);
}

/// A session is removed even when its index cannot give its texts up: they go with the index,
/// which the next search builds again for the others.
#[test]
fn a_session_is_deleted_although_the_index_is_broken() {
    let store = memory();
    for id in ["gone", "kept"] {
        Log::new(&store, id, &state("/w")).turn("needle", "x");
    }
    store.execute_batch("DROP TABLE ui_search_index");
    store.delete("gone", "test").unwrap();
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'ui_search%'"
        ),
        0
    );
    assert_eq!(
        found(&store, "needle"),
        [("kept".into(), "prompt", Some(1))]
    );
    check(&store);
}

#[test]
fn a_new_title_takes_the_place_of_the_old_one() {
    let store = memory();
    let mut session = state("/w");
    let _log = Log::new(&store, "s", &session);
    for title in ["alpha", "beta"] {
        session.title = Some(title.into());
        store.save_state("s", &session, "test").unwrap();
        store.save_state("s", &session, "test").unwrap();
        assert_eq!(found(&store, title), [("s".into(), "title", None)]);
    }
    assert_eq!(found(&store, "alpha"), []);
    // a host that does not own the session changes nothing
    session.title = Some("gamma".into());
    assert!(store.save_state("s", &session, "other").is_err());
    assert_eq!(found(&store, "gamma"), []);
    session.title = None;
    store.save_state("s", &session, "test").unwrap();
    assert_eq!(found(&store, "beta"), []);
}

#[test]
fn an_event_that_is_not_stored_is_not_indexed() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    store.execute_batch(
        "CREATE TRIGGER refuse AFTER INSERT ON ui_events BEGIN SELECT RAISE(ABORT, 'no'); END",
    );
    let prompt = json!({"prompt": [{"type": "text", "text": "needle"}]});
    assert!(log.write("turn_start", prompt.clone(), None).is_err());
    store.execute_batch("DROP TRIGGER refuse");
    assert_eq!(found(&store, "needle"), []);
    // nor one of a session that is another host's
    store
        .claim(
            "s",
            &SessionOwner {
                host: "other".into(),
                ..owner()
            },
            |_| false,
        )
        .unwrap();
    assert!(matches!(
        log.write("turn_start", prompt, None),
        Err(StoreError::NotOwner)
    ));
    assert_eq!(found(&store, "needle"), []);
}

/// An index that cannot be written never costs the event: the next search has the session whole.
#[test]
fn an_event_is_stored_although_the_index_is_broken_and_found_later() {
    for break_it in [
        "DROP TABLE ui_search_index",
        "DROP TABLE ui_search_docs",
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_search_docs WHEN NEW.text='needle' BEGIN SELECT RAISE(ABORT, 'no'); END",
    ] {
        let store = memory();
        let mut log = Log::new(&store, "s", &state("/w"));
        log.turn("before", "x");
        store.execute_batch(break_it);
        let at = log.prompt("needle");
        assert_eq!(store.last_sequence("s").unwrap(), at);
        store.execute_batch("DROP TRIGGER IF EXISTS refuse");
        assert_eq!(found(&store, "needle"), [("s".into(), "prompt", Some(at))], "{break_it}");
        assert_eq!(found(&store, "before").len(), 1, "{break_it}");
        check(&store);
    }
}

#[test]
fn sessions_stored_before_there_was_an_index_are_found() {
    const SESSIONS: usize = 6;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    {
        let store = SessionStore::open(&path).unwrap();
        for n in 0..SESSIONS {
            Log::new(&store, &format!("s{n}"), &state("/w")).turn("needle", "found reply");
        }
        store.execute_batch(DROP);
    }
    let store = SessionStore::open(&path).unwrap();
    // goes on before any search: the log holds what the index will
    let mut log = Log::go_on(&store, "s0");
    log.turn("needle again", "x");
    let limit = Some(MAX_HITS);
    let ask = SearchQuery {
        limit,
        ..query("needle")
    };
    // nothing is told before all are indexed, one at least each time
    let first = store.search_while(AGENT, &ask, &PLAIN, &mut || false);
    let first = first.unwrap().unwrap();
    assert!(first.truncated && first.indexing && first.hits.is_empty());
    assert_eq!(
        first.next,
        Some(SearchCursor::start(0)),
        "the same place again"
    );
    let (hits, pages) = step_by_step(&store, &ask);
    assert_eq!((hits.len(), pages), (SESSIONS + 1, SESSIONS - 1));
    assert_eq!(found(&store, "found reply").len(), SESSIONS);
    check(&store);
}

#[test]
fn a_database_that_cannot_be_written_opens_and_is_searched_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let read_only = || {
        let conn =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        SessionStore::init(conn, Some(path.clone())).unwrap()
    };
    let store = SessionStore::open(&path).unwrap();
    Log::new(&store, "s", &state("/w")).turn("needle", "x");
    drop(store);
    assert_eq!(found(&read_only(), "needle").len(), 1);
    // one that cannot be indexed now is missed, and the answer says so
    {
        let store = SessionStore::open(&path).unwrap();
        Log::new(&store, "late", &state("/w")).turn("needle", "x");
        store.execute_batch("DELETE FROM ui_search_docs WHERE session_id='late'");
        store.execute_batch("DELETE FROM ui_search_sessions WHERE session_id='late'");
    }
    for text in ["needle", "ne"] {
        let page = page(&read_only(), &query(text));
        assert_eq!((page.hits.len(), page.next), (1, None), "{text}");
        assert!(page.truncated, "{text}");
    }
    SessionStore::open(&path).unwrap().execute_batch(DROP);
    // opening for writing makes the tables again, so they go through a connection of their own
    Connection::open(&path)
        .unwrap()
        .execute_batch(DROP)
        .unwrap();
    let page = page(&read_only(), &query("needle"));
    assert_eq!((page.hits.len(), page.next), (0, None));
    assert!(page.truncated);
    assert_eq!(
        found(&SessionStore::open(&path).unwrap(), "needle").len(),
        2
    );
}

/// What is left of an incomplete index is not taken for one when the store is opened.
#[test]
fn an_index_that_lost_its_texts_is_built_again_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    Log::new(&store, "s", &state("/w")).turn("needle", "x");
    store.execute_batch("DROP TABLE ui_search_docs");
    drop(store);
    let store = SessionStore::open(&path).unwrap();
    assert_eq!(found(&store, "needle").len(), 1);
    check(&store);
}

#[test]
fn a_restart_keeps_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.prompt("needle");
    let said = log.say("half a sentence");
    drop(store);
    let store = SessionStore::open(&path).unwrap();
    assert_eq!(found(&store, "needle").len(), 1);
    // the turn is ended by the next load: its text is found from then on
    Log::go_on(&store, "s").end();
    assert_eq!(
        found(&store, "sentence"),
        [("s".into(), "reply", Some(said))]
    );
}

#[test]
fn a_fork_is_found_as_far_as_it_goes() {
    let store = memory();
    let titled = SessionState {
        title: Some("needle".into()),
        ..state("/w")
    };
    let mut log = Log::new(&store, "s", &titled);
    log.turn("needle one", "x");
    let second = log.prompt("needle two");
    log.end();
    store.fork("s", "whole", ForkPoint::Whole).unwrap();
    store.execute_batch(&format!(
        "INSERT INTO ui_checkpoints(session_id, checkpoint_id, number, source, created_ms, before_sequence, history_epoch, history_len, undone_json, prompt_json, files_json) \
         VALUES ('s', 'c', 1, 'turn', 1, {second}, 0, 0, '[]', '[]', '[]')"
    ));
    store.fork("s", "part", ForkPoint::Checkpoint("c")).unwrap();
    let of = |id: &str| {
        let hits = found(&store, "needle");
        hits.into_iter().filter(|hit| hit.0 == id).count()
    };
    assert_eq!((of("s"), of("whole"), of("part")), (3, 3, 2));
    // a copy is indexed as it is made, and goes its own way
    assert_eq!(count(&store, "SELECT COUNT(*) FROM ui_search_sessions"), 3);
    Log::go_on(&store, "part").turn("branch", "x");
    assert_eq!(found(&store, "branch").len(), 1);
    // the copy of a session without an index is indexed from its own log
    store.execute_batch("DELETE FROM ui_search_sessions WHERE session_id='s'");
    store.fork("s", "late", ForkPoint::Whole).unwrap();
    assert_eq!(of("late"), 3);
}

/// What a restore hides is not found, neither in the session nor in its copy, with the index and
/// without; it is again once the restore is taken back.
#[test]
fn what_a_restore_hides_is_not_found() {
    for indexed in [true, false] {
        let store = memory();
        let mut log = Log::new(&store, "s", &state("/w"));
        log.turn("needle one", "x");
        let second = log.prompt("needle two");
        log.end();
        log.turn("needle three", "x");
        let hide = |undone: Vec<(u64, u64)>| {
            let state = SessionState {
                undone,
                ..store.load_state("s").unwrap().unwrap()
            };
            store.save_state("s", &state, "test").unwrap();
            if !indexed {
                store.execute_batch(DROP);
            }
        };
        let of = |id: &str| {
            let hits = found(&store, "needle").into_iter();
            hits.filter(|hit| hit.0 == id).count()
        };
        assert_eq!(of("s"), 3);
        hide(vec![(second, second + 1)]);
        assert_eq!(of("s"), 2);
        store.fork("s", "copy", ForkPoint::Whole).unwrap();
        assert_eq!((of("s"), of("copy")), (2, 2));
        hide(vec![]);
        assert_eq!((of("s"), of("copy")), (3, 2));
    }
}

/// A title that a prompt gave is found no more when a restore hides that prompt, in the session and in its
/// copy; the session keeps the name. One the user gave is not the prompt's.
#[test]
fn the_title_of_a_hidden_prompt_is_not_found() {
    for (source, times) in [("auto", 0), ("user", 1)] {
        for indexed in [true, false] {
            let store = memory();
            let mut session = state("/w");
            let mut log = Log::new(&store, "s", &session);
            let first = log.prompt("needle");
            log.add("session_info_changed", json!({"title": "needle"}));
            log.end();
            session.title = Some("needle".into());
            session.title_source = serde_json::from_value(json!(source)).unwrap();
            store.save_state("s", &session, "test").unwrap();
            assert_eq!(found(&store, "needle").len(), 2);
            session.undone = vec![(first, first + 2)];
            store.save_state("s", &session, "test").unwrap();
            store.fork("s", "copy", ForkPoint::Whole).unwrap();
            if !indexed {
                store.execute_batch(DROP);
            }
            for id in ["s", "copy"] {
                let hits = found(&store, "needle").into_iter();
                let hits = hits.filter(|hit| hit.0 == id).count();
                // (the title of a copy is an automatic one)
                let times = if id == "copy" { 0 } else { times };
                assert_eq!(hits, times, "{id} {source} {indexed}");
                let title = store.summary(id).unwrap().unwrap().title.unwrap();
                assert!(title.starts_with("needle"));
            }
        }
    }
}

/// An event that cannot be read is not found; the others of its log and of other sessions are.
#[test]
fn an_unreadable_event_keeps_no_other_text_from_being_found() {
    let store = memory();
    for id in ["good", "bad"] {
        let mut log = Log::new(&store, id, &state("/w"));
        log.turn("needle", "x");
        log.turn("needle", "x");
    }
    store.execute_batch(DROP);
    store.execute_batch(
        "UPDATE ui_events SET payload_json='{' WHERE session_id='bad' AND sequence=1",
    );
    let mut found = found(&store, "needle");
    found.sort();
    let at = |id: &str, sequence| (id.to_string(), "prompt", Some(sequence));
    assert_eq!(found, [at("bad", 5), at("good", 1), at("good", 5)]);
}

#[test]
fn a_long_text_is_indexed_up_to_its_bound_between_two_characters() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let long = format!("start{}é{}tail", "x".repeat(DOC_BYTES - 6), "y".repeat(9));
    log.prompt(&long);
    assert_eq!(found(&store, "start").len(), 1);
    assert_eq!(found(&store, "tail"), []);
    let indexed: String = store
        .conn
        .lock()
        .query_row("SELECT text FROM ui_search_docs", [], |r| r.get(0))
        .unwrap();
    assert!(long.starts_with(&indexed) && indexed.len() == DOC_BYTES - 1);
}

#[test]
fn a_snippet_is_one_short_line_around_the_match() {
    let text = format!(
        "{} İstanbul\n\tneedle {}",
        "a ".repeat(100),
        "b ".repeat(200)
    );
    let found = snippet(&text, &["NEEDLE".into(), "l n".into(), "\"b  b\"".into()]);
    let line = found.text;
    assert!(line.contains("İstanbul needle b"), "{line}");
    assert!(line.starts_with('…') && line.ends_with('…'));
    assert!(line.chars().count() <= 200);
    let around = "x".repeat(200);
    let long = snippet(&format!("{around}needle{around}"), &["needle".into()]);
    assert_eq!(long.text.chars().count(), 200);
    // the two that overlap are one place, counted in characters
    let [start, end] = found.matches[0];
    let marked: String = line
        .chars()
        .skip(start as usize)
        .take((end - start) as usize)
        .collect();
    assert_eq!((found.matches.len(), marked.as_str()), (1, "l needle"));
}

/// Nothing is told by the index that the stored rows do not hold: each text is in the row it names.
#[test]
fn an_indexed_text_is_in_the_row_it_names() {
    let store = memory();
    let titled = SessionState {
        title: Some("a title".into()),
        ..state("/w")
    };
    let mut log = Log::new(&store, "s", &titled);
    log.prompt("a prompt");
    log.add("token", json!({"text": "a reply", "attempt": 1}));
    log.add(
        "tool_start",
        json!({"id": "c", "name": "bash", "arguments": {"command": "hidden"}}),
    );
    log.add("tool_end", json!({"id": "c", "result": "hidden"}));
    log.add("thought", json!({"text": "hidden", "attempt": 1}));
    log.end();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM ui_search_docs"), 3);
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM ui_search_docs d WHERE EXISTS (SELECT 1 FROM ui_events e WHERE e.session_id=d.session_id AND e.sequence=d.sequence AND instr(e.payload_json, d.text)) OR EXISTS (SELECT 1 FROM ui_sessions s WHERE s.id=d.session_id AND d.sequence IS NULL AND s.title=d.text)",
        ),
        3
    );
    assert_eq!(found(&store, "hidden"), []);
}

/// Through a host: a live session is found as its turns end, with the agent's own name.
#[tokio::test]
async fn a_host_searches_its_agents_sessions() {
    let model = ScriptModel::new(vec![response(Some("the needle is here"), vec![])]);
    let (host, _) = host_with(TestFactory::new(model, vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session
        .prompt(text("where is it"))
        .await
        .unwrap()
        .finish()
        .await;
    let ask = |text: &str| SearchRequest {
        query: text.into(),
        ..Default::default()
    };
    let page = host.search(ask("needle")).await.unwrap();
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].session_id, session.id());
    assert_eq!(page.results[0].matches[0].kind, MatchKind::Reply);
    // the title is the first prompt
    let page = host.search(ask("where")).await.unwrap();
    assert_eq!((page.results.len(), page.results[0].matches.len()), (1, 2));
    let error = host.search(ask(" ")).await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::InvalidArgument);
    host.delete_session(session.id()).await.unwrap();
    assert_eq!(host.search(ask("needle")).await.unwrap().results, []);
}

/// Write to the log as a release without an index does: the index is not told.
fn write_without_index(store: &SessionStore, id: &str, events: &[(&str, Value)]) {
    let conn = store.conn.lock();
    for (kind, payload) in events {
        conn.execute(
            "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms) SELECT ?1, n, ?1||n, ?2, ?3, n FROM (SELECT COALESCE(MAX(sequence), 0)+1 AS n FROM ui_events WHERE session_id=?1)",
            params![id, kind, payload.to_string()],
        )
        .unwrap();
    }
}

fn prompt_event(text: &str) -> (&'static str, Value) {
    (
        "turn_start",
        json!({"prompt": [{"type": "text", "text": text}]}),
    )
}

fn token(text: &str) -> (&'static str, Value) {
    ("token", json!({"text": text, "attempt": 1}))
}

fn at(id: &str, source: &'static str, sequence: u64) -> (String, &'static str, Option<u64>) {
    (id.into(), source, Some(sequence))
}

#[test]
fn turns_a_release_without_an_index_appended_are_found() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.turn("first needle", "x");
    write_without_index(
        &store,
        "s",
        &[
            prompt_event("second needle"),
            token("their reply"),
            ("turn_end", json!({})),
        ],
    );
    assert_eq!(found(&store, "second"), [at("s", "prompt", 5)]);
    assert_eq!(found(&store, "their reply"), [at("s", "reply", 6)]);
    // and when this release wrote on before the next search
    write_without_index(
        &store,
        "s",
        &[prompt_event("third needle"), ("turn_end", json!({}))],
    );
    Log::go_on(&store, "s").turn("fourth needle", "x");
    assert_eq!(found(&store, "third"), [at("s", "prompt", 8)]);
    assert_eq!(found(&store, "needle").len(), 4);
    check(&store);
}

#[test]
fn a_row_a_release_without_an_index_changed_is_taken_in() {
    let store = memory();
    Log::new(&store, "s", &state("/old")).turn("needle", "x");
    store.execute_batch(
        "UPDATE ui_sessions SET updated_ms=updated_ms+1, title='fresh', state_json=json_set(state_json, '$.cwd', '/new')",
    );
    assert_eq!(found(&store, "fresh"), [("s".into(), "title", None)]);
    let cwd = Some("/new".to_string());
    let moved = page(
        &store,
        &SearchQuery {
            cwd,
            ..query("needle")
        },
    );
    assert_eq!(moved.hits.len(), 1);
    assert_eq!(moved.hits[0].cwd.as_deref(), Some("/new"));
}

#[test]
fn a_folder_that_a_session_moved_to_is_searched_at_once() {
    let store = memory();
    let mut session = state("/old");
    Log::new(&store, "s", &session).turn("needle", "x");
    session.cwd = Some("/new".into());
    store.save_state("s", &session, "test").unwrap();
    for (folder, hits) in [("/old", 0), ("/new", 1)] {
        let cwd = Some(folder.to_string());
        let page = page(
            &store,
            &SearchQuery {
                cwd,
                ..query("needle")
            },
        );
        assert_eq!(page.hits.len(), hits, "{folder}");
    }
}

#[test]
fn a_session_a_release_without_an_index_deleted_leaves_no_text() {
    let store = memory();
    for id in ["gone", "again", "kept"] {
        Log::new(&store, id, &state("/w")).turn("needle", "x");
    }
    store.execute_batch(
        "DELETE FROM ui_events WHERE session_id<>'kept'; DELETE FROM ui_sessions WHERE id<>'kept'",
    );
    // the id of one is used again by the same release
    store.execute_batch(
        "INSERT INTO ui_sessions(id, created_ms, updated_ms, state_json) SELECT 'again', created_ms+1, updated_ms, state_json FROM ui_sessions",
    );
    assert_eq!(found(&store, "needle"), [at("kept", "prompt", 1)]);
    for table in ["ui_search_docs", "ui_search_sessions"] {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE session_id='gone'");
        assert_eq!(count(&store, &sql), 0, "{table}");
    }
    let texts = "SELECT COUNT(*) FROM ui_search_docs WHERE session_id<>'kept'";
    assert_eq!(count(&store, texts), 0);
    check(&store);
}

#[test]
fn a_reply_a_crash_cut_off_is_found_and_only_once_when_its_turn_is_ended() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.prompt("go");
    let said = log.say("half a sentence");
    assert_eq!(found(&store, "sentence"), [], "it is still being written");
    // the host is gone, and nothing was written after its last chunk
    let crashed = |name: &str| {
        store
            .conn
            .lock()
            .execute("UPDATE ui_session_owners SET host=?1", [name])
            .unwrap();
    };
    crashed("crashed");
    let reply = [at("s", "reply", said)];
    assert_eq!(found(&store, "sentence"), reply);
    // more of it that was not seen by that search
    write_without_index(&store, "s", &[token(" and more")]);
    assert_eq!(found(&store, "sentence and more"), reply);
    crashed("test");
    Log::go_on(&store, "s").end();
    assert_eq!(found(&store, "sentence and more"), reply);
    assert_eq!(found(&store, "half").len(), 1);
    // a turn that nothing ended, before the next one
    let mut log = Log::go_on(&store, "s");
    log.prompt("go on");
    let said = log.say("left behind");
    log.prompt("and again");
    assert_eq!(found(&store, "behind"), [at("s", "reply", said)]);
    check(&store);
}

/// A long log is indexed a slice at a time with the store free between two of them, and a search
/// cut short there tells of nothing and does not take the session for indexed.
#[test]
fn a_long_log_is_indexed_in_slices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    store.create_session("s", &state("/w")).unwrap();
    let mut events = Vec::new();
    for n in 0..SLICE_EVENTS {
        events.push(prompt_event(&format!("needle {n}")));
        events.push(token("a reply"));
        events.push(("turn_end", json!({})));
    }
    write_without_index(&store, "s", &events);
    let ask = SearchQuery {
        limit: Some(MAX_HITS),
        ..query("needle")
    };
    let first = store.search_while(AGENT, &ask, &PLAIN, &mut || false);
    let first = first.unwrap().unwrap();
    assert!(first.hits.is_empty() && first.truncated && first.next.is_some());
    assert_eq!(
        count(&store, "SELECT sequence FROM ui_search_sessions"),
        SLICE_EVENTS as i64
    );
    // what was done is kept over a restart
    drop(store);
    let store = SessionStore::open(&path).unwrap();
    let mut asked = 0;
    let page = store.search_while(AGENT, &ask, &PLAIN, &mut || {
        assert!(!store.conn.is_locked());
        asked += 1;
        true
    });
    assert!(!page.unwrap().unwrap().truncated);
    // between the second slice and the third, and after the one slice the index is asked about
    assert_eq!(asked, 2);
    let prompts = "SELECT COUNT(*) FROM ui_search_docs WHERE source='prompt'";
    assert_eq!(count(&store, prompts), SLICE_EVENTS as i64);
    let replies = "SELECT COUNT(*) FROM ui_search_docs WHERE source='reply'";
    assert_eq!(count(&store, replies), SLICE_EVENTS as i64);
    check(&store);
}

/// The index is asked a slice at a time too. When the time is up, the newest texts are read
/// instead, which goes on from where it stopped.
#[test]
fn a_look_up_whose_time_is_up_goes_on_without_gaps() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.prompt("needle first");
    fill(&store, SLICE_LOOK_UP as usize, "other");
    fill(&store, 3, "needle");
    fill(&store, SLICE_LOOK_UP as usize, "other");
    let ask = query("needle");
    let mut asked = 0;
    let whole = store.search_while(AGENT, &ask, &PLAIN, &mut || {
        assert!(!store.conn.is_locked());
        asked += 1;
        true
    });
    let whole = whole.unwrap().unwrap();
    assert_eq!((whole.hits.len(), whole.scanned, whole.next), (4, 0, None));
    assert_eq!(asked, 3);
    let first = store.search_while(AGENT, &ask, &PLAIN, &mut || false);
    let first = first.unwrap().unwrap();
    assert!(first.truncated && first.next.is_some());
    assert_eq!(first.scanned, SLICE_TEXTS);
    assert_eq!(step_by_step(&store, &ask).0, whole.hits);
}

/// A look-up that took all its time leaves the texts theirs, and is not made again for the next page.
#[test]
fn the_texts_are_read_in_their_own_time_and_the_index_is_asked_once() {
    let store = memory();
    let _log = Log::new(&store, "s", &state("/w"));
    fill(&store, SLICE_TEXTS, "needle");
    fill(&store, 2 * SLICE_TEXTS, "other");
    let mut ask = SearchQuery {
        limit: Some(MAX_HITS),
        ..query("needle")
    };
    let mut slices = 0;
    let first = store.search_within(AGENT, &ask, &PLAIN, &mut || false, &mut || {
        slices += 1;
        true
    });
    let first = first.unwrap().unwrap();
    assert_eq!((first.hits.len(), first.truncated), (MAX_HITS, false));
    assert!(slices > 1);
    let next = first.next.unwrap();
    assert!(next.by_text);
    assert_eq!(SearchCursor::parse(&next.text()), Some(next));
    ask.after = Some(next);
    let last = store.search_within(AGENT, &ask, &PLAIN, &mut || true, &mut || true);
    let last = last.unwrap().unwrap();
    assert_eq!(last.hits.len(), SLICE_TEXTS - MAX_HITS);
    assert!(last.scanned > 0, "the index was asked again");
}

/// Of the matches that are not on the page not a text is read: one that cannot be read does not
/// matter there.
#[test]
fn texts_are_read_for_the_page_only() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    let first = log.prompt("needle one");
    let second = log.prompt("needle two");
    let sql = format!("UPDATE ui_search_docs SET text=x'ff' WHERE sequence={first}");
    store.execute_batch(&sql);
    let ask = SearchQuery {
        limit: Some(1),
        ..query("needle")
    };
    let page = page(&store, &ask);
    assert_eq!(page.hits[0].sequence, Some(second));
    assert!(page.next.is_some());
}

#[test]
fn a_folder_holds_what_is_inside_it_by_whole_names() {
    let long = ["folder"; 60].join(r"\");
    let inside = |inner: &str, outer: &str| parts(inner).starts_with(&parts(outer));
    for (inner, outer) in [
        ("/a/b", "/a/b"),
        ("/a/b/c", "/a/b/"),
        ("/a/./x/../b", "/a/b"),
        ("/a", "/"),
        (r"C:\Work\app\src", r"c:\work\app"),
        (r"C:\Work\app", "C:/Work"),
        (r"\\?\C:\Work\app", r"C:\Work"),
        (r"\\server\share\app", r"\\SERVER\share"),
        (r"\\?\unc\server\share\app", r"\\SERVER\share"),
        (&format!(r"\\?\C:\{long}\app"), &format!(r"c:\{long}")),
        (&format!(r"C:\{long}\app"), &format!(r"\\?\C:\{long}")),
        (&format!(r"\\?\UNC\server\share\{long}"), r"\\server\share"),
    ] {
        assert!(inside(inner, outer), "{inner} in {outer}");
    }
    for (inner, outer) in [
        ("/a/bc", "/a/b"),
        ("/a", "/a/b"),
        ("/A/b", "/a"),
        (r"C:\Workshop", r"C:\Work"),
        (r"D:\Work", r"C:\Work"),
        (r"\\server\share", r"C:\"),
        (r"\\?\Volume{1}\a", r"C:\"),
        // a `\` is a character of a name elsewhere
        (r"/a\b", "/a"),
    ] {
        assert!(!inside(inner, outer), "{inner} in {outer}");
    }
}

/// The sessions a search for "needle" in `folder` finds.
fn found_in(store: &SessionStore, folder: &str) -> Vec<String> {
    let ask = SearchQuery {
        cwd: Some(folder.into()),
        ..query("needle")
    };
    let mut ids: Vec<String> = page(store, &ask)
        .hits
        .into_iter()
        .map(|hit| hit.session_id)
        .collect();
    ids.sort();
    ids
}

/// The folder asked for is taken as given and without its links, as the sessions' were when they were
/// stored.
#[cfg(unix)]
#[test]
fn only_the_folder_asked_for_is_taken_without_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonicalize(dir.path()).unwrap();
    let real = root.join("real/deep");
    let link = root.join("link");
    std::fs::create_dir_all(real.join("app")).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let text = |path: &Path| path.to_str().unwrap().to_string();
    let store = memory();
    for (id, folder) in [
        ("by real", real.join("app/gone")),
        ("by link", link.join("app")),
        ("root", root.clone()),
    ] {
        Log::new(&store, id, &state(&text(&folder))).turn("needle", "x");
    }
    assert_eq!(found_in(&store, &text(&real)), ["by link", "by real"]);
    assert_eq!(found_in(&store, &text(&link)), ["by link", "by real"]);
    assert_eq!(
        found_in(&store, &text(&link.join("app"))),
        ["by link", "by real"]
    );
    // the folder above a link's end is not the one the link is in
    assert_eq!(
        found_in(&store, &text(&link.join(".."))),
        ["by link", "by real"]
    );
}

#[tokio::test]
async fn a_relative_folder_is_refused() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    for folder in ["", "w", ".", "./w", "../w", "C:", "C:w", r"\w", "~/w"] {
        let ask = SearchQuery {
            cwd: Some(folder.into()),
            ..query("needle")
        };
        assert_eq!(
            memory().search(AGENT, &ask, &PLAIN).unwrap(),
            Err(QueryError::RelativeFolder),
            "{folder}"
        );
        let ask = SearchRequest {
            query: "needle".into(),
            cwd: Some(folder.into()),
            ..Default::default()
        };
        let error = host.search(ask).await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::InvalidArgument, "{folder}");
    }
}

#[test]
fn a_long_windows_folder_is_found_with_and_without_its_prefix() {
    let store = memory();
    let long = ["folder"; 60].join(r"\");
    for (id, folder) in [
        ("plain", format!(r"C:\{long}\app")),
        ("prefixed", format!(r"\\?\C:\{long}\app")),
    ] {
        Log::new(&store, id, &state(&folder)).turn("needle", "x");
    }
    for folder in [
        r"C:\folder".to_string(),
        format!(r"C:\{long}"),
        format!(r"\\?\C:\{long}"),
    ] {
        assert_eq!(found_in(&store, &folder), ["plain", "prefixed"], "{folder}");
    }
}

/// An index of another shape than this build's goes, and is built again from the logs.
#[test]
fn an_index_of_another_shape_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    Log::new(&store, "s", &state("/w")).turn("needle", "x");
    store.execute_batch(
        "DROP TABLE ui_search_sessions; CREATE TABLE ui_search_sessions(session_id TEXT PRIMARY KEY) WITHOUT ROWID; INSERT INTO ui_search_sessions VALUES ('s')",
    );
    drop(store);
    let store = SessionStore::open(&path).unwrap();
    assert_eq!(found(&store, "needle"), [at("s", "prompt", 1)]);
    check(&store);
}

/// A search waits for the store on another thread: the runtime goes on meanwhile.
#[tokio::test]
async fn a_search_does_not_hold_the_runtime_up() {
    let model = ScriptModel::new(vec![]);
    let (host, _) = host_with(TestFactory::new(model, vec![]));
    let store = host.store().clone();
    let (held, is_held) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _conn = store.conn.lock();
        held.send(()).unwrap();
        // a search that blocked this thread's runtime would keep it from ever being released
        let _ = released.recv_timeout(Duration::from_secs(10));
    });
    is_held.recv().unwrap();
    let query = SearchRequest {
        query: "needle".into(),
        ..Default::default()
    };
    let mut search = std::pin::pin!(host.search(query));
    assert!(futures::poll!(search.as_mut()).is_pending());
    release.send(()).unwrap();
    assert_eq!(search.await.unwrap().results, []);
    holder.join().unwrap();
}

/// A text in the index that no log has: it is gone once the index is built again.
fn mark_index(store: &SessionStore) {
    store.execute_batch(
        "INSERT INTO ui_search_docs(session_id, sequence, source, time_ms, text) VALUES ('mark', 1, 'reply', 1, 'mark')",
    );
}

fn is_marked(store: &SessionStore) -> bool {
    count(
        store,
        "SELECT COUNT(*) FROM ui_search_docs WHERE session_id='mark'",
    ) == 1
}

/// One session whose texts, and one whose row, cannot be indexed, both before the others.
#[test]
fn a_session_that_cannot_be_indexed_keeps_no_other_from_being_found() {
    let store = memory();
    for id in ["a bad log", "a bad row", "good", "good too"] {
        store.create_session(id, &state("/w")).unwrap();
        write_without_index(
            &store,
            id,
            &[prompt_event("needle"), ("turn_end", json!({}))],
        );
    }
    mark_index(&store);
    store.execute_batch(
        "UPDATE ui_sessions SET updated_ms=updated_ms+1000 WHERE id='a bad log';
         UPDATE ui_sessions SET updated_ms=updated_ms+1000, title=x'ff' WHERE id='a bad row';
         DELETE FROM ui_search_sessions WHERE session_id='a bad row';
         CREATE TRIGGER refuse BEFORE INSERT ON ui_search_docs WHEN NEW.session_id='a bad log' BEGIN SELECT RAISE(ABORT, 'no'); END",
    );
    let good = [at("good", "prompt", 1), at("good too", "prompt", 1)];
    // also when there is time for one step only, again and again
    for time in [false, true] {
        let mut ask = query("needle");
        let mut hits = Vec::new();
        for _ in 0..10 {
            let page = store.search_while(AGENT, &ask, &PLAIN, &mut || time);
            let page = page.unwrap().unwrap();
            assert!(page.truncated, "what is left out is told");
            hits.extend(page.hits);
            ask.after = page.next;
            if page.next.is_none() {
                break;
            }
        }
        assert_eq!(ask.after, None);
        let mut hits: Vec<_> = hits
            .into_iter()
            .map(|hit| (hit.session_id, hit.source.as_str(), hit.sequence))
            .collect();
        hits.sort();
        assert_eq!(hits, good);
    }
    assert!(is_marked(&store));
    store.execute_batch("DROP TRIGGER refuse; UPDATE ui_sessions SET title=NULL");
    assert_eq!(found(&store, "needle").len(), 4);
}

#[test]
fn only_a_missing_object_or_a_damaged_database_is_the_indexs_fault() {
    use rusqlite::ffi;
    let error =
        |code| StoreError::from(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
    let store = memory();
    for (code, fault) in [
        (ffi::SQLITE_BUSY, Fault::Store),
        (ffi::SQLITE_LOCKED, Fault::Store),
        (ffi::SQLITE_FULL, Fault::Store),
        (ffi::SQLITE_INTERRUPT, Fault::Store),
        (ffi::SQLITE_READONLY, Fault::Store),
        (ffi::SQLITE_IOERR, Fault::Store),
        (ffi::SQLITE_NOMEM, Fault::Store),
        (ffi::SQLITE_CONSTRAINT, Fault::Session),
        (ffi::SQLITE_ERROR, Fault::Session),
        (ffi::SQLITE_CORRUPT, Fault::Index),
        (ffi::SQLITE_CORRUPT_VTAB, Fault::Index),
    ] {
        assert_eq!(store.fault(&error(code)), fault, "{code}");
    }
    for object in [
        "TABLE ui_search_docs",
        "TABLE ui_search_sessions",
        "TABLE ui_search_index",
        "TABLE ui_search_index_data",
        "INDEX ui_search_docs_session",
        "INDEX ui_search_docs_order",
        "TRIGGER ui_search_docs_added",
        "TRIGGER ui_search_docs_removed",
    ] {
        let store = memory();
        store.execute_batch(&format!("DROP {object}"));
        assert_eq!(
            store.fault(&error(ffi::SQLITE_ERROR)),
            Fault::Index,
            "{object}"
        );
        assert_eq!(store.fault(&error(ffi::SQLITE_BUSY)), Fault::Store);
    }
}

/// A store that is busy or full now costs the index nothing: it goes on once that is over.
#[test]
fn a_good_index_outlives_a_busy_and_a_full_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    Log::new(&store, "s", &state("/w")).turn("needle", "x");
    mark_index(&store);
    let kept = |store: &SessionStore| {
        let page = page(store, &query("needle"));
        assert_eq!((page.hits.len(), page.next), (1, None));
        assert!(page.truncated && is_marked(store));
    };

    let long = format!("late {}", "text ".repeat(20_000));
    write_without_index(&store, "s", &[prompt_event(&long)]);
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    kept(&store);
    other.execute_batch("ROLLBACK").unwrap();
    drop(other);

    let pages = count(&store, "PRAGMA page_count");
    let limited = count(&store, &format!("PRAGMA max_page_count={pages}"));
    assert_eq!(limited, pages);
    kept(&store);
    count(&store, "PRAGMA max_page_count=1000000");

    assert_eq!(found(&store, "late"), [at("s", "prompt", 5)]);
    assert!(is_marked(&store));
}

/// A delete that the index holds up for another reason than being broken removes nothing.
#[test]
fn a_delete_that_fails_now_keeps_the_session_and_the_index() {
    let store = memory();
    Log::new(&store, "s", &state("/w")).turn("needle", "x");
    mark_index(&store);
    store.execute_batch(
        "CREATE TRIGGER refuse BEFORE DELETE ON ui_search_docs BEGIN SELECT RAISE(ABORT, 'no'); END",
    );
    assert!(store.delete("s", "test").is_err());
    assert!(store.delete_record("s", "test").is_err());
    assert_eq!(store.last_sequence("s").unwrap(), 4);
    assert_eq!(found(&store, "needle").len(), 1);
    assert!(is_marked(&store));
    store.execute_batch("DROP TRIGGER refuse");
    store.delete("s", "test").unwrap();
    assert_eq!(found(&store, "needle"), []);
    assert!(is_marked(&store));
}

/// When a failure of the index takes the whole transaction back, as SQLite may do on a full disk,
/// the write fails with it: no part of it is stored alone.
#[test]
fn an_index_failure_that_ends_the_transaction_fails_the_write_whole() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.turn("before", "x");
    store.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_search_docs BEGIN SELECT RAISE(ROLLBACK, 'no'); END",
    );
    let titled = SessionState {
        title: Some("new title".into()),
        ..state("/w")
    };
    let event = CoreEvent {
        event_id: CoreEvent::event_id_for("s", log.next),
        session_id: "s".into(),
        sequence: log.next,
        kind: "turn_start".into(),
        payload: prompt_event("needle").1,
        time_ms: 9,
        parent_tool_call_id: None,
        child_sequence: None,
    };
    let stored = store.commit_unless("s", "test", &|| None, Some(&titled), None, &[event], &PLAIN);
    assert!(stored.is_err());
    assert_eq!(store.last_sequence("s").unwrap(), log.next - 1);
    assert_eq!(store.summary("s").unwrap().unwrap().title, None);
    store.execute_batch("DROP TRIGGER refuse");
    assert_eq!(found(&store, "before").len(), 1);
}

/// The index takes a session's agent, folder and title from the state that is written, not from
/// what the store then says of it.
#[test]
fn a_written_state_is_indexed_without_reading_it_back() {
    let store = memory();
    store.execute_batch(
        "CREATE TRIGGER spoil_new AFTER INSERT ON ui_sessions BEGIN UPDATE ui_sessions SET state_json='{', title='other' WHERE id=NEW.id; END;
         CREATE TRIGGER spoil AFTER UPDATE OF updated_ms ON ui_sessions BEGIN UPDATE ui_sessions SET state_json='{', title='other' WHERE id=NEW.id; END",
    );
    let mut session = SessionState {
        title: Some("needle".into()),
        ..state("/old")
    };
    let _log = Log::new(&store, "s", &session);
    assert_eq!(found_in(&store, "/old"), ["s"]);
    session.cwd = Some("/new".into());
    session.title = Some("second needle".into());
    store.save_state("s", &session, "test").unwrap();
    assert_eq!(found_in(&store, "/new"), ["s"]);
    assert_eq!(found(&store, "second"), [("s".into(), "title", None)]);
    // a fork reads its source's state once
    let json = serde_json::to_string(&session).unwrap();
    store.execute_batch(&format!(
        "UPDATE ui_sessions SET state_json='{json}', title='second needle'"
    ));
    store.fork("s", "copy", ForkPoint::Whole).unwrap();
    assert_eq!(found_in(&store, "/new"), ["copy", "s"]);
}

#[test]
fn texts_that_are_filtered_out_count_toward_the_bytes_of_a_slice() {
    let store = memory();
    let other = SessionState {
        agent_name: Some("other".into()),
        ..state("/w")
    };
    let _log = Log::new(&store, "s", &other);
    fill(&store, SLICE_BYTES / DOC_BYTES + 1, &"x".repeat(DOC_BYTES));
    let page = store.search_while(AGENT, &query("修"), &PLAIN, &mut || false);
    let page = page.unwrap().unwrap();
    assert_eq!((page.scanned, page.truncated), (0, true));
    // the last text read: all but the oldest one
    let oldest = count(&store, "SELECT MIN(time_ms) FROM ui_search_docs");
    assert_eq!(page.next.unwrap().time_ms, oldest + 1);
}

/// A session of one turn that is not indexed yet, as a search has just found it to be.
fn behind_by_one_turn(store: &SessionStore) -> Behind {
    store.create_session("s", &state("/w")).unwrap();
    write_without_index(
        store,
        "s",
        &[
            prompt_event("needle"),
            token("reply"),
            ("turn_end", json!({})),
        ],
    );
    let mut behind = store.behind(AGENT).unwrap();
    assert_eq!(behind.len(), 1);
    behind.remove(0)
}

#[test]
fn a_session_deleted_while_it_is_indexed_gets_no_text() {
    for leave in [
        "DELETE FROM ui_search_sessions",
        "UPDATE ui_search_sessions SET sequence=-1",
    ] {
        let store = memory();
        let mut session = behind_by_one_turn(&store);
        store.execute_batch(leave);
        store
            .hold(|conn| session.index_slice(conn, &mut true, &PLAIN))
            .unwrap();
        assert!(session.is_done(), "{leave}");
        assert_eq!(count(&store, "SELECT COUNT(*) FROM ui_search_docs"), 0);
        // one that is still there is indexed by the next search
        assert_eq!(found(&store, "needle"), [at("s", "prompt", 1)], "{leave}");
    }
}

#[test]
fn a_session_that_another_search_indexed_meanwhile_is_not_indexed_twice() {
    let store = memory();
    let mut session = behind_by_one_turn(&store);
    assert_eq!(found(&store, "needle"), [at("s", "prompt", 1)]);
    Log::go_on(&store, "s").turn("needle again", "x");
    let mark = |store: &SessionStore| Mark::of(&store.conn.lock(), "s").unwrap().unwrap();
    let before = mark(&store);
    store
        .hold(|conn| session.index_slice(conn, &mut true, &PLAIN))
        .unwrap();
    assert_eq!(session.mark, before);
    assert_eq!(mark(&store), before, "it does not go back");
    assert_eq!(found(&store, "needle").len(), 2);
}

/// The copy of a session whose log goes on after its mark has the rest indexed from its own log.
#[test]
fn a_fork_of_a_session_that_is_indexed_in_part_is_found_whole() {
    let store = memory();
    Log::new(&store, "s", &state("/w")).turn("needle", "x");
    write_without_index(
        &store,
        "s",
        &[prompt_event("late needle"), ("turn_end", json!({}))],
    );
    store.fork("s", "copy", ForkPoint::Whole).unwrap();
    assert_eq!(
        count(
            &store,
            "SELECT sequence FROM ui_search_sessions WHERE session_id='copy'"
        ),
        4
    );
    let mut late = found(&store, "late");
    late.sort();
    assert_eq!(late, [at("copy", "prompt", 5), at("s", "prompt", 5)]);
    assert_eq!(found(&store, "needle").len(), 4);
}

/// A reply that was streamed is not indexed again from the turn's result because a subagent's turn
/// began after it.
#[test]
fn a_subagents_turn_start_is_not_the_turns() {
    let store = memory();
    let mut log = Log::new(&store, "s", &state("/w"));
    log.prompt("go");
    let said = log.say("partial thought");
    log.add("tool_start", json!({"id": "c1", "name": "task"}));
    log.write("turn_start", prompt_event("child").1, Some("c1"))
        .unwrap();
    log.write("turn_end", json!({}), Some("c1")).unwrap();
    log.add("tool_end", json!({"id": "c1", "result": ""}));
    log.add(
        "turn_end",
        json!({"result": {"content": "partial thought"}}),
    );
    assert_eq!(found(&store, "partial"), [at("s", "reply", said)]);
}

/// One page has as many sessions as asked for, each with its best three matches; the next goes on where
/// it ended, and no match is told twice.
#[tokio::test]
async fn pages_of_sessions_have_three_matches_of_each() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let store = host.store();
    let mut logs: Vec<Log<'_>> = ["a", "b", "c"]
        .map(|id| {
            let agent_name = Some(host.factory().agent_info().0);
            let state = SessionState {
                agent_name,
                ..state("/w")
            };
            Log::new(store, id, &state)
        })
        .into();
    // times go up over all three: the newest are of c, b, a, c, ...
    for turn in 0..4 {
        for (n, log) in logs.iter_mut().enumerate() {
            log.next = (turn * 3 + n + 1) as u64;
            log.prompt("needle");
        }
    }
    for limit in [1, 2, 3] {
        let mut ask = SearchRequest {
            query: "needle".into(),
            limit: Some(limit),
            ..Default::default()
        };
        let mut seen = Vec::new();
        loop {
            let page = host.search(ask.clone()).await.unwrap();
            assert!(page.results.len() as u64 <= limit && !page.indexing);
            for result in page.results {
                assert_eq!(result.cwd.as_deref(), Some("/w"));
                assert!(result.matches.len() <= 3);
                seen.extend(result.matches.into_iter().map(|found| {
                    assert_eq!(found.snippet.matches, [[0, 6]]);
                    found.sequence.unwrap()
                }));
            }
            ask.cursor = page.next_cursor;
            if ask.cursor.is_none() {
                break;
            }
        }
        seen.sort_unstable();
        // all three on one page: the oldest match of each is one too many
        let first = if limit == 3 { 4 } else { 1 };
        assert_eq!(seen, (first..=12).collect::<Vec<u64>>(), "pages of {limit}");
    }
    for wrong in ["", "x", "1", "1.x", "1.1", "1.1.x", "3.1.1"] {
        let ask = SearchRequest {
            query: "needle".into(),
            cursor: Some(wrong.into()),
            ..Default::default()
        };
        let error = host.search(ask).await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::InvalidArgument, "{wrong}");
    }
}

/// A session is found by the real path of its folder, whichever way it was named when it began.
#[cfg(unix)]
#[test]
fn a_session_in_a_linked_folder_is_found_by_its_real_path() {
    let dir = tempfile::tempdir().unwrap();
    let real = ish_data_plane::paths::canonicalize(dir.path())
        .unwrap()
        .join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let store = memory();
    let linked = link.to_string_lossy().into_owned();
    Log::new(&store, "s", &state(&linked)).turn("needle", "x");
    // the link leads elsewhere by now
    std::fs::remove_file(&link).unwrap();
    let found = found_in(&store, &real.to_string_lossy());
    assert_eq!(found, ["s"]);
    assert_eq!(
        page(&store, &query("needle")).hits[0].cwd.as_deref(),
        Some(linked.as_str())
    );
}

/// Where a folder really is can take the file system long to say: it is asked while the store is free, and
/// only about a folder that is new for the session.
#[test]
fn a_folder_is_looked_for_while_the_store_is_free() {
    let store = Arc::new(memory());
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    *store.on_real_path.lock() = Some(Box::new({
        let (store, asked) = (Arc::downgrade(&store), asked.clone());
        move || {
            assert!(!store.upgrade().unwrap().conn.is_locked());
            asked.fetch_add(1, Ordering::SeqCst);
        }
    }));
    let asked = || asked.swap(0, Ordering::SeqCst);
    let host = SessionOwner {
        host: "h".into(),
        pid: 1,
        start_token: None,
    };
    store
        .create_session_owned("s", &state("/w"), &host)
        .unwrap();
    assert_eq!(asked(), 1);
    store.save_state("s", &state("/w"), "h").unwrap();
    assert_eq!(asked(), 0);
    store.save_state("s", &state("/moved"), "h").unwrap();
    assert_eq!(asked(), 1);
    assert_eq!(folder_of(&store), real_path("/moved"));
    // a search takes in what an earlier version stored
    store.execute_batch("DELETE FROM ui_search_sessions");
    page(&store, &query("needle"));
    assert_eq!(asked(), 1);
    assert_eq!(folder_of(&store), real_path("/moved"));
    page(&store, &query("needle"));
    assert_eq!(asked(), 0);
}

fn folder_of(store: &SessionStore) -> String {
    let sql = "SELECT folder FROM ui_search_sessions";
    let conn = store.conn.lock();
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// A title is a better match than a prompt, and that one than a reply, whatever their age; of one kind the
/// newest is first. So it is over all pages, with and without the index.
#[test]
fn the_best_match_is_first_then_the_newest() {
    let store = memory();
    for (id, first) in [("old", 1), ("new", 100)] {
        let titled = SessionState {
            title: Some("needle".into()),
            ..state("/w")
        };
        let mut log = Log::new(&store, id, &titled);
        log.next = first;
        log.turn("needle one", "a needle");
        log.turn("needle two", "a needle");
    }
    store.execute_batch(
        "UPDATE ui_search_docs SET time_ms=IIF(session_id='old', 1, 2) WHERE source='title'",
    );
    for text in ["needle", "ee"] {
        let all = page(&store, &query(text)).hits;
        let order: Vec<_> = (all.iter())
            .map(|hit| (hit.source.as_str(), hit.session_id.as_str()))
            .collect();
        let of = |kind, times| ["new", "old"].map(|id| vec![(kind, id); times]).concat();
        let expected = [of("title", 1), of("prompt", 2), of("reply", 2)].concat();
        assert_eq!(order, expected, "{text}");
        for limit in 1..4 {
            let (mut together, mut after) = (Vec::new(), None);
            loop {
                let ask = SearchQuery {
                    limit: Some(limit),
                    after,
                    ..query(text)
                };
                let part = page(&store, &ask);
                together.extend(part.hits);
                after = part.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(together, all, "{text}, pages of {limit}");
        }
        assert_eq!(step_by_step(&store, &query(text)).0, all, "{text}");
    }
}

/// A secret that comes in two chunks of a reply is whole in neither: it is masked in the text that a
/// search finds, when the reply is written and when a search indexes it later.
#[tokio::test]
async fn a_secret_cut_by_two_chunks_is_not_in_the_index() {
    const SECRET: &str = "sk-abcdef-only-the-host-knows";
    let (one, two) = SECRET.split_at(6);
    struct Knows(Arc<TestFactory>);
    impl SessionFactory for Knows {
        fn secrets(&self) -> Vec<String> {
            vec![SECRET.into()]
        }
        fn config_options(
            &self,
            context: &SessionContext,
        ) -> Vec<ish_data_plane::events::ConfigOption> {
            self.0.config_options(context)
        }
        fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            self.0.build_turn(build)
        }
    }
    for later in [false, true] {
        let factory = Knows(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let (host, _) = host_with(Arc::new(factory));
        let session = host.start_session(Default::default()).await.unwrap();
        if later {
            let sql = "UPDATE ui_search_sessions SET sequence=-1";
            host.store().execute_batch(sql);
        }
        session.emit_made_up("turn_start", json!({"turn_id": "t", "prompt": []}));
        for text in ["the key is ", one, two, " and no more"] {
            session.emit_made_up("token", json!({"text": text, "attempt": 1}));
        }
        session.emit_made_up("turn_end", json!({"turn_id": "t"}));
        let ask = SearchRequest {
            query: "the key is".into(),
            ..Default::default()
        };
        let page = host.search(ask).await.unwrap();
        let snippet = &page.results[0].matches[0].snippet.text;
        assert!(snippet.ends_with("and no more"), "{snippet}");
        let docs = "SELECT group_concat(text) FROM ui_search_docs";
        let docs: String = (host.store().conn.lock().query_row(docs, [], |r| r.get(0))).unwrap();
        for text in [snippet, &docs] {
            assert!(
                !text.contains(SECRET) && !text.contains(two),
                "{later}: {text}"
            );
        }
    }
}

/// The file system is asked for the links of a folder only when a session names it or one around it, and
/// never about another computer.
#[test]
fn a_folder_no_session_names_is_not_looked_for() {
    let store = memory();
    // a folder of this system: on Windows with a drive
    let at = |path: &str| match cfg!(windows) {
        true => format!("C:{}", path.replace('/', r"\")),
        false => path.to_string(),
    };
    let (elsewhere, w, app) = (at("/elsewhere"), at("/w"), at("/w/app"));
    let (through, around) = (at("/w/app/link/.."), at("/elsewhere/.."));
    let the_app = json!([app]).to_string();
    for (id, folder) in [
        ("a", app.as_str()),
        ("b", r"\\server\share"),
        ("c", "//server/share"),
    ] {
        Log::new(&store, id, &state(folder)).turn("needle", "x");
    }
    let asked = std::cell::RefCell::new(Vec::new());
    let resolve = |folder: &str| {
        asked.borrow_mut().push(folder.to_string());
        app.clone()
    };
    for (folder, looked_for, found) in [
        (elsewhere.as_str(), false, "[]"),
        (&w, false, &the_app),
        (&app, true, &the_app),
        (&through, true, &the_app),
        (&around, false, "[]"),
        (r"\\server\share\x", false, "[]"),
        ("//server/share/x", false, "[]"),
        (r"\\server\share", false, r#"["\\\\server\\share"]"#),
    ] {
        asked.borrow_mut().clear();
        let folders = store.folders_in(AGENT, folder, &resolve).unwrap();
        assert_eq!(folders, found, "{folder}");
        assert_eq!(asked.borrow().len(), usize::from(looked_for), "{folder}");
    }
}

/// So many searches run at once and no more: the next waits for one of them.
#[tokio::test]
async fn a_search_waits_for_its_turn() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let all = SEARCHES.try_into().unwrap();
    let running = host.inner.searches.clone().try_acquire_many_owned(all);
    let ask = SearchRequest {
        query: "needle".into(),
        ..Default::default()
    };
    let search = host.search(ask);
    tokio::pin!(search);
    let early = tokio::time::timeout(Duration::from_millis(50), &mut search).await;
    assert!(early.is_err());
    drop(running.unwrap());
    search.await.unwrap();
}

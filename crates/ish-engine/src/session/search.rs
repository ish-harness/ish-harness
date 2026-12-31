//! Search over the titles, prompts and replies of the stored sessions.
//!
//! The index lives in the session store. Every text in it comes from a stored title or a stored
//! event, and it is written in the transaction that stores that title or event, so it is never
//! ahead of the log nor behind it. A session's texts leave with the session.
//!
//! One text is one title, one prompt, or one stretch of the main agent's reply between two tool
//! calls (nothing of tool calls, reasoning or sub-agents is searched), indexed by
//! its overlapping three-character pieces (the `trigram` tokenizer of SQLite's FTS5, which the
//! bundled build has on every platform). That finds any part of a word, a path or an identifier,
//! and needs no word boundaries.
//!
//! A query with a term of one or two characters, which has no such piece, or with a term in a
//! script that is written without spaces, where words are that short, does not use the index: its
//! terms are looked for in the texts themselves, the newest first, for a bounded time. The store is
//! read a slice at a time and is free for others between two slices.
//!
//! The index is an aid and the log is the record: an index that cannot be written never fails the
//! write of an event or of a state. Each session has a mark that says how far its log is indexed;
//! a search compares it with the log's end first and indexes what is missing, a slice at a time.
//! That takes in what a release without an index stored, before or after this one, and a reply that
//! a crash cut off. What such a release deleted leaves the index then too.

use super::fork::FORK_PAGE;
use super::store::{
    immediate, now_or_waiting, sql_integer, SessionOwner, SessionState, SessionStore, StoreError,
};
use super::{shutting_down, ui_store_error, SessionHost};
use crate::blocking::off_the_worker;
use ish_data_plane::events::{
    self as contract, kind, limits, rfc3339, ContentPart, CoreEvent, HistoryView, MatchKind,
    SearchMatch, SearchRequest, SearchResult, Snippet, UiError,
};
use ish_data_plane::paths::canonicalize;
use ish_data_plane::redact::Redactor;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{hash_map::Entry, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ui_search_docs(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    sequence INTEGER,
    source TEXT NOT NULL,
    time_ms INTEGER NOT NULL,
    text TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS ui_search_docs_session ON ui_search_docs(session_id, sequence);
CREATE INDEX IF NOT EXISTS ui_search_docs_order ON ui_search_docs(source, time_ms, id);
CREATE TABLE IF NOT EXISTS ui_search_sessions(
    session_id TEXT PRIMARY KEY,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    owner TEXT,
    cwd TEXT,
    folder TEXT,
    undone TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    open INTEGER NOT NULL
) WITHOUT ROWID;
CREATE VIRTUAL TABLE IF NOT EXISTS ui_search_index USING fts5(
    text, content='ui_search_docs', content_rowid='id', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS ui_search_docs_added AFTER INSERT ON ui_search_docs BEGIN
    INSERT INTO ui_search_index(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS ui_search_docs_removed AFTER DELETE ON ui_search_docs BEGIN
    INSERT INTO ui_search_index(ui_search_index, rowid, text) VALUES ('delete', old.id, old.text);
END;
INSERT INTO ui_search_index(ui_search_index, rank) VALUES ('secure-delete', 1);
";

const DROP: &str = "
DROP TABLE IF EXISTS ui_search_index;
DROP TABLE IF EXISTS ui_search_docs;
DROP TABLE IF EXISTS ui_search_sessions;
";

/// The most bytes of one text that are indexed; the rest of a longer one is not found.
const DOC_BYTES: usize = 256 * 1024;
/// How long one search reads texts, or indexes sessions that are not indexed yet, before it answers
/// with what it has.
const SEARCH_TIME: Duration = Duration::from_secs(2);
/// The most texts, and about the most bytes of them, read while the store is held.
const SLICE_TEXTS: usize = 256;
const SLICE_BYTES: usize = 1024 * 1024;
/// The most events of a log, or rows of sessions, indexed while the store is held.
const SLICE_EVENTS: usize = 512;
/// The most texts the index is asked about while the store is held.
const SLICE_LOOK_UP: i64 = 4096;
/// How long a search waits for another process that writes the store.
const CATCH_UP_WAIT: Duration = Duration::from_millis(250);

/// A write transaction of a [`SessionStore::hold`]: another process that writes is waited for no
/// longer than [`CATCH_UP_WAIT`], off the async worker.
fn begin_soon(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    now_or_waiting(conn, CATCH_UP_WAIT, || (), immediate)
}
/// The hits of a page, unless the query asks for fewer or (up to [`MAX_HITS`]) for more.
pub const DEFAULT_HITS: usize = 50;
pub const MAX_HITS: usize = 200;
/// How many terms a query may have, and how many characters in all.
const MAX_TERMS: usize = 16;
const MAX_QUERY_CHARS: usize = 1_000;
/// Characters of a snippet before and after the first match; with a dot at both ends, 200.
const SNIPPET_BEFORE: usize = 60;
const SNIPPET_AFTER: usize = 138;
/// The matches a page tells of one session.
const SESSION_MATCHES: usize = 3;
/// How many searches of a host run at once; more wait.
pub(super) const SEARCHES: usize = 4;
/// The kinds of texts, the best match first.
const BEST_FIRST: [MatchKind; 3] = [MatchKind::Title, MatchKind::Prompt, MatchKind::Reply];
/// The place of a text's kind in [`BEST_FIRST`].
const RANK: &str = "CASE d.source WHEN 'title' THEN 0 WHEN 'prompt' THEN 1 ELSE 2 END";

/// Ends the text of a cursor with [`SearchCursor::by_text`].
const BY_TEXT: &str = ".texts";

/// Hides the secrets that are known in a text.
pub(crate) type Mask<'a> = &'a dyn Fn(&str) -> String;

/// Where the next page of a search starts, as text `rank.time.text id`: the texts are in the order of
/// their kinds ([`BEST_FIRST`]), those of one kind from the newest to the oldest. `.texts` behind it:
/// [`Self::by_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchCursor {
    /// The place of the text's kind in [`BEST_FIRST`].
    pub rank: usize,
    pub time_ms: i64,
    pub doc: i64,
    /// The page before read the texts themselves, and so does this one: an index that took too long
    /// once is not asked again for each page.
    pub by_text: bool,
}

impl SearchCursor {
    /// Before all texts of a kind and of those after it.
    fn start(rank: usize) -> Self {
        Self {
            rank,
            time_ms: i64::MAX,
            doc: i64::MAX,
            by_text: false,
        }
    }

    fn text(self) -> String {
        let by_text = if self.by_text { BY_TEXT } else { "" };
        format!("{}.{}.{}{by_text}", self.rank, self.time_ms, self.doc)
    }

    fn parse(text: &str) -> Option<Self> {
        let (text, by_text) = match text.strip_suffix(BY_TEXT) {
            Some(place) => (place, true),
            None => (text, false),
        };
        let (rank, place) = text.split_once('.')?;
        let (time_ms, doc) = place.split_once('.')?;
        Some(Self {
            rank: rank.parse().ok().filter(|rank| *rank < BEST_FIRST.len())?,
            time_ms: time_ms.parse().ok()?,
            doc: doc.parse().ok()?,
            by_text,
        })
    }

    /// The less, the earlier a text is told.
    fn order(&self) -> (usize, std::cmp::Reverse<(i64, i64)>) {
        (self.rank, std::cmp::Reverse((self.time_ms, self.doc)))
    }
}

/// What to look for. Every term of `text` (split at white space; `"in quotes"` is one term) must
/// be in the same title, prompt or stretch of a reply, in any letter case.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub text: String,
    /// Only sessions whose working folder is this one or is inside it: an absolute path. A
    /// session's folder is compared as it was stored, this one as given and without its links.
    pub cwd: Option<String>,
    /// Only texts written at or after this time, and before that one.
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    /// Hits of the page ([`DEFAULT_HITS`] when `None`, at most [`MAX_HITS`]).
    pub limit: Option<usize>,
    pub after: Option<SearchCursor>,
}

impl SearchQuery {
    fn page_size(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_HITS).clamp(1, MAX_HITS)
    }
}

/// One matching text.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub session_id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub updated_ms: i64,
    pub source: MatchKind,
    /// The event the text is of: the prompt's `turn_start`, or the first `token` of the reply's
    /// stretch. `None` for a title.
    pub sequence: Option<u64>,
    pub at: SearchCursor,
    /// The text around the first match, on one line.
    pub snippet: Snippet,
}

/// A page of hits: the best kind first, then the newest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    pub next: Option<SearchCursor>,
    /// The texts that were read one by one: 0 when the index answered.
    pub scanned: usize,
    /// Whether a bound was met before the end, so that more could be found. `next` then goes on
    /// from there; without a `next`, sessions could not be indexed, because the store cannot be
    /// written now or because of what is stored of them.
    pub truncated: bool,
    /// Sessions wait to be indexed: `next` is where this search began.
    pub indexing: bool,
}

/// Why a query cannot be searched for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryError {
    #[error("the search text is empty")]
    Empty,
    #[error("the search text is longer than {MAX_QUERY_CHARS} characters or {MAX_TERMS} terms")]
    TooLong,
    #[error("the folder to search in is not an absolute path")]
    RelativeFolder,
}

/// The terms of a query: runs without white space, and what stands between two `"`.
fn terms(text: &str) -> Result<Vec<String>, QueryError> {
    if text.chars().count() > MAX_QUERY_CHARS {
        return Err(QueryError::TooLong);
    }
    let mut terms: Vec<String> = Vec::new();
    let mut term = String::new();
    let mut quoted = false;
    // a `"` that nothing closes is a character like any other
    let mut quotes = text.matches('"').count();
    for c in text.chars().filter(|c| *c != '\0') {
        if c == '"' {
            quotes -= 1;
            if quoted || quotes > 0 {
                quoted = !quoted;
                terms.push(std::mem::take(&mut term));
                continue;
            }
        }
        if c.is_whitespace() && !quoted {
            terms.push(std::mem::take(&mut term));
        } else {
            term.push(c);
        }
    }
    terms.push(term);
    terms.retain(|term| !term.trim().is_empty());
    terms.dedup();
    match terms.len() {
        0 => Err(QueryError::Empty),
        n if n > MAX_TERMS => Err(QueryError::TooLong),
        _ => Ok(terms),
    }
}

/// Whether the index can look a term up: it holds pieces of three characters, and a term in a
/// script without spaces is not left to it.
fn is_indexable(term: &str) -> bool {
    term.chars().count() >= 3 && !term.chars().any(is_unspaced)
}

/// Whether a character is of a script that is written without spaces between words, or (Korean) in
/// which a word is often one or two characters.
fn is_unspaced(c: char) -> bool {
    matches!(u32::from(c),
        0x0E00..=0x0EFF // Thai, Lao
        | 0x0F00..=0x0FFF // Tibetan
        | 0x1000..=0x109F | 0xA9E0..=0xA9FF | 0xAA60..=0xAA7F // Myanmar
        | 0x1780..=0x17FF | 0x19E0..=0x19FF // Khmer
        | 0x1100..=0x11FF | 0xA960..=0xA97F | 0xAC00..=0xD7FF // Korean
        | 0x2E80..=0x2FDF | 0x3005..=0x3007 | 0x3021..=0x3029 | 0x3038..=0x303B // Chinese signs
        | 0x3040..=0x31FF // kana, bopomofo, Korean letters
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF // Chinese characters
        | 0xFF66..=0xFFDC // halfwidth kana and Korean letters
        | 0x1AFF0..=0x1B16F // more kana
        | 0x20000..=0x3FFFF // more Chinese characters
    )
}

fn bounded(text: &str) -> &str {
    let mut end = text.len().min(DOC_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The prompt as it is searched: its text, and the names of what it links or attaches. Neither
/// image data nor the text of an attached file.
fn prompt_text(payload: &Value) -> String {
    let parts: Vec<ContentPart> = payload
        .get("prompt")
        .and_then(|parts| serde_json::from_value(parts.clone()).ok())
        .unwrap_or_default();
    let texts: Vec<String> = parts
        .into_iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text),
            ContentPart::Image { uri, .. } => uri.filter(|uri| !uri.starts_with("data:")),
            ContentPart::ResourceLink { uri, name, .. } => Some(format!("{name} {uri}")),
            ContentPart::Resource { uri, .. } => Some(uri),
        })
        .collect();
    texts.join("\n")
}

fn add(
    conn: &Connection,
    id: &str,
    sequence: Option<u64>,
    source: MatchKind,
    time_ms: i64,
    text: &str,
) -> rusqlite::Result<()> {
    let text = bounded(text.trim());
    if text.is_empty() {
        return Ok(());
    }
    conn.prepare_cached(
        "INSERT INTO ui_search_docs(session_id, sequence, source, time_ms, text) VALUES (?1,?2,?3,?4,?5)",
    )?
    .execute(params![
        id,
        sequence.map(sql_integer),
        source.as_str(),
        time_ms,
        text
    ])?;
    Ok(())
}

/// Whether an event ends a stretch of the session's own reply, or is a prompt.
pub(super) fn is_indexed(kind: &str) -> bool {
    matches!(kind, kind::TURN_START | kind::TOOL_START | kind::TURN_END)
}

/// A stretch of a reply: where it begins, when, and its text.
struct Reply {
    sequence: u64,
    time_ms: i64,
    text: String,
}

/// The session's own reply text before event `before`, back to the last tool call, prompt or end
/// of a turn, and the event it goes back to; the chunks a retry superseded are left out.
fn reply_before(
    conn: &Connection,
    id: &str,
    before: u64,
) -> rusqlite::Result<(u64, Option<Reply>)> {
    let mut statement = conn.prepare_cached(
        "SELECT sequence, kind, payload_json, time_ms FROM ui_events WHERE session_id=?1 AND sequence<?2 AND parent_tool_call_id IS NULL ORDER BY sequence DESC",
    )?;
    let mut rows = statement.query(params![id, sql_integer(before)])?;
    let mut stretch = Vec::new();
    let mut start = 0;
    while let Some(row) = rows.next()? {
        let sequence = row.get::<_, i64>(0)?.max(0) as u64;
        let kind: String = row.get(1)?;
        if is_indexed(&kind) || kind == kind::TOOL_END {
            start = sequence;
            break;
        }
        // of the other kinds only that they are there matters to what a retry supersedes
        let payload = if matches!(kind.as_str(), kind::TOKEN | kind::STREAM_RETRY) {
            serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        stretch.push(CoreEvent {
            event_id: String::new(),
            session_id: String::new(),
            sequence,
            kind,
            payload,
            time_ms: row.get(3)?,
            parent_tool_call_id: None,
            child_sequence: None,
        });
    }
    let mut view = HistoryView::default();
    stretch.into_iter().rev().for_each(|event| view.push(event));
    let mut found: Option<Reply> = None;
    for event in view.finish() {
        if event.kind != kind::TOKEN {
            continue;
        }
        let text = event.payload_str("text").unwrap_or("");
        found
            .get_or_insert_with(|| Reply {
                sequence: event.sequence,
                time_ms: event.time_ms,
                text: String::new(),
            })
            .text
            .push_str(text);
    }
    Ok((start, found))
}

/// Index the stretch of a reply before event `before`, in the place of what was indexed of it
/// when it was cut off. Whether there is one. A secret that no chunk holds whole is masked in the text of all.
fn add_reply(conn: &Connection, id: &str, before: u64, mask: Mask) -> rusqlite::Result<bool> {
    let (start, reply) = reply_before(conn, id, before)?;
    conn.prepare_cached(
        "DELETE FROM ui_search_docs WHERE session_id=?1 AND sequence>?2 AND sequence<?3",
    )?
    .execute(params![id, sql_integer(start), sql_integer(before)])?;
    let Some(reply) = reply else {
        return Ok(false);
    };
    add(
        conn,
        id,
        Some(reply.sequence),
        MatchKind::Reply,
        reply.time_ms,
        &mask(&reply.text),
    )?;
    Ok(true)
}

/// Index what `event`, just stored, completes.
fn add_event(conn: &Connection, event: &CoreEvent, mask: Mask) -> rusqlite::Result<()> {
    if event.parent_tool_call_id.is_some() {
        return Ok(());
    }
    let id = &event.session_id;
    if !is_indexed(&event.kind) {
        return Ok(());
    }
    // a prompt too can come after a reply: that of a turn a crash cut off, which nothing ended
    let replied = add_reply(conn, id, event.sequence, mask)?;
    if event.kind == kind::TURN_START {
        return add(
            conn,
            id,
            Some(event.sequence),
            MatchKind::Prompt,
            event.time_ms,
            &prompt_text(&event.payload),
        );
    }
    if replied {
        return Ok(());
    }
    // A model that does not stream gives its reply only in the turn's result.
    let content = event
        .payload
        .pointer("/result/content")
        .and_then(Value::as_str)
        .filter(|content| event.kind == kind::TURN_END && !content.trim().is_empty());
    let Some(content) = content else {
        return Ok(());
    };
    let indexed = conn
        .prepare_cached(
            "SELECT 1 FROM ui_search_docs WHERE session_id=?1 AND source='reply' AND sequence>(SELECT sequence FROM ui_events WHERE session_id=?1 AND kind='turn_start' AND parent_tool_call_id IS NULL AND sequence<?2 ORDER BY sequence DESC LIMIT 1)",
        )?
        .exists(params![id, event.sequence as i64])?;
    if indexed {
        return Ok(());
    }
    add(
        conn,
        id,
        Some(event.sequence),
        MatchKind::Reply,
        event.time_ms,
        content,
    )
}

/// How far a session's log is indexed.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Mark {
    /// The last event that was looked at; [`Mark::ANEW`] when the session is to be indexed anew.
    sequence: i64,
    /// Whether that event is within a reply that is still being written, whose text so far is not
    /// indexed.
    open: bool,
}

impl Mark {
    const ANEW: i64 = -1;

    /// The mark of a session that is in the index.
    fn of(conn: &Connection, id: &str) -> rusqlite::Result<Option<Self>> {
        conn.prepare_cached("SELECT sequence, open FROM ui_search_sessions WHERE session_id=?1")?
            .query_row([id], |r| {
                Ok(Self {
                    sequence: r.get(0)?,
                    open: r.get(1)?,
                })
            })
            .optional()
            .map(|mark| mark.filter(|mark| mark.sequence > Self::ANEW))
    }

    fn set(self, conn: &Connection, id: &str) -> rusqlite::Result<()> {
        conn.prepare_cached(
            "UPDATE ui_search_sessions SET sequence=?2, open=?3 WHERE session_id=?1",
        )?
        .execute(params![id, self.sequence, self.open])?;
        Ok(())
    }
}

fn remove(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM ui_search_docs WHERE session_id=?1", [id])?;
    conn.execute("DELETE FROM ui_search_sessions WHERE session_id=?1", [id])?;
    Ok(())
}

/// Index a title, unless it is the one that is indexed.
fn set_title(conn: &Connection, id: &str, title: Option<&str>, now: i64) -> rusqlite::Result<()> {
    let title = bounded(title.unwrap_or("").trim());
    let indexed: Option<String> = conn
        .prepare_cached("SELECT text FROM ui_search_docs WHERE session_id=?1 AND sequence IS NULL")?
        .query_row([id], |r| r.get(0))
        .optional()?;
    if indexed.as_deref().unwrap_or("") == title {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM ui_search_docs WHERE session_id=?1 AND sequence IS NULL",
        [id],
    )?;
    add(conn, id, None, MatchKind::Title, now, title)
}

/// What the index holds of a session's row.
struct Row<'a> {
    created_ms: i64,
    updated_ms: i64,
    title: Option<&'a str>,
    title_source: Option<&'a str>,
    owner: Option<&'a str>,
    cwd: Option<&'a str>,
    /// The ranges of the log that a restore hides, as JSON.
    undone: &'a str,
}

/// Where a session's folder really is, for the index. The file system can take long to say it (a folder
/// of another computer), so it is asked before the store is held.
#[derive(Default)]
pub(super) struct Folders(HashMap<String, String>);

impl Folders {
    fn add(&mut self, store: &SessionStore, cwd: String) {
        if let Entry::Vacant(folder) = self.0.entry(cwd) {
            #[cfg(test)]
            if let Some(hook) = store.on_real_path.lock().as_ref() {
                hook();
            }
            #[cfg(not(test))]
            let _ = store;
            let real = off_the_worker(|| real_path(folder.key()));
            folder.insert(real);
        }
    }
}

/// Put a session's row in the index. A session that is not in the index, or is to be indexed anew,
/// is there with none of its log then. `folders` has the row's folder when it is a new one; when it has not
/// (the row or the index was changed at that moment), a search takes the row in.
fn put_row(conn: &Connection, id: &str, row: &Row<'_>, folders: &Folders) -> rusqlite::Result<()> {
    let known = conn
        .prepare_cached(
            "SELECT 1 FROM ui_search_sessions WHERE session_id=?1 AND created_ms=?2 AND sequence>?3",
        )?
        .exists(params![id, row.created_ms, Mark::ANEW])?;
    if !known {
        remove(conn, id)?;
    }
    // the file system is asked where a folder is when it is a new one, not at every write
    let moved = !conn
        .prepare_cached("SELECT 1 FROM ui_search_sessions WHERE session_id=?1 AND cwd IS ?2")?
        .exists(params![id, row.cwd])?;
    let folder = match row.cwd.filter(|_| moved) {
        Some(cwd) => Some(folders.0.get(cwd).ok_or(rusqlite::Error::InvalidQuery)?),
        None => None,
    };
    conn.prepare_cached(
        "INSERT INTO ui_search_sessions(session_id, created_ms, updated_ms, owner, cwd, folder, undone, sequence, open) VALUES (?1,?2,?3,?4,?5,?6,?8,0,0) ON CONFLICT(session_id) DO UPDATE SET updated_ms=?3, owner=?4, cwd=?5, undone=?8, folder=CASE WHEN ?7 THEN ?6 ELSE folder END",
    )?
    .execute(params![id, row.created_ms, row.updated_ms, row.owner, row.cwd, folder, moved, row.undone])?;
    let title = match row.title_source {
        Some("auto") if title_is_hidden(conn, id, row.undone)? => None,
        _ => row.title,
    };
    set_title(conn, id, title, row.updated_ms)
}

/// Whether a restore hides the event that gave session `id` its title, and with it the prompt an automatic
/// title comes from: the session keeps the name, but is not found by what was taken back.
fn title_is_hidden(conn: &Connection, id: &str, undone: &str) -> rusqlite::Result<bool> {
    if undone == "[]" {
        return Ok(false);
    }
    conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM json_each(?2) u WHERE (SELECT MAX(sequence) FROM ui_events WHERE session_id=?1 AND kind='session_info_changed') BETWEEN json_extract(u.value, '$[0]') AND json_extract(u.value, '$[1]'))",
    )?
    .query_row([id, undone], |r| r.get(0))
}

/// [`put_row`] of a session as `state`, just stored at `now`, has it.
fn put_state(
    conn: &Connection,
    id: &str,
    state: &SessionState,
    now: i64,
    folders: &Folders,
) -> rusqlite::Result<()> {
    let created_ms = conn
        .prepare_cached("SELECT created_ms FROM ui_sessions WHERE id=?1")?
        .query_row([id], |r| r.get(0))?;
    let row = Row {
        created_ms,
        updated_ms: now,
        title: state.title.as_deref(),
        title_source: state.title_source.map(|source| source.as_str()),
        owner: state.agent_name.as_deref(),
        cwd: state.cwd.as_deref(),
        undone: &serde_json::to_string(&state.undone).unwrap_or_else(|_| "[]".into()),
    };
    put_row(conn, id, &row, folders)
}

/// [`put_row`] of a session as the store has it, for a row that something else wrote. One that is
/// gone leaves the index.
fn take_row(conn: &Connection, id: &str, folders: &Folders) -> rusqlite::Result<()> {
    type Stored = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    );
    let stored: Option<Stored> = conn
        .prepare_cached(
            "SELECT created_ms, updated_ms, title, CASE WHEN json_valid(state_json) THEN json_extract(state_json, '$.agent_name') END, CASE WHEN json_valid(state_json) THEN json_extract(state_json, '$.cwd') END, COALESCE(CASE WHEN json_valid(state_json) THEN json_extract(state_json, '$.undone') END, '[]'), CASE WHEN json_valid(state_json) THEN json_extract(state_json, '$.title_source') END FROM ui_sessions WHERE id=?1",
        )?
        .query_row([id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?;
    let Some((created_ms, updated_ms, title, owner, cwd, undone, title_source)) = stored else {
        return remove(conn, id);
    };
    let row = Row {
        created_ms,
        updated_ms,
        title: title.as_deref(),
        title_source: title_source.as_deref(),
        owner: owner.as_deref(),
        cwd: cwd.as_deref(),
        undone: &undone,
    };
    put_row(conn, id, &row, folders)
}

/// A session whose log goes on after its mark.
struct Behind {
    id: String,
    mark: Mark,
    /// The end of the log when it was looked at; a session that is being written is not chased.
    last: i64,
    /// Whether a host that runs has the session, so that it ends the reply at the log's end.
    runs: bool,
}

impl Behind {
    fn is_done(&self) -> bool {
        self.mark.sequence >= self.last && (self.runs || !self.mark.open)
    }

    /// Index the next events of the log. `keep`: whether a mark that only moves on is worth
    /// writing; it is not when the store could not be written.
    fn index_slice(
        &mut self,
        conn: &Connection,
        keep: &mut bool,
        mask: Mask,
    ) -> Result<(), StoreError> {
        let mut next = self.mark;
        let mut indexed = Vec::new();
        let mut statement = conn.prepare_cached(
            "SELECT sequence, kind, parent_tool_call_id IS NULL FROM ui_events WHERE session_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3",
        )?;
        let mut rows = statement.query(params![self.id, next.sequence, SLICE_EVENTS as i64])?;
        while let Some(row) = rows.next()? {
            next.sequence = row.get(0)?;
            if !row.get::<_, bool>(2)? {
                continue;
            }
            let kind: String = row.get(1)?;
            if is_indexed(&kind) {
                indexed.push(next.sequence.max(1) as u64);
                next.open = false;
            } else if kind == kind::TOOL_END {
                next.open = false;
            } else if kind == kind::TOKEN {
                next.open = true;
            }
        }
        drop(rows);
        drop(statement);
        // the log can have ended before its end of a moment ago: the session was deleted
        next.sequence = if next.sequence == self.mark.sequence {
            self.last.max(next.sequence)
        } else {
            next.sequence
        };
        let cut_off = next.sequence >= self.last && next.open && !self.runs;
        if indexed.is_empty() && !cut_off {
            if *keep {
                *keep = conn
                    .execute(
                        "UPDATE ui_search_sessions SET sequence=?2, open=?3 WHERE session_id=?1 AND sequence=?4 AND open=?5",
                        params![self.id, next.sequence, next.open, self.mark.sequence, self.mark.open],
                    )
                    .is_ok();
            }
            self.mark = next;
            return Ok(());
        }
        let tx = begin_soon(conn)?;
        match Mark::of(&tx, &self.id)? {
            // deleted, or to be indexed anew: the next search sees to it
            None => {
                self.last = 0;
                self.mark = Mark {
                    sequence: 0,
                    open: false,
                };
                return Ok(());
            }
            // another process, or the session's own writes, went on from the mark meanwhile
            Some(now) if now.sequence > self.mark.sequence => {
                self.mark = now;
                return Ok(());
            }
            Some(_) => {}
        }
        for sequence in indexed {
            // an event this build cannot read is not one to be found
            let Ok(events) = SessionStore::events_after_on(&tx, &self.id, sequence - 1, 1) else {
                continue;
            };
            if let Some(event) = events.first() {
                add_event(&tx, event, mask)?;
            }
        }
        if cut_off {
            add_reply(&tx, &self.id, next.sequence as u64 + 1, mask)?;
            next.open = false;
        }
        next.set(&tx, &self.id)?;
        tx.commit()?;
        self.mark = next;
        Ok(())
    }
}

/// A Windows path without the prefix `\\?\` that a path without links has there. Paths of 260 units
/// and more keep it elsewhere, since Windows does not open them without; here two are compared.
fn without_prefix(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return path.into();
    };
    match rest.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => rest.into(),
        [b'U' | b'u', b'N' | b'n', b'C' | b'c', b'\\', ..] => format!(r"\\{}", &rest[4..]).into(),
        _ => path.into(),
    }
}

/// Whether a path names a folder without another one to start from.
fn is_absolute(path: &str) -> bool {
    match path.as_bytes() {
        [b'/', ..] | [b'\\', b'\\', ..] => true,
        [letter, b':', b'/' | b'\\', ..] => letter.is_ascii_alphabetic(),
        _ => false,
    }
}

/// The parts of a path, so that a folder's are the first ones of all that is inside it. A Windows
/// path has both separators, and names without letter case.
fn parts(path: &str) -> Vec<String> {
    let path = without_prefix(path);
    let start = path.as_bytes();
    let shared = path.starts_with(r"\\");
    let windows = shared
        || (start.first().is_some_and(u8::is_ascii_alphabetic) && start.get(1) == Some(&b':'));
    let mut parts = Vec::new();
    if shared || path.starts_with('/') {
        parts.push(if shared { r"\\" } else { "/" }.to_string());
    }
    let root = parts.len();
    for part in path.split(|c| c == '/' || (windows && c == '\\')) {
        match part {
            "" | "." => {}
            ".." if parts.len() > root => {
                parts.pop();
            }
            part if windows => parts.push(part.to_lowercase()),
            part => parts.push(part.to_string()),
        }
    }
    parts
}

/// A path without links; one that is not there any more, as far as it is.
fn real_path(path: &str) -> String {
    let whole = Path::new(path);
    for folder in whole.ancestors() {
        if let (Ok(real), Ok(rest)) = (canonicalize(folder), whole.strip_prefix(folder)) {
            // (joining nothing would add a separator)
            let real = if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
            return real.to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

/// One line of `text` around the first place one of `terms` is found, and where they are in it.
fn snippet(text: &str, terms: &[String]) -> Snippet {
    let chars: Vec<char> = text.chars().collect();
    // one lower-case character for each, so that a place in one is the place in the other
    let lower = |chars: &[char]| chars.iter().map(|c| fold(*c)).collect::<Vec<char>>();
    let places = |of: &[char], term: &str, most: usize| -> Vec<(usize, usize)> {
        let term: Vec<char> = term.chars().map(fold).collect();
        let windows = of.windows(term.len().max(1)).enumerate();
        let found = windows.filter(|(_, window)| *window == term).take(most);
        found.map(|(at, _)| (at, at + term.len())).collect()
    };
    let whole = lower(&chars);
    let firsts = terms.iter().filter_map(|term| {
        let found = places(&whole, term, 1);
        found.first().map(|(at, _)| *at)
    });
    let at = firsts.min().unwrap_or(0);
    let from = at.saturating_sub(SNIPPET_BEFORE);
    let to = (at + SNIPPET_AFTER).min(chars.len());
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let part: String = chars[from..to].iter().collect();
    let line = format!(
        "{}{}{}",
        if from > 0 { "…" } else { "" },
        one_line(&part),
        if to < chars.len() { "…" } else { "" }
    );
    let shown = lower(&line.chars().collect::<Vec<char>>());
    let mut found: Vec<(usize, usize)> = terms
        .iter()
        .flat_map(|term| places(&shown, &one_line(term), shown.len()))
        .collect();
    found.sort_unstable();
    let mut matches: Vec<[u64; 2]> = Vec::new();
    for (start, end) in found {
        match matches.last_mut() {
            Some(last) if start as u64 <= last[1] => last[1] = last[1].max(end as u64),
            _ => matches.push([start as u64, end as u64]),
        }
    }
    Snippet {
        text: line,
        matches,
    }
}

fn fold(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

fn folded(text: &str) -> String {
    text.chars().map(fold).collect()
}

/// Whether every object of the index is there, those of the full-text index included, and the
/// sessions' table has this build's shape.
fn is_whole(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*)=11 AND EXISTS (SELECT 1 FROM pragma_table_info('ui_search_sessions') WHERE name='cwd') FROM sqlite_master WHERE name IN ('ui_search_docs', 'ui_search_docs_session', 'ui_search_docs_order', 'ui_search_docs_added', 'ui_search_docs_removed', 'ui_search_sessions', 'ui_search_index', 'ui_search_index_data', 'ui_search_index_idx', 'ui_search_index_docsize', 'ui_search_index_config')",
        [],
        |r| r.get(0),
    )
}

/// Make the index unless it is there. What is left of an incomplete one goes first, so that the
/// texts and the full-text index over them always agree.
fn make(conn: &Connection) -> rusqlite::Result<()> {
    if is_whole(conn)? {
        return Ok(());
    }
    conn.execute_batch(DROP)?;
    conn.execute_batch(SCHEMA)
}

/// Whether a text `d` is one to be searched: `?1` is the owner, `?2` the folders
/// ([`SessionStore::folders_in`]). Not one that a restore hides.
const IS_SEARCHED: &str = "m.owner=?1 AND s.closed_reason IS NOT 'deleted' AND (?2 IS NULL OR m.folder IN (SELECT value FROM json_each(?2))) AND NOT EXISTS (SELECT 1 FROM json_each(m.undone) u WHERE d.sequence BETWEEN json_extract(u.value, '$[0]') AND json_extract(u.value, '$[1]'))";
/// The columns [`StoredText`] reads after those of its place.
const TEXT_COLUMNS: &str =
    "d.session_id, d.sequence, d.source, d.text, s.title, m.cwd, s.updated_ms";
/// The session of a text `d`.
const TEXT_SESSION: &str =
    "JOIN ui_search_sessions m ON m.session_id=d.session_id JOIN ui_sessions s ON s.id=d.session_id";

/// A text of the store, with what a hit tells of it.
struct StoredText {
    at: SearchCursor,
    text: String,
    hit: SearchHit,
}

impl StoredText {
    fn place(row: &rusqlite::Row<'_>) -> rusqlite::Result<SearchCursor> {
        Ok(SearchCursor {
            doc: row.get(0)?,
            time_ms: row.get(1)?,
            rank: row.get(2)?,
            by_text: false,
        })
    }

    fn of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Self>> {
        let Some(source) = MatchKind::parse(&row.get::<_, String>(5)?) else {
            return Ok(None);
        };
        let at = Self::place(row)?;
        Ok(Some(Self {
            at,
            text: row.get(6)?,
            hit: SearchHit {
                session_id: row.get(3)?,
                title: row.get(7)?,
                cwd: row.get(8)?,
                updated_ms: row.get(9)?,
                source,
                sequence: row
                    .get::<_, Option<i64>>(4)?
                    .and_then(|sequence| u64::try_from(sequence).ok()),
                at,
                snippet: Snippet {
                    text: String::new(),
                    matches: Vec::new(),
                },
            },
        }))
    }

    fn into_hit(self, terms: &[String]) -> SearchHit {
        SearchHit {
            snippet: snippet(&self.text, terms),
            ..self.hit
        }
    }
}

/// What one search looks for, and where.
struct Search<'a> {
    owner: &'a str,
    /// The folders of the sessions to search, a JSON array; `None`: all.
    folders: Option<String>,
    since_ms: i64,
    until_ms: i64,
    from: SearchCursor,
    terms: &'a [String],
    page_size: usize,
}

/// Texts read at once.
#[derive(Default)]
struct Slice {
    texts: Vec<StoredText>,
    /// The last row read; `None` when it was the last there is.
    end: Option<SearchCursor>,
}

/// How far the sessions without an index were indexed.
#[derive(PartialEq)]
enum CaughtUp {
    All,
    OutOfTime,
    /// Not all: the store cannot be written, or not now, or a session's part of it cannot be
    /// indexed.
    Blocked,
}

/// What an error of the index is about.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    /// The index: an object of it is missing, or the database is damaged. Only then is it built
    /// again.
    Index,
    /// The store as a whole, maybe only now: another process writes, the disk is full.
    Store,
    /// What was being indexed.
    Session,
}

impl Fault {
    fn of(conn: &Connection, error: &StoreError) -> Self {
        use rusqlite::ErrorCode::*;
        let StoreError::Sql(rusqlite::Error::SqliteFailure(cause, _)) = error else {
            return Self::Session;
        };
        match cause.code {
            DatabaseCorrupt => Self::Index,
            // the code of a missing table too, and of much else
            Unknown if is_whole(conn).is_ok_and(|whole| !whole) => Self::Index,
            DatabaseBusy
            | DatabaseLocked
            | DiskFull
            | ReadOnly
            | CannotOpen
            | SystemIoFailure
            | OperationInterrupted
            | OutOfMemory
            | PermissionDenied
            | FileLockingProtocolFailed
            | NotADatabase => Self::Store,
            _ => Self::Session,
        }
    }
}

impl SessionStore {
    /// Make the tables of the index when the store is opened. A database that cannot be written
    /// opens without them: a later write or search makes them.
    pub(super) fn open_search(conn: &Connection) -> bool {
        // another process that is writing at that moment is not waited for
        let _ = conn.busy_timeout(Duration::from_millis(50));
        let made = Self::in_savepoint(conn, make).is_ok();
        let _ = conn.busy_timeout(super::store::BUSY_WAIT);
        made
    }

    /// Run `work`, whole or not at all, inside the transaction that is open (or its own).
    fn in_savepoint<T>(
        conn: &Connection,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        conn.execute_batch("SAVEPOINT ui_search")?;
        match work(conn) {
            Ok(done) => {
                conn.execute_batch("RELEASE ui_search")?;
                Ok(done)
            }
            Err(error) => {
                // SQLite may have rolled the whole transaction back: `error` is what matters
                let _ = conn.execute_batch("ROLLBACK TO ui_search; RELEASE ui_search");
                Err(error)
            }
        }
    }

    /// Update the index inside the write transaction of what it indexes. An index that cannot be
    /// updated costs that write nothing: the session is marked, and a search indexes it anew. Only
    /// when the failure took the transaction with it, as a full disk can, is it the write's too.
    fn update_search(
        &self,
        conn: &Connection,
        id: &str,
        work: impl FnOnce(&Connection) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        let outcome = Self::in_savepoint(conn, |conn| {
            if !self.search_ready.load(Ordering::Relaxed) {
                make(conn)?;
            }
            work(conn)
        });
        if conn.is_autocommit() {
            return outcome;
        }
        let kept = outcome.is_ok()
            || conn
                .execute(
                    "UPDATE ui_search_sessions SET sequence=?2 WHERE session_id=?1",
                    params![id, Mark::ANEW],
                )
                .is_ok();
        self.search_ready.store(kept, Ordering::Relaxed);
        Ok(())
    }

    /// `event` was just stored by the open transaction.
    pub(super) fn index_event(
        &self,
        conn: &Connection,
        event: &CoreEvent,
        mask: Mask,
    ) -> rusqlite::Result<()> {
        if event.parent_tool_call_id.is_some() {
            return Ok(());
        }
        let id = &event.session_id;
        let sequence = sql_integer(event.sequence);
        self.update_search(conn, id, |conn| {
            let Some(mark) = Mark::of(conn, id)? else {
                return Ok(());
            };
            // what a release without an index wrote after the mark comes first: a search indexes
            // it, and this event with it
            let missing = conn
                .prepare_cached(
                    "SELECT 1 FROM ui_events WHERE session_id=?1 AND sequence>?2 AND sequence<?3 AND parent_tool_call_id IS NULL AND kind IN ('turn_start','tool_start','turn_end')",
                )?
                .exists(params![id, mark.sequence, sequence])?;
            if missing {
                return Ok(());
            }
            add_event(conn, event, mask)?;
            Mark {
                sequence,
                open: false,
            }
            .set(conn, id)
        })
    }

    /// What [`Self::index_row`] needs of the file system for a session with `state`, asked while the store
    /// is free: where its folder is, when that is not the one in the index.
    pub(super) fn folder_to_index(&self, id: &str, state: &SessionState) -> Folders {
        let mut folders = Folders::default();
        let Some(cwd) = &state.cwd else {
            return folders;
        };
        let known = self.read(|conn| {
            conn.prepare_cached(
                "SELECT 1 FROM ui_search_sessions WHERE session_id=?1 AND cwd=?2 AND sequence>?3",
            )?
            .exists(params![id, cwd, Mark::ANEW])
        });
        if !known.unwrap_or(false) {
            folders.add(self, cwd.clone());
        }
        folders
    }

    /// The open transaction just stored `state` at `now`: a new session's, or one that changed.
    pub(super) fn index_row(
        &self,
        conn: &Connection,
        id: &str,
        state: &SessionState,
        now: i64,
        folders: &Folders,
    ) -> rusqlite::Result<()> {
        self.update_search(conn, id, |conn| put_state(conn, id, state, now, folders))
    }

    /// The open transaction just made `new_id`, with `state` at `now` and the events of `id` before
    /// `before`.
    pub(super) fn index_fork(
        &self,
        conn: &Connection,
        id: &str,
        (new_id, state, now, folders): (&str, &SessionState, i64, &Folders),
        (before, forked): (u64, u64),
        copied: Option<u64>,
    ) -> rusqlite::Result<()> {
        self.update_search(conn, new_id, |conn| {
            // The row first, so that the copy counts as known: a row for a session the index does
            // not know takes away the texts it finds under that id, and those are the copied ones.
            conn.execute(
                "INSERT INTO ui_search_sessions(session_id, created_ms, updated_ms, undone, sequence, open) VALUES (?1,?2,?2,'[]',0,0)",
                params![new_id, now],
            )?;
            put_state(conn, new_id, state, now, folders)?;
            let before = sql_integer(before);
            let texts: i64 = conn.query_row(
                "SELECT COUNT(*) FROM ui_search_docs WHERE session_id=?1 AND sequence<?2",
                params![id, before],
                |row| row.get(0),
            )?;
            // a source without an index, or one that was indexed anew while its texts were copied,
            // leaves the copy to be indexed from its own log
            let whole = copied.is_some_and(|copied| copied == u64::try_from(texts).unwrap_or(0));
            let Some(mark) = Mark::of(conn, id)?.filter(|_| whole) else {
                conn.execute(
                    "DELETE FROM ui_search_docs WHERE session_id=?1 AND sequence IS NOT NULL",
                    [new_id],
                )?;
                return Ok(());
            };
            let forked = sql_integer(forked);
            // a copy up to a prompt ends where the source has indexed all before it
            if mark.sequence < forked {
                mark
            } else {
                Mark {
                    sequence: forked - 1,
                    open: false,
                }
            }
            .set(conn, new_id)
        })
    }

    /// The next texts of session `id` before event `before`, after the text `after`, given to its
    /// copy inside an open transaction: the last one's id and how many, or `None` when there are no
    /// more.
    pub(super) fn index_fork_piece(
        &self,
        conn: &Connection,
        (id, new_id): (&str, &str),
        before: u64,
        after: i64,
    ) -> rusqlite::Result<Option<(i64, u64)>> {
        if !self.search_ready.load(Ordering::Relaxed) {
            Self::in_savepoint(conn, make)?;
        }
        let (count, last): (i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), MAX(id) FROM (SELECT id FROM ui_search_docs WHERE session_id=?1 AND sequence<?2 AND id>?3 ORDER BY id LIMIT ?4)",
            params![id, sql_integer(before), after, FORK_PAGE as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let Some(last) = last else { return Ok(None) };
        conn.execute(
            "INSERT INTO ui_search_docs(session_id, sequence, source, time_ms, text) SELECT ?2, sequence, source, time_ms, text FROM ui_search_docs WHERE session_id=?1 AND sequence<?3 AND id>?4 AND id<=?5 ORDER BY id",
            params![id, new_id, sql_integer(before), after, last],
        )?;
        Ok(Some((last, u64::try_from(count).unwrap_or(0))))
    }

    /// Take a session out of the index, inside the transaction that removes it. A broken index,
    /// which cannot give it up, goes whole, and is built again from the sessions that are left. Any
    /// other failure is the removal's: no session goes and leaves its texts.
    pub(super) fn unindex(&self, conn: &Connection, id: &str) -> Result<(), StoreError> {
        let Err(error) = Self::in_savepoint(conn, |conn| remove(conn, id)) else {
            return Ok(());
        };
        let error = StoreError::from(error);
        if conn.is_autocommit() || Fault::of(conn, &error) != Fault::Index {
            return Err(error);
        }
        self.search_ready.store(false, Ordering::Relaxed);
        Ok(conn.execute_batch(DROP)?)
    }

    fn fault(&self, error: &StoreError) -> Fault {
        Fault::of(&self.connection(), error)
    }

    /// Hold the store for `work`, then let who waits for it go first. A search does not wait long
    /// for another process that writes.
    fn hold<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let conn = self.connection();
        let _ = conn.busy_timeout(CATCH_UP_WAIT);
        let done = work(&conn);
        let _ = conn.busy_timeout(super::store::BUSY_WAIT);
        parking_lot::MutexGuard::unlock_fair(conn);
        done
    }

    /// [`Self::hold`] for a write, whole or not at all.
    fn hold_to_write<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.hold(|conn| {
            let tx = begin_soon(conn)?;
            let done = work(&tx)?;
            tx.commit()?;
            Ok(done)
        })
    }

    /// Bring the index to where the store is, for as long as `go_on` says so: sessions that are
    /// gone leave it, changed rows are taken in, and the logs of `owner`'s sessions are indexed to
    /// their ends. Each of the three gets one step at least. A session that cannot be indexed is
    /// left out, and keeps no other from it.
    fn catch_up(
        &self,
        owner: &str,
        mask: Mask,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<CaughtUp, StoreError> {
        let gone: Option<Vec<String>> = self.hold(|conn| {
            if !self.search_ready.load(Ordering::Relaxed) {
                if !Self::open_search(conn) {
                    return Ok(None);
                }
                self.search_ready.store(true, Ordering::Relaxed);
            }
            let gone = conn
                .prepare_cached(
                    "SELECT session_id FROM ui_search_sessions m WHERE NOT EXISTS (SELECT 1 FROM ui_sessions s WHERE s.id=m.session_id)",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(Some(gone))
        })?;
        let Some(gone) = gone else {
            return Ok(CaughtUp::Blocked);
        };
        for (n, id) in gone.iter().enumerate() {
            if n > 0 && !go_on() {
                return Ok(CaughtUp::OutOfTime);
            }
            if let Err(error) =
                self.hold_to_write(|conn| Ok(take_row(conn, id, &Folders::default())?))
            {
                match self.fault(&error) {
                    Fault::Index => return Err(error),
                    // no search finds them: a text is only told with its session's row
                    Fault::Store => break,
                    Fault::Session => {}
                }
            }
        }
        let mut left_out = false;
        let mut after = String::new();
        let mut folders = Folders::default();
        loop {
            // the changed sessions, each with its folder when that is a new one
            let changed = self.hold(|conn| {
                let changed: Vec<(String, Option<String>)> = conn
                    .prepare_cached(
                        "SELECT s.id, CASE WHEN json_valid(s.state_json) THEN CASE WHEN json_type(s.state_json, '$.cwd')='text' AND (m.session_id IS NULL OR m.sequence<0 OR m.created_ms<>s.created_ms OR m.cwd IS NOT json_extract(s.state_json, '$.cwd')) THEN json_extract(s.state_json, '$.cwd') END END FROM ui_sessions s LEFT JOIN ui_search_sessions m ON m.session_id=s.id WHERE s.id>?2 AND (m.session_id IS NULL OR m.sequence<0 OR m.updated_ms<>s.updated_ms OR m.created_ms<>s.created_ms) ORDER BY s.id LIMIT ?1",
                    )?
                    .query_map(params![SLICE_EVENTS as i64, after], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<Result<_, _>>()?;
                Ok(changed)
            });
            let changed = changed.map(|changed| {
                let ids = changed.into_iter().map(|(id, cwd)| {
                    if let Some(cwd) = cwd {
                        folders.add(self, cwd);
                    }
                    id
                });
                ids.collect::<Vec<String>>()
            });
            let taken = changed.and_then(|changed| {
                self.hold(|conn| {
                    if !changed.is_empty() {
                        let tx = begin_soon(conn)?;
                        for id in &changed {
                            let taken =
                                Self::in_savepoint(&tx, |conn| take_row(conn, id, &folders));
                            if let Err(error) = taken {
                                let error = StoreError::from(error);
                                if tx.is_autocommit() || Fault::of(&tx, &error) != Fault::Session {
                                    return Err(error);
                                }
                                left_out = true;
                            }
                        }
                        tx.commit()?;
                    }
                    Ok(changed)
                })
            });
            match taken {
                Ok(mut changed) if changed.len() == SLICE_EVENTS => {
                    if !go_on() {
                        return Ok(CaughtUp::OutOfTime);
                    }
                    after = changed.pop().unwrap_or_default();
                }
                Ok(_) => break,
                Err(error) if self.fault(&error) == Fault::Index => return Err(error),
                // the store is another process's to write now, or cannot be written
                Err(_) => return Ok(CaughtUp::Blocked),
            }
        }
        let mut first = true;
        let mut keep = true;
        for mut session in self.behind(owner)? {
            while !session.is_done() {
                let is_first = std::mem::take(&mut first);
                if !is_first && !go_on() {
                    return Ok(CaughtUp::OutOfTime);
                }
                let Err(error) = self.hold(|conn| session.index_slice(conn, &mut keep, mask))
                else {
                    continue;
                };
                match self.fault(&error) {
                    Fault::Index => return Err(error),
                    Fault::Store => return Ok(CaughtUp::Blocked),
                    Fault::Session => {
                        left_out = true;
                        // it was no step on: the next session gets that one
                        first = is_first;
                        break;
                    }
                }
            }
        }
        Ok(if left_out {
            CaughtUp::Blocked
        } else {
            CaughtUp::All
        })
    }

    /// The sessions of `owner` whose logs are not indexed to their ends, the last used first.
    fn behind(&self, owner: &str) -> Result<Vec<Behind>, StoreError> {
        let behind: Vec<(Behind, Option<SessionOwner>)> = self.hold(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT * FROM (SELECT m.session_id, m.sequence, m.open, COALESCE((SELECT MAX(sequence) FROM ui_events e WHERE e.session_id=m.session_id), 0) AS last, o.host, o.pid, o.start_token, s.updated_ms FROM ui_search_sessions m JOIN ui_sessions s ON s.id=m.session_id LEFT JOIN ui_session_owners o ON o.session_id=m.session_id WHERE m.owner=?1) WHERE sequence<last OR open ORDER BY updated_ms DESC",
                )?
                .query_map([owner], |r| {
                    let session = Behind {
                        id: r.get(0)?,
                        mark: Mark {
                            sequence: r.get(1)?,
                            open: r.get(2)?,
                        },
                        last: r.get(3)?,
                        runs: false,
                    };
                    let host: Option<String> = r.get(4)?;
                    let holder = match host {
                        Some(host) => Some(SessionOwner {
                            host,
                            pid: r.get(5)?,
                            start_token: r.get(6)?,
                        }),
                        None => None,
                    };
                    Ok((session, holder))
                })?
                .collect::<Result<_, _>>()?)
        })?;
        Ok(behind
            .into_iter()
            .map(|(session, holder)| Behind {
                runs: holder.is_some_and(|holder| super::owner_runs(&holder)),
                ..session
            })
            .collect())
    }

    /// The folders of `owner`'s sessions that are `folder` or inside it, as a JSON array: by the text of
    /// both, and without the links in `folder` when some session's folder is that one or outside it. A
    /// folder no session names is not looked for in the file system, nor is one of another computer.
    fn folders_in(
        &self,
        owner: &str,
        folder: &str,
        resolve: &dyn Fn(&str) -> String,
    ) -> Result<String, StoreError> {
        let stored: Vec<(String, Option<String>)> = self.hold(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT DISTINCT folder, cwd FROM ui_search_sessions WHERE owner=?1 AND folder IS NOT NULL",
                )?
                .query_map([owner], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })?;
        let stored: Vec<_> = (stored.into_iter())
            .map(|(real, given)| (parts(&real), given.map(|given| parts(&given)), real))
            .collect();
        let asked = parts(folder);
        let mut outer = Vec::new();
        let elsewhere = [r"\\", "//"].iter().any(|start| folder.starts_with(start));
        let named = stored.iter().any(|(real, given, _)| {
            asked.starts_with(real) || given.as_ref().is_some_and(|given| asked.starts_with(given))
        });
        if named && !elsewhere {
            outer.push(parts(&resolve(folder)));
        }
        // with links and `..` in it, only the file system knows which folder that is
        if !folder.split(['/', '\\']).any(|part| part == "..") {
            outer.push(asked);
        }
        let inside = |inner: &Vec<String>| outer.iter().any(|outer| inner.starts_with(outer));
        let folders: std::collections::BTreeSet<String> = (stored.into_iter())
            .filter(|(real, given, _)| inside(real) || given.as_ref().is_some_and(inside))
            .map(|(_, _, folder)| folder)
            .collect();
        Ok(serde_json::to_string(&folders)?)
    }

    /// Put an empty index in the place of a broken one. Whether that was possible.
    fn rebuild(&self, conn: &Connection) -> bool {
        let made = Self::in_savepoint(conn, |conn| {
            conn.execute_batch(DROP)?;
            conn.execute_batch(SCHEMA)
        })
        .is_ok();
        self.search_ready.store(made, Ordering::Relaxed);
        made
    }

    /// Search the sessions agent `owner` made; no other agent's are looked at. `mask` hides what the
    /// host knows of secrets in a reply that is indexed now.
    pub fn search(
        &self,
        owner: &str,
        query: &SearchQuery,
        mask: Mask,
    ) -> Result<Result<SearchPage, QueryError>, StoreError> {
        let started = Instant::now();
        // the texts get their own time, which starts when they are read: what the index took is
        // not missing there
        let mut reading = None;
        self.search_within(
            owner,
            query,
            mask,
            &mut || started.elapsed() < SEARCH_TIME,
            &mut || reading.get_or_insert_with(Instant::now).elapsed() < SEARCH_TIME,
        )
    }

    /// [`Self::search_within`] with one bound for all.
    #[cfg(test)]
    fn search_while(
        &self,
        owner: &str,
        query: &SearchQuery,
        mask: Mask,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<Result<SearchPage, QueryError>, StoreError> {
        let go_on = std::cell::RefCell::new(go_on);
        self.search_within(
            owner,
            query,
            mask,
            &mut || (*go_on.borrow_mut())(),
            &mut || (*go_on.borrow_mut())(),
        )
    }

    /// [`Self::search`], bounded by `go_on` and, where the texts themselves are read, by `read_on`:
    /// asked before each step but the first, with the store free. One step is always made, so that
    /// asking again from `next` comes to an end.
    fn search_within(
        &self,
        owner: &str,
        query: &SearchQuery,
        mask: Mask,
        go_on: &mut dyn FnMut() -> bool,
        read_on: &mut dyn FnMut() -> bool,
    ) -> Result<Result<SearchPage, QueryError>, StoreError> {
        let terms = match terms(&query.text) {
            Ok(terms) => terms,
            Err(error) => return Ok(Err(error)),
        };
        if query.cwd.as_deref().is_some_and(|cwd| !is_absolute(cwd)) {
            return Ok(Err(QueryError::RelativeFolder));
        }
        let mut page = self.search_stored(owner, query, &terms, mask, go_on, read_on);
        if matches!(&page, Err(error) if self.fault(error) == Fault::Index) {
            page = if self.hold(|conn| Ok(self.rebuild(conn)))? {
                self.search_stored(owner, query, &terms, mask, go_on, read_on)
            } else {
                Ok(SearchPage {
                    truncated: true,
                    ..Default::default()
                })
            };
        }
        page.map(Ok)
    }

    fn search_stored(
        &self,
        owner: &str,
        query: &SearchQuery,
        terms: &[String],
        mask: Mask,
        go_on: &mut dyn FnMut() -> bool,
        read_on: &mut dyn FnMut() -> bool,
    ) -> Result<SearchPage, StoreError> {
        let caught_up = self.catch_up(owner, mask, go_on)?;
        let from = query.after.unwrap_or(SearchCursor::start(0));
        if caught_up == CaughtUp::OutOfTime {
            // A session still to be indexed can hold texts newer than any hit of now: none is told
            // before all are indexed, or the pages after this one would miss those.
            return Ok(SearchPage {
                next: Some(from),
                truncated: true,
                indexing: true,
                ..Default::default()
            });
        }
        if !self.search_ready.load(Ordering::Relaxed) {
            return Ok(SearchPage {
                truncated: true,
                ..Default::default()
            });
        }
        let search = Search {
            owner,
            folders: match &query.cwd {
                Some(folder) => Some(self.folders_in(owner, folder, &real_path)?),
                None => None,
            },
            since_ms: query.since_ms.unwrap_or(i64::MIN),
            until_ms: query.until_ms.unwrap_or(i64::MAX),
            from,
            terms,
            page_size: query.page_size(),
        };
        let looked_up = if !from.by_text && terms.iter().all(|term| is_indexable(term)) {
            self.look_up(&search, go_on)?
        } else {
            None
        };
        let mut page = match looked_up {
            Some(page) => page,
            None => {
                let mut page = self.scan(&search, read_on)?;
                page.next = page.next.map(|next| SearchCursor {
                    by_text: true,
                    ..next
                });
                page
            }
        };
        page.truncated |= caught_up == CaughtUp::Blocked;
        Ok(page)
    }

    /// The hits the index has for the terms. The index does not know the order of kind and time, so all
    /// that match are looked at, by that alone; the texts are read for the page only.
    /// `None` when that took too long: so many match, then, that reading the newest texts finds a
    /// page, and unlike this it can go on from where it stopped.
    fn look_up(
        &self,
        search: &Search<'_>,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<Option<SearchPage>, StoreError> {
        let matching: Vec<String> = search
            .terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect();
        let matching = matching.join(" AND ");
        let mut found: Vec<SearchCursor> = Vec::new();
        let mut below = i64::MAX;
        loop {
            let more = self.hold(|conn| {
                let top: Option<i64> = conn
                    .prepare_cached("SELECT MAX(id) FROM ui_search_docs WHERE id<?1")?
                    .query_row([below], |r| r.get(0))?;
                let Some(top) = top else {
                    return Ok(false);
                };
                below = top.saturating_sub(SLICE_LOOK_UP - 1);
                let mut statement = conn.prepare_cached(&format!(
                    "SELECT d.id, d.time_ms, {RANK} FROM ui_search_index i CROSS JOIN ui_search_docs d ON d.id=i.rowid {TEXT_SESSION} WHERE ui_search_index MATCH ?3 AND i.rowid>=?4 AND i.rowid<=?5 AND d.time_ms>=?6 AND d.time_ms<?7 AND ({RANK}>?8 OR ({RANK}=?8 AND (d.time_ms, d.id)<(?9, ?10))) AND {IS_SEARCHED}"
                ))?;
                let places = statement.query_map(
                    params![
                        search.owner,
                        search.folders,
                        matching,
                        below,
                        top,
                        search.since_ms,
                        search.until_ms,
                        search.from.rank,
                        search.from.time_ms,
                        search.from.doc,
                    ],
                    StoredText::place,
                )?;
                for place in places {
                    found.push(place?);
                }
                Ok(true)
            })?;
            found.sort_unstable_by_key(SearchCursor::order);
            found.truncate(search.page_size + 1);
            if !more {
                break;
            }
            if !go_on() {
                return Ok(None);
            }
        }
        let more = found.len() > search.page_size;
        found.truncate(search.page_size);
        let mut page = SearchPage {
            next: found.last().copied().filter(|_| more),
            ..Default::default()
        };
        for at in found {
            // one that has left the index meanwhile is no hit any more
            let text = self.hold(|conn| {
                Ok(conn
                    .prepare_cached(&format!(
                        "SELECT d.id, d.time_ms, {RANK}, {TEXT_COLUMNS} FROM ui_search_docs d {TEXT_SESSION} WHERE d.id=?3 AND d.time_ms=?4 AND {IS_SEARCHED}"
                    ))?
                    .query_row(
                        params![search.owner, search.folders, at.doc, at.time_ms],
                        StoredText::of,
                    )
                    .optional()?
                    .flatten())
            })?;
            page.hits
                .extend(text.map(|text| text.into_hit(search.terms)));
        }
        Ok(Some(page))
    }

    /// The hits among the texts themselves, read slice by slice.
    fn scan(
        &self,
        search: &Search<'_>,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<SearchPage, StoreError> {
        let looked_for: Vec<String> = search.terms.iter().map(|term| folded(term)).collect();
        let mut page = SearchPage::default();
        let mut last = search.from;
        loop {
            let slice = self.hold(|conn| Self::slice(conn, search, last))?;
            for text in slice.texts {
                page.scanned += 1;
                let searched = folded(&text.text);
                if !looked_for
                    .iter()
                    .all(|term| searched.contains(term.as_str()))
                {
                    continue;
                }
                if page.hits.len() == search.page_size {
                    page.next = Some(last);
                    return Ok(page);
                }
                last = text.at;
                page.hits.push(text.into_hit(search.terms));
            }
            let Some(end) = slice.end else {
                return Ok(page);
            };
            last = end;
            if !go_on() {
                page.next = Some(last);
                page.truncated = true;
                return Ok(page);
            }
        }
    }

    /// The next texts before `from` that the search's filters let through.
    fn slice(
        conn: &Connection,
        search: &Search<'_>,
        from: SearchCursor,
    ) -> Result<Slice, StoreError> {
        let mut slice = Slice::default();
        let (mut read, mut bytes) = (0, 0);
        let mut from = from;
        while let Some(kind) = BEST_FIRST.get(from.rank) {
            // the filters are a column, so that the texts they keep out count as read too
            let mut statement = conn.prepare_cached(&format!(
                "SELECT d.id, d.time_ms, {RANK}, {TEXT_COLUMNS}, {IS_SEARCHED} FROM ui_search_docs d INDEXED BY ui_search_docs_order CROSS {TEXT_SESSION} WHERE d.source=?3 AND d.time_ms>=?4 AND d.time_ms<?5 AND (d.time_ms, d.id)<(?6, ?7) ORDER BY d.time_ms DESC, d.id DESC"
            ))?;
            let mut rows = statement.query(params![
                search.owner,
                search.folders,
                kind.as_str(),
                search.since_ms,
                search.until_ms,
                from.time_ms,
                from.doc
            ])?;
            while let Some(row) = rows.next()? {
                if row.get::<_, Option<bool>>(10)?.unwrap_or(false) {
                    slice.texts.extend(StoredText::of(row)?);
                }
                if let ValueRef::Text(text) | ValueRef::Blob(text) = row.get_ref(6)? {
                    bytes += text.len();
                }
                read += 1;
                if read == SLICE_TEXTS || bytes >= SLICE_BYTES {
                    slice.end = Some(StoredText::place(row)?);
                    return Ok(slice);
                }
            }
            from = SearchCursor::start(from.rank + 1);
        }
        Ok(slice)
    }
}

impl SessionHost {
    /// `session.search` over the sessions of this host's agent, open or only stored: the best match
    /// first (a title, then a prompt, then a reply), then the newest, with the first
    /// [`SESSION_MATCHES`] of one session together. A session whose other matches begin on a later
    /// page comes again there.
    pub async fn search(&self, request: SearchRequest) -> Result<contract::SearchPage, UiError> {
        let most = request.limit.unwrap_or(limits::SEARCH_PAGE_DEFAULT);
        if most == 0 {
            return Err(UiError::invalid_argument("limit must be at least 1"));
        }
        let most = most.min(limits::SEARCH_PAGE) as usize;
        let after = match &request.cursor {
            None => None,
            Some(cursor) => Some(
                SearchCursor::parse(cursor)
                    .ok_or_else(|| UiError::invalid_argument("cursor is not one a search gave"))?,
            ),
        };
        let query = SearchQuery {
            text: request.query,
            cwd: request.cwd,
            since_ms: request.since_ms,
            until_ms: request.until_ms,
            limit: Some(MAX_HITS),
            after,
        };
        let (store, owner) = (self.store().clone(), self.factory().agent_info().0);
        let mask = self.searched_mask();
        let turn = self.inner.searches.clone().acquire_owned().await;
        let page = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            store.search(&owner, &query, &mask)
        });
        let page = page.await.map_err(|_| shutting_down())?;
        let page = page
            .map_err(ui_store_error)?
            .map_err(|error| UiError::invalid_argument(error.to_string()))?;
        Ok(by_session(page, most))
    }

    /// Hides the secrets of this host's agent and of the sessions that are open.
    fn searched_mask(&self) -> impl Fn(&str) -> String + Send + 'static {
        let known = Redactor::new(self.factory().secrets());
        let live: Vec<_> = self.inner.live.lock().values().cloned().collect();
        for session in live {
            known.join(session.redactor());
        }
        move |text| known.mask(text)
    }
}

/// The hits of the first `most` sessions, by session.
fn by_session(page: SearchPage, most: usize) -> contract::SearchPage {
    let mut results: Vec<SearchResult> = Vec::new();
    let mut next = page.next;
    let by_text = page.scanned > 0;
    let mut last = None;
    for hit in page.hits {
        let known = results.iter().position(|r| r.session_id == hit.session_id);
        let at = match known {
            Some(at) => at,
            None if results.len() == most => {
                next = last;
                break;
            }
            None => {
                results.push(SearchResult {
                    session_id: hit.session_id,
                    title: hit.title,
                    cwd: hit.cwd,
                    updated_at: rfc3339(hit.updated_ms),
                    matches: Vec::new(),
                });
                results.len() - 1
            }
        };
        last = Some(SearchCursor { by_text, ..hit.at });
        if results[at].matches.len() == SESSION_MATCHES {
            continue;
        }
        results[at].matches.push(SearchMatch {
            sequence: hit.sequence,
            kind: hit.source,
            snippet: hit.snippet,
        });
    }
    contract::SearchPage {
        results,
        next_cursor: next.map(SearchCursor::text),
        indexing: page.indexing,
        scanned: page.scanned > 0,
        truncated: page.truncated,
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

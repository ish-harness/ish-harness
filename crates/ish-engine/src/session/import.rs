//! The sessions of a 0.2.0 control database: the messages of its `session_messages` table, which
//! that release listed, loaded and forked as sessions, brought into the session store. The database
//! is only read. A session keeps its id and is imported once; what cannot be imported is named.
//! What this release itself adds to that table is not of 0.2.0 and is left there.

use super::fork::put_event;
use super::store::{SessionState, SessionStore, StoreError};
use super::title::title_of;
use crate::history_shape::answer_open_calls;
use crate::types::{ChatMessage, MessagePart, ToolCall};
use ish_data_plane::events::{
    kind, payload, ContentPart, CoreEvent, TitleSource, TurnSource, TurnStart,
};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

/// Which sessions were imported, with what had to be left out. A row outlives its session, so that
/// a deleted one does not come back.
const IMPORTS: &str = "CREATE TABLE IF NOT EXISTS ui_imports(session_id TEXT PRIMARY KEY, \
                       messages INTEGER NOT NULL, left_out TEXT) WITHOUT ROWID";

/// What [`SessionStore::import_control_database`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// The sessions imported by this call.
    pub imported: Vec<String>,
    /// What the database holds that the session store does not, one entry each.
    pub not_imported: Vec<String>,
}

/// One row of `session_messages`.
struct Row {
    message: Result<ChatMessage, String>,
    /// Tool calls that could not be read; the rest of the message is kept.
    lost_calls: bool,
    time_ms: i64,
}

fn text_of(value: ValueRef<'_>) -> Result<Option<String>, String> {
    match value {
        ValueRef::Null => Ok(None),
        ValueRef::Text(text) => std::str::from_utf8(text)
            .map(|text| Some(text.to_string()))
            .map_err(|_| "its text is not UTF-8".to_string()),
        _ => Err("it holds a value that is not text".to_string()),
    }
}

/// The connection the import reads through.
fn open_source(database: &Path) -> rusqlite::Result<Connection> {
    let source = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    source.busy_timeout(std::time::Duration::from_secs(30))?;
    source.pragma_update(None, "query_only", true)?;
    let readable = source.query_row("SELECT COUNT(*) FROM sqlite_master", [], |_| Ok(()));
    let Err(error) = readable else {
        return Ok(source);
    };
    // A database in WAL mode needs a file beside it even to be read, which a folder that cannot
    // be written does not take. Without a log there is nothing but the database itself to read.
    let mut log = database.as_os_str().to_owned();
    log.push("-wal");
    let refused = matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::ReadOnly | ErrorCode::CannotOpen)
    );
    if !refused || std::fs::metadata(log).is_ok_and(|log| log.len() > 0) {
        return Err(error);
    }
    Connection::open_with_flags(
        immutable_uri(database),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
}

/// `database` as the URI of a file that nobody changes.
fn immutable_uri(database: &Path) -> String {
    let path = database.to_string_lossy();
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    };
    let start = if path.starts_with("//") {
        "file://"
    } else if cfg!(windows) && path.get(1..2) == Some(":") {
        "file:///"
    } else {
        "file:"
    };
    let escaped: String = path
        .bytes()
        .map(|byte| match byte {
            b'%' | b'?' | b'#' => format!("%{byte:02X}"),
            byte if byte.is_ascii() => char::from(byte).to_string(),
            byte => format!("%{byte:02X}"),
        })
        .collect();
    format!("{start}{escaped}?immutable=1")
}

/// Which rows of the message table 0.2.0 wrote, as an SQL condition. A table that still has the
/// columns of 0.2.0 holds its rows only, as this release converts a table before it writes in it.
/// In a converted one they are those the conversion moved; a table this release made has none.
fn rows_of_0_2_0(source: &Connection, typed: bool) -> rusqlite::Result<Option<String>> {
    if !typed {
        return Ok(Some("1".to_string()));
    }
    let converted = source
        .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='ish_messages_0_2_0'")?
        .exists([])?;
    if !converted {
        return Ok(None);
    }
    let last: i64 =
        source.query_row("SELECT last FROM ish_messages_0_2_0", [], |row| row.get(0))?;
    Ok(Some(format!("message_id <= {last}")))
}

/// The rows of session `id` that are of 0.2.0, in the order it showed them. `typed`: the table holds
/// `content_json` (this release has migrated it) and not `content`.
fn rows_of(
    source: &Connection,
    id: &str,
    typed: bool,
    of_0_2_0: &str,
) -> rusqlite::Result<Vec<Row>> {
    let content = if typed { "content_json" } else { "content" };
    source
        .prepare(&format!(
            "SELECT role, {content}, tool_calls_json, tool_call_id, name, created_at \
             FROM session_messages WHERE session_id=?1 AND {of_0_2_0} ORDER BY created_at, rowid"
        ))?
        .query_map([id], |row| {
            let time_ms = match row.get_ref(5)? {
                ValueRef::Real(seconds) => (seconds * 1000.0) as i64,
                ValueRef::Integer(seconds) => seconds.saturating_mul(1000),
                _ => 0,
            };
            let mut lost_calls = false;
            let message = (|| {
                let text = |column| {
                    row.get_ref(column)
                        .map_err(|error| error.to_string())
                        .and_then(text_of)
                };
                let role = text(0)?.unwrap_or_default();
                if !["system", "user", "assistant", "tool"].contains(&role.as_str()) {
                    return Err(format!("its role is '{role}'"));
                }
                let content = match text(1)? {
                    Some(parts) if typed => serde_json::from_str::<Vec<MessagePart>>(&parts)
                        .map_err(|error| format!("its content cannot be read: {error}"))?,
                    Some(text) => vec![MessagePart::text(text)],
                    None => Vec::new(),
                };
                let tool_calls = match text(2) {
                    Ok(None) => None,
                    Ok(Some(calls)) => {
                        match serde_json::from_str::<Option<Vec<ToolCall>>>(&calls) {
                            Ok(calls) => calls.filter(|calls| !calls.is_empty()),
                            Err(_) => {
                                lost_calls = true;
                                None
                            }
                        }
                    }
                    Err(_) => {
                        lost_calls = true;
                        None
                    }
                };
                Ok(ChatMessage {
                    role,
                    content,
                    name: text(4)?,
                    tool_calls,
                    tool_call_id: text(3)?,
                })
            })();
            Ok(Row {
                message,
                lost_calls,
                time_ms,
            })
        })?
        .collect()
}

fn parts_of(message: &ChatMessage) -> Vec<ContentPart> {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(ContentPart::Text { text: text.clone() }),
            MessagePart::Image { media_type, data } => Some(ContentPart::Image {
                data: data.clone(),
                mime_type: media_type.clone(),
                uri: None,
            }),
            _ => None,
        })
        .collect()
}

fn said(message: &ChatMessage) -> String {
    let texts = message.content.iter().filter_map(|part| match part {
        MessagePart::Text { text } => Some(text.as_str()),
        _ => None,
    });
    texts.collect::<Vec<_>>().join("")
}

/// The log of a conversation: a turn per user message.
struct Log<'a> {
    id: &'a str,
    events: Vec<CoreEvent>,
    turn: Option<String>,
    turns: usize,
    reply: String,
    calls: usize,
    /// The tool each call named, for a result that says no name.
    names: std::collections::HashMap<String, String>,
    time_ms: i64,
}

impl Log<'_> {
    fn push(&mut self, kind: &str, payload: Value) {
        let sequence = self.events.len() as u64 + 1;
        let event = CoreEvent {
            event_id: format!("{}:{sequence:016x}", self.id),
            session_id: self.id.to_string(),
            sequence,
            kind: kind.to_string(),
            payload,
            time_ms: self.time_ms,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        #[cfg(test)]
        crate::event_schemas::session(&event);
        self.events.push(event);
    }

    fn start(&mut self, prompt: Vec<ContentPart>) {
        self.end();
        self.turns += 1;
        let turn_id = format!("imported-{}", self.turns);
        let start = TurnStart {
            turn_id: turn_id.clone(),
            prompt,
            source: TurnSource::Prompt,
            message_id: None,
            command: None,
        };
        self.push(kind::TURN_START, payload(&start));
        self.turn = Some(turn_id);
    }

    fn end(&mut self) {
        let Some(turn_id) = self.turn.take() else {
            return;
        };
        let result = json!({
            "content": std::mem::take(&mut self.reply),
            "stop_reason": "end_turn",
            "tool_calls_count": std::mem::take(&mut self.calls),
        });
        let end = json!({"turn_id": turn_id, "stop_reason": "end_turn", "result": result});
        self.push(kind::TURN_END, end);
    }

    fn message(&mut self, message: &ChatMessage) {
        if message.role == "system" {
            return;
        }
        if message.role == "user" {
            return self.start(parts_of(message));
        }
        if self.turn.is_none() {
            self.start(Vec::new());
        }
        if message.role == "tool" {
            let called = message
                .tool_call_id
                .as_ref()
                .and_then(|id| self.names.get(id));
            let result = json!({
                "id": message.tool_call_id,
                "name": message.name.as_ref().or(called).map_or("tool", String::as_str),
                "status": "completed",
                "kind": "other", "locations": [], "result": said(message),
            });
            return self.push(kind::TOOL_END, result);
        }
        let text = said(message);
        if !text.is_empty() {
            self.push(kind::TOKEN, json!({"text": text, "attempt": 1}));
            self.reply = text;
        }
        for call in message.tool_calls.iter().flatten() {
            self.calls += 1;
            self.names.insert(call.id.clone(), call.name.clone());
            let start = json!({
                "id": call.id, "name": call.name, "kind": "other", "title": call.name,
                "arguments": call.arguments, "locations": [],
            });
            self.push(kind::TOOL_START, start);
        }
    }
}

impl SessionStore {
    /// Import the sessions of the 0.2.0 control database at `database` that this store does not
    /// have yet, as sessions of the agent `owner` (who alone lists them). Each is stored whole or not
    /// at all, under its id; the database is only read.
    pub fn import_control_database(
        &self,
        database: &Path,
        owner: &str,
    ) -> Result<ImportReport, StoreError> {
        let mut report = ImportReport::default();
        if !database.is_file() {
            return Ok(report);
        }
        let source = open_source(database)?;
        let columns: HashSet<String> = source
            .prepare("SELECT name FROM pragma_table_info('session_messages')")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let typed = columns.contains("content_json");
        if !typed && !columns.contains("content") {
            return Ok(report);
        }
        let Some(of_0_2_0) = rows_of_0_2_0(&source, typed)? else {
            return Ok(report);
        };
        self.connection().execute_batch(IMPORTS)?;
        let without_id: i64 = source.query_row(
            &format!(
                "SELECT COUNT(*) FROM session_messages \
                 WHERE (typeof(session_id) <> 'text' OR session_id = '') AND {of_0_2_0}"
            ),
            [],
            |row| row.get(0),
        )?;
        if without_id > 0 {
            report
                .not_imported
                .push(format!("{without_id} messages that name no session"));
        }
        let sessions: Vec<(String, i64)> = source
            .prepare(&format!(
                "SELECT session_id, COUNT(*) FROM session_messages \
                 WHERE typeof(session_id) = 'text' AND session_id <> '' AND {of_0_2_0} \
                 GROUP BY session_id"
            ))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, count) in sessions {
            let rows = (typed, of_0_2_0.as_str());
            self.import_session(&source, (&id, count), rows, owner, &mut report)?;
        }
        Ok(report)
    }

    fn import_session(
        &self,
        source: &Connection,
        (id, count): (&str, i64),
        (typed, of_0_2_0): (bool, &str),
        owner: &str,
        report: &mut ImportReport,
    ) -> Result<(), StoreError> {
        let done = |conn: &Connection| -> rusqlite::Result<Option<(i64, Option<String>)>> {
            conn.query_row(
                "SELECT messages, left_out FROM ui_imports WHERE session_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        };
        let report_done = |report: &mut ImportReport, messages: i64, left_out: Option<String>| {
            if let Some(left_out) = left_out {
                report
                    .not_imported
                    .push(format!("session {id}: {left_out}"));
            }
            if count > messages {
                report.not_imported.push(format!(
                    "session {id}: {} messages added to the database after it was imported",
                    count - messages
                ));
            }
        };
        if let Some((messages, left_out)) = done(&self.connection())? {
            report_done(report, messages, left_out);
            return Ok(());
        }

        let rows = rows_of(source, id, typed, of_0_2_0)?;
        let created = rows.first().map_or(0, |row| row.time_ms);
        let updated = rows.last().map_or(0, |row| row.time_ms);
        let mut left_out = Vec::new();
        let mut log = Log {
            id,
            events: Vec::new(),
            turn: None,
            turns: 0,
            reply: String::new(),
            calls: 0,
            names: Default::default(),
            time_ms: created,
        };
        let mut history: Vec<ChatMessage> = Vec::new();
        let mut unanswered = HashSet::new();
        for (number, row) in rows.into_iter().enumerate() {
            let number = number + 1;
            if row.lost_calls {
                left_out.push(format!("the tool calls of message {number} cannot be read"));
            }
            let message = match row.message {
                Ok(message) => message,
                Err(why) => {
                    left_out.push(format!("message {number}: {why}"));
                    continue;
                }
            };
            log.time_ms = row.time_ms;
            log.message(&message);
            if message.role == "tool" {
                // a model takes a result only right after the call it answers
                let answers = message.tool_call_id.as_ref();
                if !answers.is_some_and(|call| unanswered.remove(call)) {
                    left_out.push(format!(
                        "message {number}, a tool result without its call, is shown but is not \
                         given to the model"
                    ));
                    continue;
                }
            } else {
                unanswered = message
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|call| call.id.clone())
                    .collect();
            }
            history.push(message);
        }
        log.end();
        if history.is_empty() && log.events.is_empty() {
            report.not_imported.push(format!(
                "session {id}: none of its messages can be read ({})",
                left_out.join("; ")
            ));
            return Ok(());
        }
        answer_open_calls(&mut history);

        let mut state = SessionState {
            agent_name: Some(owner.to_string()),
            ..SessionState::default()
        };
        let first_prompt = history.iter().find(|message| message.role == "user");
        if let Some(title) = first_prompt.and_then(|message| title_of(&parts_of(message))) {
            state.title = Some(title);
            state.title_source = Some(TitleSource::Auto);
        }
        state.history = history
            .iter()
            .map(|message| serde_json::to_value(message).map(Arc::new))
            .collect::<Result<_, _>>()?;
        let left_out = (!left_out.is_empty()).then(|| left_out.join("; "));

        let folders = self.folder_to_index(id, &state);
        let conn = self.connection();
        let tx = self.begin_write(&conn)?;
        // another process may have imported it meanwhile
        if done(&tx)?.is_some() {
            return Ok(());
        }
        let taken = tx
            .prepare("SELECT 1 FROM ui_sessions WHERE id=?1")?
            .exists([id])?;
        if taken {
            report.not_imported.push(format!(
                "session {id}: the session store has another session with this id"
            ));
            return Ok(());
        }
        self.insert_session(&tx, id, &state, created)?;
        tx.execute(
            "UPDATE ui_sessions SET updated_ms=?2 WHERE id=?1",
            params![id, updated],
        )?;
        self.index_row(&tx, id, &state, updated, &folders)?;
        for event in &log.events {
            put_event(&tx, event, &serde_json::to_string(&event.payload)?)?;
            if super::search::is_indexed(&event.kind) {
                self.index_event(&tx, event, &str::to_string)?;
            }
        }
        tx.execute(
            "INSERT INTO ui_imports(session_id, messages, left_out) VALUES (?1,?2,?3)",
            params![id, count, left_out],
        )?;
        tx.commit()?;
        report.imported.push(id.to_string());
        report_done(report, count, left_out);
        Ok(())
    }
}

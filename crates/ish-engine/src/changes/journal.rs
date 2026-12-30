//! The journal of one session: its checkpoints, its changes and its commands, in the tables of
//! the session store. The rows of a checkpoint are written with the events that say so
//! ([`write_rows`]); a change of a file and a command have no event and are written as they come.

use super::reasons::{Fault, Why};
use super::scan::{Entry, View};
use super::{paths, Source, State};
use crate::session::store::{CloseWaits, SessionStore};
use ish_data_plane::events::{ContentPart, RecordReason, RestoreScope};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Journal {
    store: Arc<SessionStore>,
    session: String,
    /// The session's folders as they are stored: a path is written as its folder and the rest.
    pub(crate) folders: Vec<Vec<u8>>,
    /// What is written is on the disk when the write returns.
    flushed: bool,
    /// The limit of the session it is the journal of, once that closes.
    pub(crate) waits: Option<Arc<CloseWaits>>,
}

/// One recorded change.
#[derive(Debug, Clone)]
pub(crate) struct Change {
    pub(crate) id: i64,
    pub(crate) checkpoint: i64,
    pub(crate) call_id: Option<String>,
    pub(crate) path: Vec<u8>,
    pub(crate) source: Source,
    pub(crate) before: State,
    /// `None` while the call runs, or when it was cut short.
    pub(crate) after: Option<State>,
    /// The folders the call made for the file.
    pub(crate) folders: Vec<Vec<u8>>,
    /// Why the maker is unclear.
    pub(crate) note: Option<String>,
    /// Of a restore: the unique part of the names of its temporary files.
    pub(crate) temp: Option<String>,
    pub(crate) started_ms: i64,
}

/// What `detail_json` of a change holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChangeDetail {
    source: Source,
    before: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<State>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    temp: Option<String>,
    /// The process that made it.
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_token: Option<String>,
}

/// Folders and files that are not watched, with the reason.
pub(crate) type Unwatched = Vec<(Vec<u8>, Why)>;

/// A command, or the background jobs it left.
#[derive(Debug, Clone)]
pub(crate) struct CommandRow {
    pub(crate) id: i64,
    pub(crate) checkpoint: i64,
    pub(crate) call_id: Option<String>,
    pub(crate) heads: String,
    pub(crate) rules: String,
    /// What was not watched when it began, or later when the files were last written down.
    pub(crate) unwatched: Unwatched,
    pub(crate) unknown: Option<Why>,
    pub(crate) started_ms: i64,
}

/// What `detail_json` of a command holds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CommandDetail {
    heads: String,
    rules: String,
    unwatched: Unwatched,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unknown: Option<Why>,
}

/// What `files_json` of a checkpoint holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct FilesMark {
    /// Why its files cannot go back at all, if so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unavailable: Option<RecordReason>,
    /// The folders the session's tools worked in, where that is not its working directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) workspaces: Vec<Vec<u8>>,
    /// The files that went back since the model was last told, as [`SessionState::restored_files`]
    /// holds them.
    ///
    /// [`SessionState::restored_files`]: crate::session::store::SessionState::restored_files
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) restored: Vec<String>,
    /// The start of the prompt.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) preview: String,
}

/// What `restore_json` of a restore's checkpoint holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RestoreMark {
    /// The checkpoint it goes back to.
    pub(crate) to: i64,
    pub(crate) scope: RestoreScope,
    pub(crate) include_command_changes: bool,
    /// The files it was to take back and has not decided. Empty once it ended.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) files: Vec<Vec<u8>>,
    /// The conversation is still to go back.
    #[serde(default)]
    pub(crate) conversation: bool,
    /// Of one that was cut short and then given up: the files it did not get to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) interrupted: Vec<Vec<u8>>,
}

impl RestoreMark {
    fn open(&self) -> bool {
        self.conversation || !self.files.is_empty()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CheckpointRow {
    pub(crate) seq: i64,
    pub(crate) turn_id: Option<String>,
    pub(crate) created_ms: i64,
    /// The sequence of its first event.
    pub(crate) before_sequence: u64,
    /// The conversation it stands behind: so many messages of an epoch.
    pub(crate) history: (i64, usize),
    /// What was hidden then.
    pub(crate) undone: Vec<(u64, u64)>,
    pub(crate) files: FilesMark,
    pub(crate) restore: Option<RestoreMark>,
}

impl CheckpointRow {
    pub(crate) fn unavailable(&self) -> Option<RecordReason> {
        self.files.unavailable
    }

    pub(crate) fn restore_of(&self) -> Option<i64> {
        self.restore.as_ref().map(|mark| mark.to)
    }

    fn restoring(&self) -> &[Vec<u8>] {
        self.restore.as_ref().map_or(&[], |mark| &mark.files)
    }
}

/// A restore that was cut short: some of it is not done.
#[derive(Debug, Clone)]
pub(crate) struct OpenRestore {
    /// Its own checkpoint.
    pub(crate) seq: i64,
    /// `files`: those it did not get to.
    pub(crate) mark: RestoreMark,
}

/// A checkpoint that is about to be written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewCheckpoint {
    pub(crate) seq: i64,
    pub(crate) turn_id: Option<String>,
    pub(crate) history: (i64, usize),
    pub(crate) undone: Vec<(u64, u64)>,
    pub(crate) prompt: Vec<ContentPart>,
    pub(crate) files: FilesMark,
    pub(crate) restore: Option<RestoreMark>,
    /// Where it stands, if not at the first of the events written with it.
    pub(crate) starts_at: Option<u64>,
}

impl NewCheckpoint {
    pub(crate) fn new(seq: i64, files: FilesMark, restore: Option<RestoreMark>) -> Self {
        Self {
            seq,
            turn_id: None,
            history: (0, 0),
            undone: Vec::new(),
            prompt: Vec::new(),
            files,
            restore,
            starts_at: None,
        }
    }
}

/// A write to a session's checkpoints that goes with its state and its events.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CheckpointWrite {
    Add(Box<NewCheckpoint>),
    /// The restore of checkpoint `seq` went on, or ended.
    Restore {
        seq: i64,
        mark: RestoreMark,
    },
    /// The files of the checkpoints up to `through` cannot go back any more.
    Cleared {
        through: i64,
    },
}

/// The id of the checkpoint with this number; none for what happened before the first.
pub(crate) fn checkpoint_id(seq: i64) -> String {
    if seq == 0 {
        String::new()
    } else {
        format!("cp-{seq}")
    }
}

/// The number in a `checkpoint_id` column.
const NUMBER: &str = "CAST(substr(checkpoint_id,4) AS INTEGER)";

pub(crate) fn now_ms() -> i64 {
    #[cfg(test)]
    let ahead = super::hooks::AHEAD_MS.get();
    #[cfg(not(test))]
    let ahead = 0;
    ahead + SessionStore::now_ms()
}

fn failed(error: rusqlite::Error) -> Fault {
    use rusqlite::ErrorCode;
    let word = match error.sqlite_error_code() {
        Some(ErrorCode::DiskFull) => RecordReason::DiskFull,
        Some(ErrorCode::ReadOnly) => RecordReason::ReadOnly,
        Some(ErrorCode::PermissionDenied | ErrorCode::CannotOpen) => RecordReason::Permission,
        _ => RecordReason::Interrupted,
    };
    Why::new(word, format!("the change journal: {error}")).into()
}

/// JSON that could not be made.
pub(crate) fn unwritable(error: &serde_json::Error) -> Why {
    let text = format!("the change journal: {error}");
    Why::new(RecordReason::Interrupted, text)
}

fn conversion(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

/// The JSON of a column.
fn parsed<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(column)?).map_err(conversion)
}

fn json(value: &impl Serialize) -> rusqlite::Result<String> {
    serde_json::to_string(value).map_err(conversion)
}

/// Writes what goes with a session's state and events, in their transaction. `first`: the
/// sequence of the first of these events, which is where a checkpoint stands.
pub(crate) fn write_rows(
    conn: &Connection,
    session: &str,
    writes: &[CheckpointWrite],
    first: u64,
) -> rusqlite::Result<()> {
    for write in writes {
        match write {
            CheckpointWrite::Add(new) => {
                let sequence = i64::try_from(new.starts_at.unwrap_or(first)).unwrap_or(i64::MAX);
                let source = if new.restore.is_some() {
                    "restore"
                } else {
                    "turn"
                };
                conn.execute(
                    "INSERT INTO ui_checkpoints(session_id, checkpoint_id, number, source, turn_id, created_ms, before_sequence, history_epoch, history_len, undone_json, prompt_json, files_json, restore_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                    params![
                        session,
                        checkpoint_id(new.seq),
                        new.seq,
                        source,
                        new.turn_id,
                        now_ms(),
                        sequence,
                        new.history.0,
                        new.history.1 as i64,
                        json(&new.undone)?,
                        json(&new.prompt)?,
                        json(&new.files)?,
                        new.restore.as_ref().map(json).transpose()?,
                    ],
                )?;
            }
            CheckpointWrite::Restore { seq, mark } => {
                conn.execute(
                    "UPDATE ui_checkpoints SET restore_json=?3 WHERE session_id=?1 AND checkpoint_id=?2",
                    params![session, checkpoint_id(*seq), json(mark)?],
                )?;
            }
            CheckpointWrite::Cleared { through } => {
                conn.execute(
                    "UPDATE ui_checkpoints SET files_json=json_set(files_json,'$.unavailable',?3) WHERE session_id=?1 AND number<=?2 AND json_extract(files_json,'$.unavailable') IS NULL",
                    params![session, through, RecordReason::Cleared.as_str()],
                )?;
            }
        }
    }
    Ok(())
}

/// The `history_epoch` of a checkpoint whose conversation its session does not have: that of a
/// copy which was not given it.
pub(crate) const NO_CONVERSATION: i64 = -1;

/// The first `messages` of a source's conversation `epoch`, which a copy holds as its `as_epoch`.
pub(crate) struct CopiedConversation {
    pub(crate) epoch: i64,
    pub(crate) messages: usize,
    pub(crate) as_epoch: i64,
}

/// Give session `to` (which has none yet) the checkpoints of session `from` up to number
/// `through`, without files: those belong to the first session. Every one keeps its number, so the
/// copy's numbering goes on where its log ends. For the transaction that forks a session.
///
/// `copied`, when the copy has only a part of `from`: `(before, conversations)`, the events it has
/// and the conversations it holds. A checkpoint that stands behind none of those is marked
/// [`NO_CONVERSATION`]. Without it, `from`'s conversation rows are to be copied with their epochs.
pub(crate) fn fork_rows(
    conn: &Connection,
    from: &str,
    to: &str,
    through: i64,
    copied: Option<(u64, &[CopiedConversation])>,
) -> rusqlite::Result<()> {
    let number = |number: u64| i64::try_from(number).unwrap_or(i64::MAX);
    let before = copied.map(|(before, _)| number(before));
    let epoch = copied.map_or_else(
        || "history_epoch".to_string(),
        |(_, held)| {
            let cases = held.iter().map(|held| {
                format!(
                    "WHEN history_epoch={} AND history_len<={} THEN {}",
                    held.epoch,
                    number(held.messages as u64),
                    held.as_epoch
                )
            });
            let cases: Vec<String> = cases.collect();
            format!("CASE {} ELSE {NO_CONVERSATION} END", cases.join(" "))
        },
    );
    conn.execute(
        &format!("INSERT INTO ui_checkpoints(session_id, checkpoint_id, number, source, turn_id, created_ms, before_sequence, history_epoch, history_len, undone_json, prompt_json, files_json, restore_json) SELECT ?2, checkpoint_id, number, source, turn_id, created_ms, before_sequence, {epoch}, history_len, undone_json, prompt_json, json_set(files_json,'$.unavailable',?4), CASE WHEN restore_json IS NULL THEN NULL ELSE json_remove(json_set(restore_json,'$.conversation',json('false')),'$.files','$.interrupted') END FROM ui_checkpoints WHERE session_id=?1 AND number<=?3 AND (?5 IS NULL OR before_sequence<?5)"),
        params![from, to, through, RecordReason::Forked.as_str(), before],
    )
    .map(|_| ())
}

/// Whether a session has a checkpoint, and so a record of what it changed.
pub(crate) fn has_record(store: &SessionStore, session: &str) -> bool {
    store
        .read(|conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM ui_checkpoints WHERE session_id=?1)",
                [session],
                |row| row.get(0),
            )
        })
        // to find out why it cannot be read is up to the one who reads it
        .unwrap_or(true)
}

/// The folders the tools of a session worked in when it made its last checkpoint.
pub(crate) fn workspaces(store: &Arc<SessionStore>, session: &str) -> Result<Vec<PathBuf>, Fault> {
    let last = Journal::open(store, session).last_checkpoint()?;
    let folders = last.map_or_else(Vec::new, |last| last.files.workspaces);
    Ok(folders
        .iter()
        .map(|folder| super::paths::from_stored(folder))
        .collect())
}

/// Who runs a command: this process, by pid and start time.
fn this_process() -> (u32, Option<String>) {
    let pid = std::process::id();
    let start = ish_caps::jobs::procid::start_time(pid).map(|start| start.to_string());
    (pid, start)
}

fn runs(pid: u32, start: Option<&str>) -> bool {
    let now = ish_caps::jobs::procid::start_time(pid).map(|start| start.to_string());
    now.is_some() && (start.is_none() || now.as_deref() == start)
}

/// What another session did to a path. A row nobody can read stands for a change that is not known.
pub(crate) struct Theirs {
    /// The change its file tools made (`None` while the call runs).
    pub(crate) before: State,
    pub(crate) after: Option<State>,
}

/// The sessions beside `?1` that may have done something since `?2`: those some process has open,
/// and those whose state was saved since.
const OTHERS: &str = "session_id<>?1 AND session_id IN (SELECT id FROM ui_sessions WHERE updated_ms>=?2 UNION SELECT session_id FROM ui_session_owners)";

const CHANGE: &str = "SELECT change_id, checkpoint_id, tool_call_id, folder, path, detail_json, started_ms FROM ui_file_changes";

fn number_of(id: &str) -> i64 {
    id.strip_prefix("cp-")
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// The whole path of a file that is stored in two parts.
fn joined(folder: &[u8], path: Vec<u8>) -> Vec<u8> {
    if folder.is_empty() {
        path
    } else {
        paths::below(folder, &path)
    }
}

fn change_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Change> {
    let detail: ChangeDetail = parsed(row, 5)?;
    Ok(Change {
        id: row.get(0)?,
        checkpoint: number_of(&row.get::<_, String>(1)?),
        call_id: row.get(2)?,
        path: joined(&row.get::<_, Vec<u8>>(3)?, row.get(4)?),
        source: detail.source,
        before: detail.before,
        after: detail.after,
        folders: detail.folders,
        note: detail.note,
        temp: detail.temp,
        started_ms: row.get(6)?,
    })
}

/// What the columns of a change say of one side: the hash of the bytes, and the mode.
fn columns(state: Option<&State>) -> (Option<&str>, Option<u32>) {
    match state {
        Some(State::File { id, mode, .. }) => {
            let hash = match id {
                super::ContentId::Sha(name) => Some(name.as_str()),
                _ => None,
            };
            (hash, Some(*mode))
        }
        _ => (None, None),
    }
}

fn attribution(source: Source) -> &'static str {
    match source {
        Source::FileTool => "tool",
        Source::Command => "command",
        Source::Restore => "restore",
        Source::BackgroundJob | Source::Overlap | Source::Interrupted | Source::OtherSession => {
            "mixed"
        }
    }
}

fn all<T>(
    conn: &Connection,
    sql: &str,
    values: impl rusqlite::Params,
    one: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let mut query = conn.prepare_cached(sql)?;
    let rows = query.query_map(values, one)?.collect();
    rows
}

/// The rows of a session written in one transaction: each takes the lock all sessions of the
/// store write under.
const AT_ONCE: usize = 500;

impl Journal {
    pub(crate) fn open(store: &Arc<SessionStore>, session: &str) -> Self {
        Self {
            store: store.clone(),
            session: session.to_string(),
            folders: Vec::new(),
            flushed: false,
            waits: None,
        }
    }

    /// Every write goes through here: `work` as a whole, or nothing of it. It may run again when
    /// another process writes.
    fn write<T>(&self, work: impl FnMut(&Connection) -> rusqlite::Result<T>) -> Result<T, Fault> {
        let written = match &self.waits {
            Some(waits) => {
                waits.limited(|hurry| self.store.write_unless(self.flushed, hurry, work))
            }
            None => self.store.write(self.flushed, work),
        };
        written.map_err(failed)
    }

    fn read<T>(&self, work: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, Fault> {
        self.store.read(work).map_err(failed)
    }

    /// Everything the journal writes is on the disk when the write returns, or not any more. What
    /// the store took before such a write is on the disk with it.
    pub(crate) fn flushed(&mut self, on: bool) {
        self.flushed = on;
    }

    /// A stored path as its folder and the rest; the whole path under no folder outside them.
    fn split<'a>(&'a self, path: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        paths::folder_of(path, &self.folders)
            .and_then(|folder| Some((folder.as_slice(), paths::relative(path, folder)?)))
            .unwrap_or((b"", path))
    }

    #[cfg(test)]
    pub(crate) fn place(&self) -> (Arc<SessionStore>, String) {
        (self.store.clone(), self.session.clone())
    }

    // ---- checkpoints ---------------------------------------------------------------------

    /// Writes checkpoint rows that no event goes with.
    pub(crate) fn write_checkpoints(&self, writes: &[CheckpointWrite]) -> Result<(), Fault> {
        if writes.is_empty() {
            return Ok(());
        }
        self.write(|conn| write_rows(conn, &self.session, writes, 0))
    }

    /// A restore to checkpoint `to` decided on `files`, and on the conversation: they are open in
    /// none any more.
    pub(crate) fn decided(
        &self,
        to: i64,
        files: &BTreeSet<Vec<u8>>,
    ) -> Result<Vec<CheckpointWrite>, Fault> {
        let mut writes = Vec::new();
        for row in self.open_rows()? {
            let Some(mut mark) = row.restore.filter(|mark| mark.to == to && mark.open()) else {
                continue;
            };
            mark.files.retain(|path| !files.contains(path));
            mark.conversation = false;
            writes.push(CheckpointWrite::Restore { seq: row.seq, mark });
        }
        Ok(writes)
    }

    /// The restores that were cut short and can be finished by the same restore.
    pub(crate) fn open_restores(&self) -> Result<Vec<OpenRestore>, Fault> {
        let mut open = Vec::new();
        for row in self.open_rows()? {
            let Some(mut mark) = row.restore.filter(RestoreMark::open) else {
                continue;
            };
            let done: HashSet<Vec<u8>> = self
                .changes(row.seq)?
                .into_iter()
                .filter(|change| {
                    change.checkpoint == row.seq
                        && change.source == Source::Restore
                        && change.after.is_some()
                })
                .map(|change| change.path)
                .collect();
            mark.files.retain(|path| !done.contains(path));
            if mark.open() {
                open.push(OpenRestore { seq: row.seq, mark });
            }
        }
        Ok(open)
    }

    /// The checkpoint of a restore to checkpoint `to` that got to every file and was cut short
    /// before that was written down, when it is the last one.
    pub(crate) fn restored_already(&self, to: i64) -> Result<Option<i64>, Fault> {
        let last = self.last_checkpoint()?;
        Ok(last
            .filter(|row| row.restore_of() == Some(to) && !row.restoring().is_empty())
            .map(|row| row.seq))
    }

    /// What gives up the restores that were cut short, but for the one of checkpoint `but`: their
    /// files stay as they are, and which ones is kept. Also one that got to every file and whose
    /// end was not written down does not go on.
    pub(crate) fn end_restores(
        &self,
        but: Option<i64>,
    ) -> Result<(Vec<OpenRestore>, Vec<CheckpointWrite>), Fault> {
        let mut open = self.open_restores()?;
        open.retain(|restore| Some(restore.seq) != but);
        let mut writes = Vec::new();
        for row in self.open_rows()? {
            let Some(mut mark) = row.restore.filter(RestoreMark::open) else {
                continue;
            };
            if Some(row.seq) == but {
                continue;
            }
            let given_up = open.iter().find(|restore| restore.seq == row.seq);
            mark.files.clear();
            mark.conversation = false;
            if let Some(restore) = given_up {
                mark.interrupted = restore.mark.files.clone();
            }
            writes.push(CheckpointWrite::Restore { seq: row.seq, mark });
        }
        Ok((open, writes))
    }

    pub(crate) fn checkpoints(&self) -> Result<Vec<CheckpointRow>, Fault> {
        self.checkpoints_where("ORDER BY number")
    }

    pub(crate) fn last_checkpoint(&self) -> Result<Option<CheckpointRow>, Fault> {
        Ok(self
            .checkpoints_where("ORDER BY number DESC LIMIT 1")?
            .pop())
    }

    /// Those of restores that did not end.
    fn open_rows(&self) -> Result<Vec<CheckpointRow>, Fault> {
        self.checkpoints_where("AND (json_extract(restore_json,'$.conversation') OR json_extract(restore_json,'$.files[0]') IS NOT NULL) ORDER BY number")
    }

    fn checkpoints_where(&self, which: &str) -> Result<Vec<CheckpointRow>, Fault> {
        #[cfg(test)]
        super::hooks::READ_ALL
            .set(super::hooks::READ_ALL.get() + usize::from(which == "ORDER BY number"));
        let sql = format!("SELECT number, turn_id, created_ms, before_sequence, history_epoch, history_len, undone_json, files_json, restore_json FROM ui_checkpoints WHERE session_id=?1 {which}");
        self.read(|conn| {
            all(conn, &sql, [&self.session], |row| {
                Ok(CheckpointRow {
                    seq: row.get(0)?,
                    turn_id: row.get(1)?,
                    created_ms: row.get(2)?,
                    before_sequence: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    history: (
                        row.get(4)?,
                        usize::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                    ),
                    undone: parsed(row, 6)?,
                    files: parsed(row, 7)?,
                    restore: row
                        .get::<_, Option<String>>(8)?
                        .map(|text| serde_json::from_str(&text).map_err(conversion))
                        .transpose()?,
                })
            })
        })
    }

    /// The prompt a checkpoint stands before.
    pub(crate) fn prompt(&self, seq: i64) -> Result<Vec<ContentPart>, Fault> {
        self.read(|conn| {
            conn.query_row(
                "SELECT prompt_json FROM ui_checkpoints WHERE session_id=?1 AND checkpoint_id=?2",
                params![self.session, checkpoint_id(seq)],
                |row| parsed(row, 0),
            )
        })
    }

    // ---- changes -------------------------------------------------------------------------

    pub(crate) fn add_change(&self, change: &Change) -> Result<i64, Fault> {
        self.write(|conn| self.insert_change(conn, change))
    }

    /// Several changes, all or none.
    pub(crate) fn add_changes(&self, changes: &[Change]) -> Result<(), Fault> {
        if changes.is_empty() {
            return Ok(());
        }
        self.write(|conn| {
            for change in changes {
                self.insert_change(conn, change)?;
            }
            Ok(())
        })
    }

    fn insert_change(&self, conn: &Connection, change: &Change) -> rusqlite::Result<i64> {
        let id: i64 = conn
            .prepare_cached(
                "SELECT COALESCE(MAX(change_id),0)+1 FROM ui_file_changes WHERE session_id=?1",
            )?
            .query_row([&self.session], |row| row.get(0))?;
        let (pid, start_token) = this_process();
        let (folder, path) = self.split(&change.path);
        let (before_hash, mode_before) = columns(Some(&change.before));
        let (after_hash, mode_after) = columns(change.after.as_ref());
        let detail = ChangeDetail {
            source: change.source,
            before: change.before.clone(),
            after: change.after.clone(),
            folders: change.folders.clone(),
            note: change.note.clone(),
            temp: change.temp.clone(),
            pid,
            start_token,
        };
        conn.prepare_cached("INSERT INTO ui_file_changes(session_id, change_id, folder, checkpoint_id, tool_call_id, path, before_hash, after_hash, mode_before, mode_after, attribution, detail_json, started_ms, ended_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)")?
            .execute(params![
                self.session,
                id,
                folder,
                checkpoint_id(change.checkpoint),
                change.call_id,
                path,
                before_hash,
                after_hash,
                mode_before,
                mode_after,
                attribution(change.source),
                json(&detail)?,
                change.started_ms,
                change.after.as_ref().map(|_| now_ms()),
            ])?;
        Ok(id)
    }

    pub(crate) fn end_change(
        &self,
        id: i64,
        source: Source,
        after: &State,
        note: Option<&str>,
    ) -> Result<(), Fault> {
        self.write(|conn| {
            let mut detail: ChangeDetail = conn.query_row(
                "SELECT detail_json FROM ui_file_changes WHERE session_id=?1 AND change_id=?2",
                params![self.session, id],
                |row| parsed(row, 0),
            )?;
            detail.source = source;
            detail.after = Some(after.clone());
            if let Some(note) = note {
                detail.note = Some(note.to_string());
            }
            let (after_hash, mode_after) = columns(Some(after));
            conn.execute(
                "UPDATE ui_file_changes SET after_hash=?3, mode_after=?4, attribution=?5, detail_json=?6, ended_ms=?7 WHERE session_id=?1 AND change_id=?2",
                params![self.session, id, after_hash, mode_after, attribution(source), json(&detail)?, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub(crate) fn drop_change(&self, id: i64) -> Result<(), Fault> {
        self.write(|conn| {
            conn.execute(
                "DELETE FROM ui_file_changes WHERE session_id=?1 AND change_id=?2",
                params![self.session, id],
            )
            .map(|_| ())
        })
    }

    fn changes_where(&self, what: &str, value: i64) -> Result<Vec<Change>, Fault> {
        let sql = format!("{CHANGE} WHERE session_id=?1 AND {what} ORDER BY change_id");
        self.read(|conn| all(conn, &sql, params![self.session, value], change_of))
    }

    /// The session's changes from checkpoint `since` on, oldest first.
    pub(crate) fn changes(&self, since: i64) -> Result<Vec<Change>, Fault> {
        self.changes_where(&format!("{NUMBER}>=?2"), since)
    }

    /// The changes that ended since `ms`, in the order in which they were made.
    pub(crate) fn ended_since(&self, ms: i64) -> Result<Vec<Change>, Fault> {
        self.changes_where("ended_ms>=?2", ms)
    }

    /// The changes whose end was not recorded.
    pub(crate) fn unfinished(&self) -> Result<Vec<Change>, Fault> {
        self.changes_where("ended_ms IS NULL AND ?2=0", 0)
    }

    /// The changes of restores whose end was not recorded, and the paths of those whose row is
    /// damaged.
    pub(crate) fn unfinished_restores(&self) -> Result<(Vec<Change>, Vec<Vec<u8>>), Fault> {
        let sql = format!("{CHANGE} WHERE session_id=?1 AND ended_ms IS NULL AND attribution='restore' ORDER BY change_id");
        let rows = self.read(|conn| {
            all(conn, &sql, [&self.session], |row| {
                Ok(change_of(row).map_err(|_| {
                    let folder: Vec<u8> = row.get(3).unwrap_or_default();
                    joined(&folder, row.get(4).unwrap_or_default())
                }))
            })
        })?;
        let (mut changes, mut damaged) = (Vec::new(), Vec::new());
        for row in rows {
            match row {
                Ok(change) => changes.push(change),
                Err(path) => damaged.push(path),
            }
        }
        Ok((changes, damaged))
    }

    // ---- other sessions ------------------------------------------------------------------

    /// What the file tools (or restores) of other sessions did since `ms`, by path, latest first.
    pub(crate) fn theirs(&self, ms: i64) -> Result<HashMap<Vec<u8>, Vec<Theirs>>, Fault> {
        let sql = format!(
            "SELECT folder, path, detail_json FROM ui_file_changes WHERE {OTHERS} AND attribution IN ('tool','restore') AND (ended_ms IS NULL OR ended_ms>=?2) ORDER BY started_ms DESC, change_id DESC"
        );
        let rows = self.read(|conn| {
            all(conn, &sql, params![self.session, ms], |row| {
                let path = joined(&row.get::<_, Vec<u8>>(0)?, row.get(1)?);
                Ok((path, parsed::<ChangeDetail>(row, 2).ok()))
            })
        })?;
        let mut found: HashMap<Vec<u8>, Vec<Theirs>> = HashMap::new();
        for (path, detail) in rows {
            let Some(detail) = detail else {
                let why = "what another session did to it cannot be read";
                found.entry(path).or_default().push(Theirs {
                    before: State::Unknown(Why::known(RecordReason::Interrupted, why)),
                    after: None,
                });
                continue;
            };
            // a call of a process that is gone changes nothing any more
            if detail.after.is_none() && !runs(detail.pid, detail.start_token.as_deref()) {
                continue;
            }
            found.entry(path).or_default().push(Theirs {
                before: detail.before,
                after: detail.after,
            });
        }
        Ok(found)
    }

    /// The folders in which another session ran a command, or had a background job, at some time
    /// since `ms`. One whose folders cannot be read may have run in any of this session's.
    pub(crate) fn their_commands(&self, ms: i64) -> Result<Vec<Vec<u8>>, Fault> {
        let sql = format!(
            "SELECT folders_json, pid, start_token, ended_ms>=?2 FROM ui_command_periods WHERE {OTHERS} AND (ended_ms IS NULL OR ended_ms>=?2 OR background=1)"
        );
        let rows = self.read(|conn| {
            all(conn, &sql, params![self.session, ms], |row| {
                Ok((
                    parsed::<Vec<Vec<u8>>>(row, 0).unwrap_or_else(|_| self.folders.clone()),
                    row.get::<_, Option<u32>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<bool>>(3)?,
                ))
            })
        })?;
        Ok(rows
            .into_iter()
            // a command of a process that is gone ended with it, whenever that was
            .filter(|(_, pid, start, just_ended)| {
                *just_ended == Some(true) || pid.is_some_and(|pid| runs(pid, start.as_deref()))
            })
            .flat_map(|(folders, ..)| folders)
            .collect())
    }

    // ---- commands ------------------------------------------------------------------------

    /// A command starts: its row, and the files as they were before it (only what `view` changed
    /// since `dirty` was last empty is written).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_command(
        &self,
        checkpoint: i64,
        call_id: Option<&str>,
        heads: &str,
        rules: &str,
        unwatched: &Unwatched,
        view: &View,
        dirty: Option<&HashSet<Vec<u8>>>,
        began_ms: i64,
        unknown: Option<&Why>,
        stop: &dyn Fn() -> bool,
    ) -> Result<(i64, bool), Fault> {
        // no command is open: without the row of this one they mean nothing
        let written = dirty.is_some() || self.write_all_files(view, stop)?;
        let detail = CommandDetail {
            heads: heads.to_string(),
            rules: rules.to_string(),
            unwatched: unwatched.clone(),
            unknown: unknown.cloned(),
        };
        // without all the files the command is compared with nothing
        let detail = match written {
            true => detail,
            false => CommandDetail {
                unknown: Some(Why::known(
                    RecordReason::Interrupted,
                    "writing down the files before the command was stopped",
                )),
                ..detail
            },
        };
        let (pid, start) = this_process();
        self.write(|conn| {
            if let Some(dirty) = dirty {
                self.write_changed_files(conn, view, dirty)?;
            }
            self.note_unwatched(conn, unwatched)?;
            let id: i64 = conn.query_row(
                "SELECT COALESCE(MAX(period_id),0)+1 FROM ui_command_periods WHERE session_id=?1",
                [&self.session],
                |row| row.get(0),
            )?;
            conn.execute(
                "INSERT INTO ui_command_periods(session_id, period_id, checkpoint_id, tool_call_id, folders_json, background, pid, start_token, detail_json, started_ms) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?8,?9)",
                params![
                    self.session,
                    id,
                    checkpoint_id(checkpoint),
                    call_id,
                    json(&self.folders)?,
                    pid,
                    start,
                    json(&detail)?,
                    began_ms
                ],
            )?;
            Ok((id, written))
        })
    }

    /// `unknown`: why what it changed is not known. `background`: it left jobs that run on.
    pub(crate) fn end_command(
        &self,
        id: i64,
        unknown: Option<&Why>,
        background: bool,
    ) -> Result<(), Fault> {
        self.write(|conn| {
            conn.execute(
                "UPDATE ui_command_periods SET ended_ms=?3, background=?4, detail_json=CASE WHEN ?5 IS NULL THEN json_remove(detail_json,'$.unknown') ELSE json_set(detail_json,'$.unknown',json(?5)) END WHERE session_id=?1 AND period_id=?2",
                params![self.session, id, now_ms(), background, unknown.map(json).transpose()?],
            )
            .map(|_| ())
        })
    }

    /// The session's background jobs have ended.
    pub(crate) fn end_background(&self) -> Result<(), Fault> {
        self.write(|conn| {
            conn.execute(
                "UPDATE ui_command_periods SET ended_ms=?2, background=0 WHERE session_id=?1 AND background=1",
                params![self.session, now_ms()],
            )
            .map(|_| ())
        })
    }

    /// The process ended while background jobs of the session ran: what they changed after their
    /// command is not known, for the reason `why`.
    pub(crate) fn lose_background(&self, why: &Why) -> Result<(), Fault> {
        self.write(|conn| {
            conn.execute(
                "UPDATE ui_command_periods SET background=0, detail_json=CASE WHEN json_extract(detail_json,'$.unknown') IS NULL THEN json_set(detail_json,'$.unknown',json(?2)) ELSE json_set(detail_json,'$.unknown.text',json_extract(detail_json,'$.unknown.text') || '; ' || ?3) END WHERE session_id=?1 AND background=1",
                params![self.session, json(why)?, &*why.text],
            )
            .map(|_| ())
        })
    }

    /// The session's commands from checkpoint `since` on; `open`: only those not ended.
    pub(crate) fn commands(&self, since: i64, open: bool) -> Result<Vec<CommandRow>, Fault> {
        let sql = format!(
            "SELECT period_id, checkpoint_id, tool_call_id, detail_json, started_ms FROM ui_command_periods WHERE session_id=?1 AND {NUMBER}>=?2 AND (?3=0 OR ended_ms IS NULL) ORDER BY period_id"
        );
        self.read(|conn| {
            all(conn, &sql, params![self.session, since, open], |row| {
                let detail: CommandDetail = parsed(row, 3)?;
                Ok(CommandRow {
                    id: row.get(0)?,
                    checkpoint: number_of(&row.get::<_, String>(1)?),
                    call_id: row.get(2)?,
                    heads: detail.heads,
                    rules: detail.rules,
                    unknown: detail.unknown,
                    unwatched: detail.unwatched,
                    started_ms: row.get(4)?,
                })
            })
        })
    }

    // ---- the files before a command ------------------------------------------------------

    pub(crate) fn files(&self) -> Result<View, Fault> {
        let rows = self.read(|conn| {
            all(
                conn,
                "SELECT folder, path, state_json FROM ui_file_states WHERE session_id=?1",
                [&self.session],
                |row| {
                    let path = joined(&row.get::<_, Vec<u8>>(0)?, row.get(1)?);
                    Ok((path, parsed::<Entry>(row, 2)?))
                },
            )
        })?;
        Ok(rows.into_iter().collect())
    }

    /// The files as they are now, while another command still runs.
    pub(crate) fn save_files(
        &self,
        view: &View,
        dirty: &HashSet<Vec<u8>>,
        unwatched: &Unwatched,
    ) -> Result<(), Fault> {
        self.write(|conn| {
            self.write_changed_files(conn, view, dirty)?;
            self.note_unwatched(conn, unwatched)
        })
    }

    /// No command runs any more: what the files were is not needed.
    pub(crate) fn forget_files(&self) -> Result<(), Fault> {
        loop {
            let gone = self.write(|conn| forget_some(conn, &self.session, ""))?;
            if gone < AT_ONCE {
                return Ok(());
            }
        }
    }

    /// What the files written down leave out, noted with every command that runs.
    fn note_unwatched(&self, conn: &Connection, unwatched: &Unwatched) -> rusqlite::Result<()> {
        conn.execute(
            "UPDATE ui_command_periods SET detail_json=json_set(detail_json,'$.unwatched',json(?2)) WHERE session_id=?1 AND ended_ms IS NULL",
            params![self.session, json(unwatched)?],
        )
        .map(|_| ())
    }

    fn write_file(&self, conn: &Connection, path: &[u8], entry: &Entry) -> rusqlite::Result<()> {
        let (folder, path) = self.split(path);
        conn.prepare_cached("INSERT OR REPLACE INTO ui_file_states VALUES (?1,?2,?3,?4)")?
            .execute(params![self.session, folder, path, json(entry)?])
            .map(|_| ())
    }

    /// Every file of `view` and no other. Not in one transaction: other sessions write between.
    /// `false`: it was told to `stop` before all were written.
    fn write_all_files(&self, view: &View, stop: &dyn Fn() -> bool) -> Result<bool, Fault> {
        self.forget_files()?;
        // in the order of the key, which SQLite appends without searching
        let mut paths: Vec<_> = view.keys().collect();
        paths.sort_unstable();
        for some in paths.chunks(AT_ONCE) {
            if stop() {
                return Ok(false);
            }
            self.write(|conn| {
                some.iter()
                    .try_for_each(|path| self.write_file(conn, path, &view[*path]))
            })?;
        }
        Ok(true)
    }

    fn write_changed_files(
        &self,
        conn: &Connection,
        view: &View,
        dirty: &HashSet<Vec<u8>>,
    ) -> rusqlite::Result<()> {
        for path in dirty {
            if let Some(entry) = view.get(path) {
                self.write_file(conn, path, entry)?;
                continue;
            }
            let (folder, rest) = self.split(path);
            conn.prepare_cached(
                "DELETE FROM ui_file_states WHERE session_id=?1 AND folder=?2 AND path=?3",
            )?
            .execute(params![self.session, folder, rest])?;
        }
        Ok(())
    }
}

/// Removes some of the files written down for `session`, if `when` holds; how many.
fn forget_some(conn: &Connection, session: &str, when: &str) -> rusqlite::Result<usize> {
    let sql = format!("DELETE FROM ui_file_states WHERE session_id=?1 AND (folder, path) IN (SELECT folder, path FROM ui_file_states WHERE session_id=?1 LIMIT {AT_ONCE}) {when}");
    conn.prepare_cached(&sql)?.execute([session])
}

/// The files written down before a command whose end was recorded tell nothing: those of sessions
/// whose process is gone (`runs` says which owner still runs) are removed. Where the command did
/// not end they stay: the next load tells from them what it changed.
pub(crate) fn forget_left_files(
    store: &SessionStore,
    runs: impl Fn(&crate::session::store::SessionOwner) -> bool,
) -> rusqlite::Result<()> {
    // from one session to the next by the key, not over every file
    let sessions: Vec<String> = store.read(|conn| {
        all(
            conn,
            "WITH RECURSIVE held(id) AS (SELECT MIN(session_id) FROM ui_file_states UNION ALL SELECT (SELECT MIN(session_id) FROM ui_file_states WHERE session_id > held.id) FROM held WHERE held.id IS NOT NULL) SELECT id FROM held WHERE id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM ui_command_periods WHERE session_id=held.id AND ended_ms IS NULL)",
            [],
            |row| row.get(0),
        )
    })?;
    for session in sessions {
        loop {
            // asked for in the transaction that removes: who loads the session claims it first
            let gone = store.write(false, |conn| {
                let mut owner = conn.prepare_cached(
                    "SELECT host, pid, start_token FROM ui_session_owners WHERE session_id=?1",
                )?;
                let owner = owner
                    .query_map([&session], |row| {
                        Ok(crate::session::store::SessionOwner {
                            host: row.get(0)?,
                            pid: row.get(1)?,
                            start_token: row.get(2)?,
                        })
                    })?
                    .next()
                    .transpose()?;
                if owner.is_some_and(|owner| runs(&owner)) {
                    return Ok(0);
                }
                forget_some(conn, &session, "AND NOT EXISTS (SELECT 1 FROM ui_command_periods WHERE session_id=?1 AND ended_ms IS NULL)")
            })?;
            if gone < AT_ONCE {
                break;
            }
        }
    }
    Ok(())
}

/// The folder of a session's copies.
pub(crate) fn session_folder(copies: &std::path::Path, session: &str) -> PathBuf {
    // a session's id may be anything its host chose; the folder's name never leads elsewhere
    let plain = !session.is_empty()
        && session.len() <= 64
        && session.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte)
        });
    let name = if plain {
        session.to_string()
    } else {
        format!("h.{}", super::objects::hash(session.as_bytes()))
    };
    copies.join(name)
}

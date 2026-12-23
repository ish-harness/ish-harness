//! The journal: checkpoints, changes and running commands of the sessions that share a folder, in
//! one SQLite file.

use super::scan::{Entry, View};
use super::{Source, State};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The journal's file in the store folder.
pub(crate) const FILE: &str = "changes.db";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS change_checkpoints(
    session TEXT NOT NULL,
    seq INTEGER NOT NULL,
    turn_id TEXT,
    title TEXT,
    restore_of INTEGER,
    created_ms INTEGER NOT NULL,
    history TEXT,
    restoring TEXT,
    unavailable TEXT,
    interrupted TEXT,
    PRIMARY KEY(session, seq)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS change_log(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session TEXT NOT NULL,
    checkpoint INTEGER NOT NULL,
    call_id TEXT,
    path BLOB NOT NULL,
    source TEXT NOT NULL,
    before TEXT NOT NULL,
    after TEXT,
    folders TEXT NOT NULL,
    note TEXT,
    temp TEXT,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    pid INTEGER NOT NULL,
    start_token TEXT
);
CREATE INDEX IF NOT EXISTS change_log_by_session ON change_log(session, id);
CREATE INDEX IF NOT EXISTS change_log_by_path ON change_log(path, id);
CREATE TABLE IF NOT EXISTS change_commands(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session TEXT NOT NULL,
    checkpoint INTEGER NOT NULL,
    call_id TEXT,
    folders TEXT NOT NULL,
    heads TEXT NOT NULL,
    rules TEXT NOT NULL,
    unwatched TEXT NOT NULL,
    unknown TEXT,
    pid INTEGER NOT NULL,
    start_token TEXT,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    background INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS change_commands_by_session ON change_commands(session, id);
CREATE TABLE IF NOT EXISTS change_files(
    session TEXT NOT NULL,
    path BLOB NOT NULL,
    entry TEXT NOT NULL,
    PRIMARY KEY(session, path)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS change_said(
    session TEXT NOT NULL PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS change_messages(
    session TEXT NOT NULL,
    hash TEXT NOT NULL,
    message TEXT NOT NULL,
    PRIMARY KEY(session, hash)
) WITHOUT ROWID;
";

pub(crate) struct Journal {
    conn: Connection,
    session: String,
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

/// Folders and files that are not watched, with the reason.
pub(crate) type Unwatched = Vec<(Vec<u8>, String)>;

/// A row of `commands`.
#[derive(Debug, Clone)]
pub(crate) struct CommandRow {
    pub(crate) id: i64,
    pub(crate) checkpoint: i64,
    pub(crate) call_id: Option<String>,
    pub(crate) heads: String,
    pub(crate) rules: String,
    /// What was not watched when it began, or later when the files were last written down.
    pub(crate) unwatched: Unwatched,
    pub(crate) unknown: Option<String>,
    pub(crate) started_ms: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct CheckpointRow {
    pub(crate) seq: i64,
    pub(crate) turn_id: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) restore_of: Option<i64>,
    pub(crate) created_ms: i64,
    pub(crate) has_history: bool,
    /// Of a restore: the files it was to take back and has not decided. Empty once it ended.
    pub(crate) restoring: Vec<Vec<u8>>,
    /// Why its files cannot go back at all, if so.
    pub(crate) unavailable: Option<super::Unavailable>,
    /// Of a restore that was cut short and then given up: the files it did not get to.
    pub(crate) interrupted: Vec<Vec<u8>>,
}

/// A restore that was cut short: some of its files are not decided.
#[derive(Debug, Clone)]
pub(crate) struct OpenRestore {
    /// Its own checkpoint, and the one it goes back to.
    pub(crate) seq: i64,
    pub(crate) to: i64,
    pub(crate) files: Vec<Vec<u8>>,
}

pub(crate) fn now_ms() -> i64 {
    #[cfg(test)]
    let ahead = super::hooks::AHEAD_MS.get();
    #[cfg(not(test))]
    let ahead = 0;
    ahead
        + std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_millis()).ok())
            .unwrap_or(0)
}

pub(crate) fn failed(error: impl std::fmt::Display) -> String {
    format!("the change journal: {error}")
}

/// The name of a source in the journal (the one its JSON form has).
fn source_name(source: Source) -> String {
    serde_json::to_value(source)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn conversion(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

/// The JSON of a column that may be empty.
fn optional<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<String>>(column)?
        .map(|text| serde_json::from_str(&text).map_err(conversion))
        .transpose()
}

fn change_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Change> {
    let state = |text: String| serde_json::from_str::<State>(&text).map_err(conversion);
    let source: String = row.get(4)?;
    Ok(Change {
        id: row.get(0)?,
        checkpoint: row.get(1)?,
        call_id: row.get(2)?,
        path: row.get(3)?,
        source: serde_json::from_value(serde_json::Value::String(source)).map_err(conversion)?,
        before: state(row.get(5)?)?,
        after: row.get::<_, Option<String>>(6)?.map(state).transpose()?,
        folders: serde_json::from_str(&row.get::<_, String>(7)?).map_err(conversion)?,
        note: row.get(8)?,
        temp: row.get(9)?,
        started_ms: row.get(10)?,
    })
}

const CHANGE: &str =
    "SELECT id, checkpoint, call_id, path, source, before, after, folders, note, temp, started_ms FROM change_log";

fn json(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(failed)
}

fn connect(root: &Path) -> Result<Connection, String> {
    ish_storage::private_fs::create_private_dir_all(root).map_err(failed)?;
    let path = root.join(FILE);
    ish_storage::private_fs::prepare_private_database(&path).map_err(failed)?;
    let conn = Connection::open(&path).map_err(failed)?;
    conn.busy_timeout(Duration::from_secs(5)).map_err(failed)?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    conn.execute_batch(SCHEMA).map_err(failed)?;
    Ok(conn)
}

/// Remove every row of `session`.
pub(crate) fn remove(root: &Path, session: &str) -> Result<(), String> {
    if !root.join(FILE).exists() {
        return Ok(());
    }
    let mut conn = connect(root)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failed)?;
    for table in [
        "change_checkpoints",
        "change_log",
        "change_commands",
        "change_files",
        "change_messages",
        "change_said",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE session=?1"), [session])
            .map_err(failed)?;
    }
    tx.commit().map_err(failed)
}

/// Whether it is the first time that something is said about `session`, which cannot be removed.
pub(crate) fn said_first(root: &Path, session: &str) -> Result<bool, String> {
    connect(root)?
        .execute("INSERT OR IGNORE INTO change_said VALUES (?1)", [session])
        .map(|rows| rows == 1)
        .map_err(failed)
}

/// The sessions that have rows.
pub(crate) fn sessions(root: &Path) -> Result<Vec<String>, String> {
    if !root.join(FILE).exists() {
        return Ok(Vec::new());
    }
    let conn = connect(root)?;
    let mut found = conn
        .prepare("SELECT session FROM change_checkpoints UNION SELECT session FROM change_log UNION SELECT session FROM change_commands UNION SELECT session FROM change_files")
        .map_err(failed)?;
    let rows = found
        .query_map([], |row| row.get(0))
        .map_err(failed)?
        .collect::<Result<_, _>>()
        .map_err(failed);
    rows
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

/// What another session did to a path.
pub(crate) struct Theirs {
    /// The change its file tools made (`None` while the call runs).
    pub(crate) before: State,
    pub(crate) after: Option<State>,
}

impl Journal {
    pub(crate) fn open(root: &Path, session: &str) -> Result<Self, String> {
        Ok(Self {
            conn: connect(root)?,
            session: session.to_string(),
        })
    }

    /// Every write goes through here: `work` as a whole, or nothing of it.
    fn write<T>(&self, work: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(failed)?;
        let done = work(&tx)?;
        tx.commit().map_err(failed)?;
        Ok(done)
    }

    // ---- checkpoints ---------------------------------------------------------------------

    /// A new checkpoint; its number. `restore`: the checkpoint a restore goes back to and the
    /// files it is to take back. `history`: the conversation before the prompt.
    pub(crate) fn add_checkpoint(
        &self,
        turn_id: Option<&str>,
        title: Option<&str>,
        restore: Option<(i64, &[Vec<u8>])>,
        history: Option<&[serde_json::Value]>,
    ) -> Result<i64, String> {
        self.write(|conn| {
            let mut names = history.map(|_| Vec::new());
            for message in history.into_iter().flatten() {
                let text = json(message)?;
                let name = super::objects::hash(text.as_bytes());
                conn.prepare_cached("INSERT OR IGNORE INTO change_messages VALUES (?1,?2,?3)")
                    .and_then(|mut add| add.execute(params![self.session, name, text]))
                    .map_err(failed)?;
                names.get_or_insert_default().push(name);
            }
            let seq: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(seq),0)+1 FROM change_checkpoints WHERE session=?1",
                    [&self.session],
                    |row| row.get(0),
                )
                .map_err(failed)?;
            conn.execute(
                "INSERT INTO change_checkpoints(session,seq,turn_id,title,restore_of,created_ms,history,restoring) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    self.session,
                    seq,
                    turn_id,
                    title,
                    restore.map(|(to, _)| to),
                    now_ms(),
                    names.map(|names| json(&names)).transpose()?,
                    restore.map(|(_, files)| json(&files)).transpose()?
                ],
            )
            .map_err(failed)?;
            Ok(seq)
        })
    }

    /// A restore to checkpoint `to` decided on `files`: they are open in none any more.
    pub(crate) fn decided(&self, to: i64, files: &BTreeSet<Vec<u8>>) -> Result<(), String> {
        for row in self.checkpoints()? {
            if row.restore_of != Some(to) || row.restoring.is_empty() {
                continue;
            }
            let mut left = row.restoring;
            left.retain(|path| !files.contains(path));
            let left = (!left.is_empty()).then(|| json(&left)).transpose()?;
            self.write(|conn| {
                conn.execute(
                    "UPDATE change_checkpoints SET restoring=?3 WHERE session=?1 AND seq=?2",
                    params![self.session, row.seq, left],
                )
                .map(|_| ())
                .map_err(failed)
            })?;
        }
        Ok(())
    }

    /// The restores that were cut short and can be finished by the same restore.
    pub(crate) fn open_restores(&self) -> Result<Vec<OpenRestore>, String> {
        let mut open = Vec::new();
        for row in self.checkpoints()? {
            let (Some(to), false) = (row.restore_of, row.restoring.is_empty()) else {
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
            let mut files = row.restoring;
            files.retain(|path| !done.contains(path));
            if !files.is_empty() {
                open.push(OpenRestore {
                    seq: row.seq,
                    to,
                    files,
                });
            }
        }
        Ok(open)
    }

    /// The checkpoint of a restore to checkpoint `to` that got to every file and was cut short
    /// before that was written down, when it is the last one.
    pub(crate) fn restored_already(&self, to: i64) -> Result<Option<i64>, String> {
        let last = self.checkpoints()?.pop();
        Ok(last
            .filter(|row| row.restore_of == Some(to) && !row.restoring.is_empty())
            .map(|row| row.seq))
    }

    /// Gives up the restores that were cut short, but for the one of checkpoint `but`: their
    /// files stay as they are, and which ones is kept.
    pub(crate) fn end_restores(&self, but: Option<i64>) -> Result<Vec<OpenRestore>, String> {
        let mut open = self.open_restores()?;
        open.retain(|restore| Some(restore.seq) != but);
        if !open.is_empty() {
            self.write(|conn| {
                for restore in &open {
                    conn.execute(
                        "UPDATE change_checkpoints SET restoring=NULL, interrupted=?3 WHERE session=?1 AND seq=?2",
                        params![self.session, restore.seq, json(&restore.files)?],
                    )
                    .map_err(failed)?;
                }
                Ok(())
            })?;
        }
        Ok(open)
    }

    /// The files change from now on: no restore goes on, also none that got to every file and
    /// whose end was not written down.
    pub(crate) fn restores_ended(&self) -> Result<(), String> {
        self.end_restores(None)?;
        self.write(|conn| {
            conn.execute(
                "UPDATE change_checkpoints SET restoring=NULL WHERE session=?1 AND restoring IS NOT NULL",
                [&self.session],
            )
            .map(|_| ())
            .map_err(failed)
        })
    }

    /// The restore of checkpoint `seq` goes on, and has these files left.
    pub(crate) fn go_on(&self, seq: i64, files: &[Vec<u8>]) -> Result<(), String> {
        self.write(|conn| {
            conn.execute(
                "UPDATE change_checkpoints SET restoring=?3 WHERE session=?1 AND seq=?2",
                params![self.session, seq, json(&files)?],
            )
            .map(|_| ())
            .map_err(failed)
        })
    }

    /// The files of the checkpoints up to `through` cannot go back any more; how many could.
    pub(crate) fn clear_checkpoints(&self, through: i64) -> Result<usize, String> {
        self.write(|conn| {
            conn.execute(
                "UPDATE change_checkpoints SET unavailable=?3 WHERE session=?1 AND seq<=?2 AND unavailable IS NULL",
                params![self.session, through, json(&super::Unavailable::Cleared)?],
            )
            .map_err(failed)
        })
    }

    /// Gives this session, which has no checkpoint yet, those of session `from` up to `through`,
    /// with their conversations and without files.
    pub(crate) fn take_over(&self, from: &str, through: Option<i64>) -> Result<(), String> {
        if !self.checkpoints()?.is_empty() {
            return Err("the session has checkpoints of its own".into());
        }
        self.write(|conn| {
            conn.execute(
                "INSERT INTO change_checkpoints(session,seq,turn_id,title,restore_of,created_ms,history,unavailable) SELECT ?1,seq,turn_id,title,restore_of,created_ms,history,?4 FROM change_checkpoints WHERE session=?2 AND (?3 IS NULL OR seq<=?3)",
                params![self.session, from, through, json(&super::Unavailable::Forked)?],
            )
            .and_then(|_| {
                conn.execute(
                    "INSERT INTO change_messages SELECT ?1,hash,message FROM change_messages WHERE session=?2",
                    [self.session.as_str(), from],
                )
            })
            .map(|_| ())
            .map_err(failed)
        })
    }

    pub(crate) fn remove_checkpoint(&self, seq: i64) -> Result<(), String> {
        self.write(|conn| {
            conn.execute(
                "DELETE FROM change_checkpoints WHERE session=?1 AND seq=?2",
                params![self.session, seq],
            )
            .map(|_| ())
            .map_err(failed)
        })
    }

    pub(crate) fn checkpoints(&self) -> Result<Vec<CheckpointRow>, String> {
        let mut query = self
            .conn
            .prepare_cached("SELECT seq, turn_id, title, restore_of, created_ms, history IS NOT NULL, restoring, unavailable, interrupted FROM change_checkpoints WHERE session=?1 ORDER BY seq")
            .map_err(failed)?;
        let rows = query
            .query_map([&self.session], |row| {
                Ok(CheckpointRow {
                    seq: row.get(0)?,
                    turn_id: row.get(1)?,
                    title: row.get(2)?,
                    restore_of: row.get(3)?,
                    created_ms: row.get(4)?,
                    has_history: row.get(5)?,
                    restoring: optional(row, 6)?.unwrap_or_default(),
                    unavailable: optional(row, 7)?,
                    interrupted: optional(row, 8)?.unwrap_or_default(),
                })
            })
            .map_err(failed)?
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    pub(crate) fn history(&self, seq: i64) -> Result<Option<Vec<serde_json::Value>>, String> {
        let names: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT history FROM change_checkpoints WHERE session=?1 AND seq=?2",
                params![self.session, seq],
                |row| row.get(0),
            )
            .optional()
            .map_err(failed)?;
        let Some(names) = names.flatten() else {
            return Ok(None);
        };
        let names: Vec<String> = serde_json::from_str(&names).map_err(failed)?;
        let mut one = self
            .conn
            .prepare_cached("SELECT message FROM change_messages WHERE session=?1 AND hash=?2")
            .map_err(failed)?;
        names
            .iter()
            .map(|name| {
                let text: String = one
                    .query_row(params![self.session, name], |row| row.get(0))
                    .map_err(failed)?;
                serde_json::from_str(&text).map_err(failed)
            })
            .collect::<Result<Vec<_>, String>>()
            .map(Some)
    }

    // ---- changes -------------------------------------------------------------------------

    pub(crate) fn add_change(&self, change: &Change) -> Result<i64, String> {
        self.write(|conn| insert_change(conn, &self.session, change))
    }

    /// Several changes, all or none.
    pub(crate) fn add_changes(&self, changes: &[Change]) -> Result<(), String> {
        if changes.is_empty() {
            return Ok(());
        }
        self.write(|conn| {
            for change in changes {
                insert_change(conn, &self.session, change)?;
            }
            Ok(())
        })
    }

    pub(crate) fn end_change(
        &self,
        id: i64,
        source: Source,
        after: &State,
        note: Option<&str>,
    ) -> Result<(), String> {
        self.write(|conn| {
            conn.execute(
                "UPDATE change_log SET after=?2, source=?3, note=COALESCE(?4,note), ended_ms=?5 WHERE id=?1",
                params![id, json(after)?, source_name(source), note, now_ms()],
            )
            .map(|_| ())
            .map_err(failed)
        })
    }

    pub(crate) fn drop_change(&self, id: i64) -> Result<(), String> {
        self.write(|conn| {
            conn.execute("DELETE FROM change_log WHERE id=?1", [id])
                .map(|_| ())
                .map_err(failed)
        })
    }

    /// The session's changes from checkpoint `since` on, oldest first.
    pub(crate) fn changes(&self, since: i64) -> Result<Vec<Change>, String> {
        let mut query = self
            .conn
            .prepare_cached(&format!(
                "{CHANGE} WHERE session=?1 AND checkpoint>=?2 ORDER BY id"
            ))
            .map_err(failed)?;
        let rows = query
            .query_map(params![self.session, since], change_of)
            .map_err(failed)?
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    /// The changes that ended since `ms`, in the order in which they were made.
    pub(crate) fn ended_since(&self, ms: i64) -> Result<Vec<Change>, String> {
        let mut query = self
            .conn
            .prepare_cached(&format!(
                "{CHANGE} WHERE session=?1 AND ended_ms>=?2 ORDER BY id"
            ))
            .map_err(failed)?;
        let rows = query
            .query_map(params![self.session, ms], change_of)
            .map_err(failed)?
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    /// The changes whose end was not recorded.
    pub(crate) fn unfinished(&self) -> Result<Vec<Change>, String> {
        let mut query = self
            .conn
            .prepare_cached(&format!(
                "{CHANGE} WHERE session=?1 AND after IS NULL ORDER BY id"
            ))
            .map_err(failed)?;
        let rows = query
            .query_map([&self.session], change_of)
            .map_err(failed)?
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    /// Everything the journal writes is on the disk when the write returns, or not any more.
    pub(crate) fn flushed(&self, on: bool) {
        let _ = self
            .conn
            .pragma_update(None, "synchronous", if on { "FULL" } else { "NORMAL" });
    }

    // ---- other sessions ------------------------------------------------------------------

    /// What the file tools (or a restore) of another session did to `path` since `ms`, latest
    /// first.
    pub(crate) fn theirs(&self, path: &[u8], ms: i64) -> Result<Vec<Theirs>, String> {
        let mut query = self
            .conn
            .prepare_cached(
                "SELECT before, after, pid, start_token FROM change_log WHERE path=?1 AND session<>?2 AND source IN ('file_tool','restore') AND (ended_ms IS NULL OR ended_ms>=?3) ORDER BY id DESC",
            )
            .map_err(failed)?;
        let rows = query
            .query_map(params![path, self.session, ms], |row| {
                let before: String = row.get(0)?;
                let after: Option<String> = row.get(1)?;
                // a call of a process that is gone changes nothing any more
                if after.is_none() {
                    let start: Option<String> = row.get(3)?;
                    if !runs(row.get(2)?, start.as_deref()) {
                        return Ok(None);
                    }
                }
                Ok(Some(Theirs {
                    before: serde_json::from_str(&before).map_err(conversion)?,
                    after: after
                        .map(|after| serde_json::from_str(&after).map_err(conversion))
                        .transpose()?,
                }))
            })
            .map_err(failed)?
            .filter_map(Result::transpose)
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    /// The folders in which another session ran a command, or had a background job, at some time
    /// since `ms`.
    pub(crate) fn their_commands(&self, ms: i64) -> Result<Vec<Vec<u8>>, String> {
        let mut query = self
            .conn
            .prepare_cached("SELECT folders, pid, start_token, ended_ms>=?2 FROM change_commands WHERE session<>?1 AND (ended_ms IS NULL OR ended_ms>=?2 OR background=1)")
            .map_err(failed)?;
        let rows = query
            .query_map(params![self.session, ms], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<bool>>(3)?,
                ))
            })
            .map_err(failed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?;
        let mut folders = Vec::new();
        for (text, pid, start, just_ended) in rows {
            // a command of a process that is gone ended with it, whenever that was
            if just_ended == Some(true) || runs(pid, start.as_deref()) {
                folders.extend(serde_json::from_str::<Vec<Vec<u8>>>(&text).map_err(failed)?);
            }
        }
        Ok(folders)
    }

    // ---- commands ------------------------------------------------------------------------

    /// A command starts: its row, and the files as they were before it (only what `view` changed
    /// since `dirty` was last empty is written).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_command(
        &self,
        checkpoint: i64,
        call_id: Option<&str>,
        folders: &[Vec<u8>],
        heads: &str,
        rules: &str,
        unwatched: &Unwatched,
        view: &View,
        dirty: Option<&HashSet<Vec<u8>>>,
        began_ms: i64,
    ) -> Result<i64, String> {
        self.write(|conn| {
        write_files(conn, &self.session, view, dirty)?;
        let unwatched = json(unwatched)?;
        note_unwatched(conn, &self.session, &unwatched)?;
        let (pid, start) = this_process();
        conn.execute(
            "INSERT INTO change_commands(session,checkpoint,call_id,folders,heads,rules,unwatched,pid,start_token,started_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![self.session, checkpoint, call_id, json(&folders)?, heads, rules, unwatched, pid, start, began_ms],
        )
        .map_err(failed)?;
        let id = conn.last_insert_rowid();
                Ok(id)
        })
    }

    /// `unknown`: why what it changed is not known. `background`: it left jobs that run on.
    pub(crate) fn end_command(
        &self,
        id: i64,
        unknown: Option<&str>,
        background: bool,
    ) -> Result<(), String> {
        self.write(|conn| {
            conn.execute(
                "UPDATE change_commands SET ended_ms=?2, unknown=?3, background=?4 WHERE id=?1",
                params![id, now_ms(), unknown, background],
            )
            .map(|_| ())
            .map_err(failed)
        })
    }

    /// The session's background jobs have ended.
    pub(crate) fn end_background(&self) -> Result<(), String> {
        self.write(|conn| {
            conn.execute(
                "UPDATE change_commands SET ended_ms=?2, background=0 WHERE session=?1 AND background=1",
                params![self.session, now_ms()],
            )
            .map(|_| ())
            .map_err(failed)
        })
    }

    /// The process ended while background jobs of the session ran: what they changed after their
    /// command is not known, for the reason `why`.
    pub(crate) fn lose_background(&self, why: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE change_commands SET background=0, unknown=CASE WHEN unknown IS NULL THEN ?2 \
                 ELSE unknown || '; ' || ?2 END WHERE session=?1 AND background=1",
                params![self.session, why],
            )
            .map(|_| ())
            .map_err(failed)
    }

    /// The session's commands from checkpoint `since` on; `open`: only those not ended.
    pub(crate) fn commands(&self, since: i64, open: bool) -> Result<Vec<CommandRow>, String> {
        let mut query = self
            .conn
            .prepare_cached("SELECT id, checkpoint, call_id, heads, rules, unknown, started_ms, unwatched FROM change_commands WHERE session=?1 AND checkpoint>=?2 AND (?3=0 OR ended_ms IS NULL) ORDER BY id")
            .map_err(failed)?;
        let rows = query
            .query_map(params![self.session, since, open], |row| {
                Ok(CommandRow {
                    id: row.get(0)?,
                    checkpoint: row.get(1)?,
                    call_id: row.get(2)?,
                    heads: row.get(3)?,
                    rules: row.get(4)?,
                    unknown: row.get(5)?,
                    started_ms: row.get(6)?,
                    unwatched: serde_json::from_str(&row.get::<_, String>(7)?)
                        .map_err(conversion)?,
                })
            })
            .map_err(failed)?
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    // ---- the files before a command ------------------------------------------------------

    pub(crate) fn files(&self) -> Result<View, String> {
        let mut query = self
            .conn
            .prepare("SELECT path, entry FROM change_files WHERE session=?1")
            .map_err(failed)?;
        let rows = query
            .query_map([&self.session], |row| {
                let entry: String = row.get(1)?;
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    serde_json::from_str::<Entry>(&entry).map_err(conversion)?,
                ))
            })
            .map_err(failed)?
            .collect::<Result<_, _>>()
            .map_err(failed);
        rows
    }

    /// The files as they are now, while another command still runs.
    pub(crate) fn save_files(
        &self,
        view: &View,
        dirty: &HashSet<Vec<u8>>,
        unwatched: &Unwatched,
    ) -> Result<(), String> {
        self.write(|conn| {
            write_files(conn, &self.session, view, Some(dirty))?;
            note_unwatched(conn, &self.session, &json(unwatched)?)
        })
    }

    /// No command runs any more: what the files were is not needed.
    pub(crate) fn forget_files(&self) -> Result<(), String> {
        self.write(|conn| {
            conn.execute("DELETE FROM change_files WHERE session=?1", [&self.session])
                .map(|_| ())
                .map_err(failed)
        })
    }
}

fn insert_change(conn: &Connection, session: &str, change: &Change) -> Result<i64, String> {
    let ended = change.after.as_ref().map(|_| now_ms());
    let (pid, start) = this_process();
    conn
            .prepare_cached("INSERT INTO change_log(session,checkpoint,call_id,path,source,before,after,folders,note,temp,started_ms,ended_ms,pid,start_token) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)")
            .and_then(|mut add| {
                add.execute(params![
                    session,
                    change.checkpoint,
                    change.call_id,
                    change.path,
                    source_name(change.source),
                    serde_json::to_string(&change.before).map_err(conversion)?,
                    change
                        .after
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(conversion)?,
                    serde_json::to_string(&change.folders).map_err(conversion)?,
                    change.note,
                    change.temp,
                    change.started_ms,
                    ended,
                    pid,
                    start
                ])
            })
            .map_err(failed)?;
    Ok(conn.last_insert_rowid())
}

/// What the files written down leave out, noted with every command that runs.
fn note_unwatched(conn: &Connection, session: &str, unwatched: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE change_commands SET unwatched=?2 WHERE session=?1 AND ended_ms IS NULL",
        [session, unwatched],
    )
    .map(|_| ())
    .map_err(failed)
}

fn write_files(
    conn: &Connection,
    session: &str,
    view: &View,
    dirty: Option<&HashSet<Vec<u8>>>,
) -> Result<(), String> {
    let mut put = conn
        .prepare_cached("INSERT OR REPLACE INTO change_files VALUES (?1,?2,?3)")
        .map_err(failed)?;
    let mut write = |path: &[u8], entry: &Entry| -> Result<(), String> {
        put.execute(params![session, path, json(entry)?])
            .map(|_| ())
            .map_err(failed)
    };
    let Some(dirty) = dirty else {
        conn.execute("DELETE FROM change_files WHERE session=?1", [session])
            .map_err(failed)?;
        // in the order of the key, which SQLite appends without searching
        let mut paths: Vec<_> = view.keys().collect();
        paths.sort_unstable();
        for path in paths {
            write(path, &view[path])?;
        }
        return Ok(());
    };
    for path in dirty {
        match view.get(path) {
            Some(entry) => write(path, entry)?,
            None => {
                conn.prepare_cached("DELETE FROM change_files WHERE session=?1 AND path=?2")
                    .and_then(|mut remove| remove.execute(params![session, path]))
                    .map_err(failed)?;
            }
        }
    }
    Ok(())
}

/// The folder of a session's copies.
pub(crate) fn session_folder(root: &Path, session: &str) -> PathBuf {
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
    root.join("copies").join(name)
}

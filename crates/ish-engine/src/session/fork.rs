//! Copies of a session: all of it, or its conversation up to a checkpoint.
//!
//! What a copy takes from its source:
//!
//! - the settings as they are now: mode, config options, permission rules, MCP servers, folders,
//!   start options and who chose them. They belong to the work, not to a point in it;
//! - the log before that point, with the same sequence numbers and times and event ids of its own.
//!   Then comes `session_forked`, the first event of the copy itself;
//! - the model's conversation as it was then, with the compaction archives it names;
//! - the title, with ` (fork)` behind it;
//! - its checkpoints before that point, for the conversation only: the files they kept stay with the
//!   source.
//!
//! Messages that wait and what the source has cost stay with it. So do the `queue_changed` events
//! that tell of a message still waiting at the point of the copy, and of a hold that is in force
//! there (their sequences are then missing).
//!
//! A background job that ended in the copied log goes along as ended, with its log, so that its
//! output can still be read. Any other job is the source's process and stays out: its start is left
//! out of the copied log (its sequence is then missing), so that no client shows a job the copy does
//! not have.
//!
//! The files of the session, outputs of commands and MCP results, go along in folders of the copy's
//! own ([`ForkedOutputs`]), and every path in the copy names those. Which files is decided by the
//! names in what is copied, the conversation, its archives, the log and the ended jobs: a file that
//! only a turn left out of the copy wrote is named by none of them and is not taken along. They are
//! brought before the rows that name them are written: all of them are named by what the source held
//! when the copying began. Folders whose copy a dying process did not
//! store are removed when a host next opens the store.
//!
//! **A long log.** The copy ends where the source did when the copying began, and is written in
//! pieces, one short transaction each, so that other sessions go on writing the store meanwhile. The
//! session's row is written last: until then there is no such session. The copy is marked open while
//! it is made, so that no process takes its rows for the leftovers of a delete; those of a process
//! that died are removed as such.
//!
//! A turn that runs is not part of any copy: a whole copy ends before its prompt too.
//!
//! The conversation before a point is read from its rows: those of a rewritten one stay
//! ([`SessionStore::history_head`]).

use super::open_mark::OpenMark;
use super::store::{
    sql_integer, ForkedFrom, SessionOwner, SessionState, SessionStore, StoreError, StoredHistory,
};
use crate::context_archive::CONTEXT_ARCHIVE_KEY_PREFIX;
use crate::types::ChatMessage;
use ish_caps::output_fork::{ForkedOutputs, Named};
use ish_data_plane::redact::Redactor;
use tokio_util::sync::CancellationToken;

use ish_data_plane::events::{
    kind, limits, payload, CoreEvent, QueueChange, QueueChanged, SessionForked, TitleSource,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Events copied at a time by [`SessionStore::fork`].
pub(super) const FORK_PAGE: usize = 512;

/// The bytes of events that one transaction of a copy writes, but for a single longer event.
const FORK_PIECE_BYTES: usize = 1 << 20;

/// What a copy's title has behind the source's.
const FORK_SUFFIX: &str = " (fork)";

/// How much of a session a copy takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForkPoint<'a> {
    /// All of it, but for a turn that has not ended.
    Whole,
    /// The conversation as it was at this checkpoint, before the prompt it was made for.
    Checkpoint(&'a str),
}

/// What [`SessionStore::fork`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Copied {
    /// The copy is stored.
    Made,
    NoSession,
    NoCheckpoint,
    /// The checkpoint's conversation is one the source was not given.
    NoConversation,
}

/// Where the conversation stood before the prompt of a turn: the first `messages` of `epoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptMark {
    pub turn_id: String,
    pub epoch: i64,
    pub messages: usize,
    /// What was hidden then: an `/undo` hides more before its own turn ends.
    #[serde(default)]
    pub undone: Vec<(u64, u64)>,
}

/// The title of a copy of the session `title` names.
fn fork_title(title: &str) -> String {
    let room = limits::TITLE_CHARS - FORK_SUFFIX.chars().count();
    format!("{}{FORK_SUFFIX}", super::title::shortened(title, room))
}

impl SessionState {
    /// Keep the archives the conversation names, and those their texts name in turn.
    fn keep_named_archives(&mut self, earlier: &[StoredHistory]) {
        let mut named: Vec<String> = Vec::new();
        let conversations = earlier.iter().map(|(_, held)| held).chain([&self.history]);
        let mut texts: Vec<Arc<str>> = conversations
            .map(|held| json!(held).to_string().into())
            .collect();
        while let Some(text) = texts.pop() {
            for (key, archive) in &self.context_archives {
                if !named.contains(key) && text.contains(key.as_str()) {
                    named.push(key.clone());
                    texts.push(archive.clone());
                }
            }
        }
        self.context_archives.retain(|key, _| named.contains(key));
    }

    /// The copy goes on from `history`, an earlier state of the conversation.
    fn cut_to(&mut self, history: Vec<Arc<Value>>) {
        self.history = history;
        self.keep_named_archives(&[]);
        // what the source was told of its last reply, and the plan it presented last, are not of it
        self.context.used = None;
        self.plan = None;
    }

    /// Let the history and its archives name the copy's folders. An archive goes by the hash of
    /// what it holds, so one that changes gets a new key.
    fn rename(&mut self, outputs: &ForkedOutputs) -> Result<Renames, StoreError> {
        let mut archives = BTreeMap::new();
        for key in self.context_archives.keys() {
            rename_archive(key, &self.context_archives, outputs, &mut archives);
        }
        let mut keys = Vec::new();
        self.context_archives = archives
            .into_iter()
            .map(|(old, (new, text))| {
                if old != new {
                    keys.push((old, new.clone()));
                }
                (new, text.into())
            })
            .collect();
        let renames = Renames { keys };
        let history = renames.of(outputs, &serde_json::to_string(&self.history)?);
        self.history = serde_json::from_str(&history)?;
        Ok(renames)
    }
}

/// The archives of a copy that got another key.
#[derive(Default)]
struct Renames {
    keys: Vec<(String, String)>,
}

impl Renames {
    /// JSON `text` as the copy has it.
    fn of(&self, outputs: &ForkedOutputs, text: &str) -> String {
        let mut text = outputs.rename(text);
        for (old, new) in &self.keys {
            text = text.replace(old, new);
        }
        text
    }
}

/// Put the archive `key` and those it names into `renamed`, each with its new key and text; the
/// new key.
fn rename_archive(
    key: &str,
    archives: &BTreeMap<String, Arc<str>>,
    outputs: &ForkedOutputs,
    renamed: &mut BTreeMap<String, (String, String)>,
) -> String {
    if let Some((new, _)) = renamed.get(key) {
        return new.clone();
    }
    let old = &archives[key];
    renamed.insert(key.to_string(), (key.to_string(), old.to_string()));
    let mut text = outputs.rename(old);
    for other in archives.keys() {
        if text.contains(other.as_str()) {
            let new = rename_archive(other, archives, outputs, renamed);
            text = text.replace(other, &new);
        }
    }
    let messages = serde_json::from_str::<Vec<ChatMessage>>(&text).ok();
    let bytes = messages.and_then(|messages| serde_json::to_vec(&messages).ok());
    let new = match bytes.filter(|_| *text != **old) {
        Some(bytes) => format!(
            "{CONTEXT_ARCHIVE_KEY_PREFIX}{}",
            crate::crypto::hash_sha256(&bytes)
        ),
        None => key.to_string(),
    };
    renamed.insert(key.to_string(), (new.clone(), text));
    new
}

/// The sequence and the turn id of the last prompt when its turn has not ended.
fn open_prompt(conn: &Connection, id: &str) -> Result<Option<(u64, String)>, StoreError> {
    let last: Option<(i64, String, Option<String>)> = conn
        .query_row(
            "SELECT sequence, kind, json_extract(payload_json, '$.turn_id') FROM ui_events WHERE session_id=?1 AND parent_tool_call_id IS NULL AND kind IN ('turn_start','turn_end') ORDER BY sequence DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(last
        .filter(|(_, last, _)| last == kind::TURN_START)
        .and_then(|(at, _, turn)| Some((u64::try_from(at).ok()?, turn.unwrap_or_default()))))
}

/// The jobs in the log before one event.
#[derive(Default)]
struct LoggedJobs {
    /// The `background_job_started` events whose job has not ended by then.
    open: Vec<(u64, Value)>,
    /// The ids of the jobs that have.
    ended: BTreeSet<String>,
}

impl LoggedJobs {
    fn before(conn: &Connection, id: &str, before: u64) -> Result<Self, StoreError> {
        let mut statement = conn.prepare(
            "SELECT sequence, kind, payload_json FROM ui_events WHERE session_id=?1 AND sequence<?2 AND kind IN ('background_job_started','background_job_ended') ORDER BY sequence",
        )?;
        let mut rows = statement.query(params![id, sql_integer(before)])?;
        let mut jobs = Self::default();
        while let Some(row) = rows.next()? {
            let mut payload: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
            let job = payload["job_id"].take();
            if row.get::<_, String>(1)? == kind::BACKGROUND_JOB_STARTED {
                if let Some(id) = job.as_str() {
                    jobs.ended.remove(id);
                }
                let sequence = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
                jobs.open.push((sequence, job));
            } else {
                jobs.open.retain(|(_, started)| *started != job);
                jobs.ended.extend(job.as_str().map(str::to_string));
            }
        }
        Ok(jobs)
    }

    fn leaves_out(&self, sequence: u64) -> bool {
        self.open.iter().any(|(started, _)| *started == sequence)
    }
}

/// What the log before one event says of messages that still wait there. They are the source's: a copy
/// whose log told of them would show a message it does not have.
#[derive(Default)]
struct LoggedQueue {
    /// The `queue_changed` events of the messages that wait at the end.
    waiting: BTreeSet<u64>,
    /// The `queue_changed` that held the queue, when it is held at the end.
    held: Option<u64>,
}

impl LoggedQueue {
    fn before(conn: &Connection, id: &str, before: u64) -> Result<Self, StoreError> {
        let mut statement = conn.prepare(
            "SELECT sequence, payload_json FROM ui_events WHERE session_id=?1 AND sequence<?2 AND kind=?3 ORDER BY sequence",
        )?;
        let mut rows = statement.query(params![id, sql_integer(before), kind::QUEUE_CHANGED])?;
        let mut waiting: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut held = None;
        while let Some(row) = rows.next()? {
            let sequence = u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0);
            let event: QueueChanged = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let message = event.message_id;
            match (event.change, message) {
                (QueueChange::Added | QueueChange::Updated, Some(message)) => {
                    waiting.entry(message).or_default().push(sequence);
                }
                (QueueChange::Delivered | QueueChange::Removed, Some(message)) => {
                    waiting.remove(&message);
                }
                (QueueChange::Held, _) => held = Some(sequence),
                (QueueChange::Released, _) => held = None,
                _ => {}
            }
        }
        Ok(Self {
            waiting: waiting.into_values().flatten().collect(),
            held,
        })
    }

    fn leaves_out(&self, sequence: u64) -> bool {
        self.held == Some(sequence) || self.waiting.contains(&sequence)
    }

    /// `event` as the copy has it: nothing is held there.
    fn told(&self, event: &CoreEvent, text: String) -> Result<String, StoreError> {
        let held = self.held.is_some_and(|since| event.sequence > since)
            && event.kind == kind::QUEUE_CHANGED;
        if !held {
            return Ok(text);
        }
        let mut payload: Value = serde_json::from_str(&text)?;
        payload["held"] = false.into();
        Ok(payload.to_string())
    }
}

/// What a copy takes, as the store is now.
struct Plan {
    /// The source's state cut back to the copy's.
    state: SessionState,
    /// The copy has the events before this one.
    before: u64,
    /// The epoch of the source's conversation that `state.history` begins with.
    epoch: i64,
    /// Conversations of the source that restores before `before` can take back, each with its
    /// epoch there. The copy holds them as its epochs from 0, and its own behind them.
    earlier: Vec<StoredHistory>,
    jobs: LoggedJobs,
    queue: LoggedQueue,
}

impl Plan {
    /// Take the logs of the ended jobs along; where each job's is in the copy.
    fn take_logs(&self, outputs: &mut ForkedOutputs) -> Vec<Option<String>> {
        let logs = self.state.jobs.iter().map(|job| job.log_path.as_deref());
        logs.map(|log| log.map(|log| outputs.take_log(log)))
            .collect()
    }
}

/// Which files the events of a log name, read as far as `after`.
#[derive(Default)]
struct Looked {
    named: Named,
    after: u64,
}

impl Looked {
    /// Read on until event `before`, one page; whether there may be more.
    fn page(
        &mut self,
        conn: &Connection,
        id: &str,
        before: u64,
        outputs: &ForkedOutputs,
    ) -> Result<bool, StoreError> {
        let events = SessionStore::events_after_on(conn, id, self.after, FORK_PAGE)?;
        let full = events.len() == FORK_PAGE;
        for event in events {
            if event.sequence >= before {
                return Ok(false);
            }
            outputs.look(&serde_json::to_string(&event.payload)?, &mut self.named);
            self.after = event.sequence;
        }
        Ok(full)
    }

    /// With the files that `state` names.
    fn and(
        &self,
        state: &SessionState,
        earlier: &[StoredHistory],
        outputs: &ForkedOutputs,
    ) -> Result<Named, StoreError> {
        let mut named = self.named.clone();
        outputs.look(&serde_json::to_string(state)?, &mut named);
        // (the state is written without them)
        outputs.look(&serde_json::to_string(&state.history)?, &mut named);
        for text in state.context_archives.values() {
            outputs.look(text, &mut named);
        }
        for (_, conversation) in earlier {
            outputs.look(&serde_json::to_string(conversation)?, &mut named);
        }
        Ok(named)
    }
}

/// `store` was opened: remove, in the background, the folders of copies that a dead process did not
/// store in it. A store in memory has none: its copies end with its process.
pub(super) fn sweep_unfinished(store: &Arc<SessionStore>) {
    let Some(path) = store.path().map(Path::to_path_buf) else {
        return;
    };
    let kept = super::open_mark::output_roots(store);
    let kept: Vec<_> = kept.into_iter().flatten().collect();
    let store = Arc::downgrade(store);
    let work = move || {
        // The store is let go between two folders: it may be closed meanwhile.
        ish_caps::output_fork::sweep_unfinished(&path, &kept, |id| {
            store.upgrade()?.exists(id).ok()
        });
    };
    let _ = std::thread::Builder::new()
        .name("ish-sweep-forks".into())
        .spawn(work);
}

/// The `compaction_started` of session `id` that no `compaction` has followed.
fn open_compaction(conn: &Connection, id: &str) -> rusqlite::Result<Option<u64>> {
    let started: Option<i64> = conn.query_row(
        "SELECT MAX(sequence) FROM ui_events WHERE session_id=?1 AND kind=?2 AND sequence>(SELECT COALESCE(MAX(sequence), 0) FROM ui_events WHERE session_id=?1 AND kind=?3)",
        [id, kind::COMPACTION_STARTED, kind::COMPACTION],
        |row| row.get(0),
    )?;
    Ok(started.and_then(|sequence| u64::try_from(sequence).ok()))
}

impl SessionStore {
    /// Copy a session under a new id, whole or up to a checkpoint (see the module's description):
    /// the copy is there complete, or not at all. No host owns it yet.
    #[cfg(test)]
    pub(super) fn fork(
        &self,
        id: &str,
        new_id: &str,
        point: ForkPoint<'_>,
    ) -> Result<Copied, StoreError> {
        self.fork_until(
            id,
            new_id,
            point,
            &CancellationToken::new(),
            Redactor::default(),
            &tests::forker(),
        )
    }

    /// [`Self::fork`], given up between two pieces once `stop` is cancelled: nothing of the copy
    /// stays. `hides` masks the files that come along.
    pub(super) fn fork_until(
        &self,
        id: &str,
        new_id: &str,
        point: ForkPoint<'_>,
        stop: &CancellationToken,
        hides: Redactor,
        owner: &SessionOwner,
    ) -> Result<Copied, StoreError> {
        // A failure from here on removes the folders again.
        let roots = super::open_mark::output_roots(self);
        let kept = roots.each_ref().map(|root| root.as_deref());
        let mut outputs = ForkedOutputs::of_session(id, new_id, self.path(), kept)?.hiding(hides);
        // the source as it is now: what it gets from here on is not of the copy
        let (plan, last) = {
            let conn = self.connection();
            // what a writer of another process is just committing is part of the source: wait for it,
            // and read without holding the lock
            self.begin_write(&conn)?.commit()?;
            let tx = conn.unchecked_transaction()?;
            (
                Self::plan(&tx, id, point)?,
                Self::last_sequence_on(&tx, id)?,
            )
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(refused) => return Ok(refused),
        };
        let logs = plan.take_logs(&mut outputs);
        let Plan {
            mut state,
            before,
            epoch,
            mut earlier,
            jobs,
            queue,
        } = plan;
        let before = before.min(last.saturating_add(1));
        // Bringing files can take long, so it is done before the store is written.
        let mut looked = Looked::default();
        while looked.page(&self.connection(), id, before, &outputs)? {}
        #[cfg(test)]
        tests::files_ahead();
        let brought = looked
            .and(&state, &earlier, &outputs)
            .and_then(|named| outputs.take(&named).map_err(Into::into));
        if let Err(error) = brought {
            // a delete that finished meanwhile took the files with it
            let source = Self::load_state_on(&self.connection(), id)?;
            return match source {
                Some(source) if source.closed_reason.as_deref() != Some("deleted") => Err(error),
                _ => Ok(Copied::NoSession),
            };
        }
        #[cfg(test)]
        tests::files_brought(self);
        outputs.hide();
        let renames = match outputs.is_empty() {
            true => Renames::default(),
            false => state.rename(&outputs)?,
        };
        if !outputs.is_empty() {
            for (_, conversation) in &mut earlier {
                let renamed = renames.of(&outputs, &serde_json::to_string(conversation)?);
                *conversation = serde_json::from_str(&renamed)?;
            }
        }
        for (job, log) in state.jobs.iter_mut().zip(logs) {
            job.log_path = log;
        }

        // Held until the copy is there or gone again (and given back after `unfinished`).
        let _mark = OpenMark::take(self, new_id).map_err(|()| taken(new_id))?;
        if self.exists(new_id)? || self.last_sequence(new_id)? != 0 {
            return Err(taken(new_id));
        }
        // A store in memory has no marks: the owner row is what says that the copy is being
        // made, so that nobody takes its pieces for what a delete left. (Declared before
        // `unfinished`, so given back after it.)
        if self.claim(new_id, owner, |_| true)?.is_some() {
            return Err(taken(new_id));
        }
        let _claim = ForkClaim {
            store: self,
            id: new_id,
            owner,
        };
        let mut unfinished = Unfinished {
            store: self,
            id: new_id,
            keep: false,
        };
        let now = Self::now_ms();
        let logged = (&jobs, &queue);
        let (copied, written) =
            self.copy_events((id, new_id), before, logged, &outputs, &renames, stop)?;
        let indexed = self.copy_index((id, new_id), before, stop)?;

        let folders = self.folder_to_index(new_id, &state);
        let conn = self.connection();
        // The write lock first (waiting up to the busy timeout): a deferred transaction that reads and
        // then writes fails at once with "database is locked" when another connection commits between
        // the read and the write.
        let tx = self.begin_write(&conn)?;
        // the last look: from the commit on, the copy is there whether or not somebody waits
        #[cfg(test)]
        tests::all_copied();
        given_up(stop)?;
        // a source deleted meanwhile may have taken events and files the copy does not have yet
        let source = Self::load_state_on(&tx, id)?;
        if source.is_none_or(|source| source.closed_reason.as_deref() == Some("deleted")) {
            return Ok(Copied::NoSession);
        }
        // without a mark, another process may have taken the pieces for the leftovers of a delete
        let stored: i64 = tx.query_row(
            "SELECT COUNT(*) FROM ui_events WHERE session_id=?1",
            [new_id],
            |row| row.get(0),
        )?;
        if u64::try_from(stored).ok() != Some(written) {
            return Err(std::io::Error::other(format!(
                "events of the copy {new_id} were removed while it was made"
            ))
            .into());
        }
        self.insert_session(&tx, new_id, &state, now)?;
        let mut held = Vec::new();
        for (as_epoch, (of, conversation)) in (0..).zip(&earlier) {
            for (position, message) in (0_i64..).zip(conversation) {
                tx.execute(
                    "INSERT INTO ui_history(session_id, epoch, position, message_json) VALUES (?1,?2,?3,?4)",
                    params![new_id, as_epoch, position, serde_json::to_string(message)?],
                )?;
            }
            held.push(crate::changes::CopiedConversation {
                epoch: *of,
                messages: conversation.len(),
                as_epoch,
            });
        }
        held.push(crate::changes::CopiedConversation {
            epoch,
            messages: state.history.len(),
            as_epoch: state.history_epoch,
        });
        crate::changes::fork_rows(&tx, id, new_id, i64::MAX, Some((before, &held)))?;
        let forked = payload(&SessionForked {
            from_session_id: id.to_string(),
            checkpoint_id: point.checkpoint(),
        });
        let forked = CoreEvent {
            event_id: CoreEvent::event_id_for(new_id, copied + 1),
            session_id: new_id.to_string(),
            sequence: copied + 1,
            kind: kind::SESSION_FORKED.to_string(),
            payload: forked,
            time_ms: now,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        #[cfg(test)]
        crate::event_schemas::session(&forked);
        put_event(&tx, &forked, &serde_json::to_string(&forked.payload)?)?;
        self.index_fork(
            &tx,
            id,
            (new_id, &state, now, &folders),
            (before, copied + 1),
            indexed,
        )?;
        tx.commit()?;
        unfinished.keep = true;
        outputs.keep();
        Ok(Copied::Made)
    }

    /// Write the events of session `id` before event `before` into the log of its copy, a piece at a
    /// time: the log is never held whole. The sequence of the last one, and how many were written.
    fn copy_events(
        &self,
        (id, new_id): (&str, &str),
        before: u64,
        (jobs, queue): (&LoggedJobs, &LoggedQueue),
        outputs: &ForkedOutputs,
        renames: &Renames,
        stop: &CancellationToken,
    ) -> Result<(u64, u64), StoreError> {
        let (mut last, mut written) = (0, 0);
        loop {
            let mut events = self.events_after(id, last, FORK_PAGE)?;
            events.retain(|event| event.sequence < before);
            let Some(end) = events.last().map(|event| event.sequence) else {
                return Ok((last, written));
            };
            let texts = events
                .iter()
                .map(|event| serde_json::to_string(&event.payload));
            let texts = texts.collect::<Result<Vec<_>, _>>()?;
            let mut rows = events.into_iter().zip(texts).peekable();
            while rows.peek().is_some() {
                let started = Instant::now();
                {
                    let conn = self.connection();
                    let tx = self.begin_write(&conn)?;
                    let mut bytes = 0;
                    while bytes < FORK_PIECE_BYTES {
                        let Some((event, mut text)) = rows.next() else {
                            break;
                        };
                        if jobs.leaves_out(event.sequence) || queue.leaves_out(event.sequence) {
                            continue;
                        }
                        text = queue.told(&event, text)?;
                        if !outputs.is_empty() {
                            text = renames.of(outputs, &text);
                        }
                        bytes += text.len();
                        let copy = CoreEvent {
                            event_id: CoreEvent::event_id_for(new_id, event.sequence),
                            session_id: new_id.to_string(),
                            ..event
                        };
                        put_event(&tx, &copy, &text)?;
                        written += 1;
                    }
                    tx.commit()?;
                }
                #[cfg(test)]
                if let Some(hook) = self.on_fork_piece.lock().as_ref() {
                    hook();
                }
                pause(self, new_id, started, stop)?;
            }
            last = end;
        }
    }

    /// Give the copy the searched texts of its source, a piece at a time. How many, or `None` when
    /// the index did not take them.
    fn copy_index(
        &self,
        (id, new_id): (&str, &str),
        before: u64,
        stop: &CancellationToken,
    ) -> Result<Option<u64>, StoreError> {
        let (mut after, mut copied) = (0, 0);
        loop {
            let started = Instant::now();
            {
                let conn = self.connection();
                let tx = self.begin_write(&conn)?;
                let piece = self.index_fork_piece(&tx, (id, new_id), before, after);
                match piece {
                    Ok(Some((last, count))) => (after, copied) = (last, copied + count),
                    Ok(None) => return Ok(Some(copied)),
                    // the copy is indexed from its own log instead
                    Err(_) if !tx.is_autocommit() => return Ok(None),
                    Err(error) => return Err(error.into()),
                }
                tx.commit()?;
            }
            pause(self, new_id, started, stop)?;
        }
    }

    /// The first `messages` of the conversation's `epoch`.
    fn history_head(
        conn: &Connection,
        id: &str,
        epoch: i64,
        messages: usize,
    ) -> Result<Vec<Arc<Value>>, StoreError> {
        let mut statement = conn.prepare(
            "SELECT message_json FROM ui_history WHERE session_id=?1 AND epoch=?2 AND position>=0 AND position<?3 ORDER BY position",
        )?;
        let messages = sql_integer(messages as u64);
        let mut rows = statement.query(params![id, epoch, messages])?;
        let mut history = Vec::new();
        while let Some(row) = rows.next()? {
            history.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
        Ok(history)
    }

    /// What a copy of session `id` takes, or why there is none.
    fn plan(
        conn: &Connection,
        id: &str,
        point: ForkPoint<'_>,
    ) -> Result<Result<Plan, Copied>, StoreError> {
        let Some(mut state) = Self::load_state_on(conn, id)? else {
            return Ok(Err(Copied::NoSession));
        };
        let mut epoch = state.history_epoch;
        let archives = state.context_archives.clone();
        let before = match point {
            ForkPoint::Whole => match open_prompt(conn, id)? {
                Some((sequence, turn_id)) => {
                    // (A release without marks stored nothing of a turn before its end.)
                    let mark = state.prompt_mark.take();
                    if let Some(mark) = mark.filter(|mark| mark.turn_id == turn_id) {
                        let head = Self::history_head(conn, id, mark.epoch, mark.messages)?;
                        state.cut_to(head);
                        state.undone = mark.undone;
                        epoch = mark.epoch;
                    }
                    sequence
                }
                // a compaction that runs has changed nothing yet, and does not end in the copy
                None => open_compaction(conn, id)?.unwrap_or(u64::MAX),
            },
            ForkPoint::Checkpoint(checkpoint) => {
                let found: Option<(i64, i64, i64, String, String)> = conn
                    .query_row(
                        "SELECT before_sequence, history_epoch, history_len, undone_json, files_json FROM ui_checkpoints WHERE session_id=?1 AND checkpoint_id=?2",
                        [id, checkpoint],
                        |row| {
                            let [before, of, messages] = [row.get(0)?, row.get(1)?, row.get(2)?];
                            Ok((before, of, messages, row.get(3)?, row.get(4)?))
                        },
                    )
                    .optional()?;
                let Some((before, of, messages, undone, files)) = found else {
                    return Ok(Err(Copied::NoCheckpoint));
                };
                let before = u64::try_from(before).unwrap_or(0);
                // one a restore hides is known to nobody until that restore is undone
                if super::checkpoints::hides(&state.undone, before) {
                    return Ok(Err(Copied::NoCheckpoint));
                }
                if of == crate::changes::NO_CONVERSATION {
                    return Ok(Err(Copied::NoConversation));
                }
                epoch = of;
                let messages = usize::try_from(messages).unwrap_or(0);
                let head = Self::history_head(conn, id, epoch, messages)?;
                state.cut_to(head);
                state.undone = serde_json::from_str(&undone)?;
                // the files that had gone back and were still to be named there, not those of a later restore
                let files: crate::changes::FilesMark = serde_json::from_str(&files)?;
                state.restored_files = files.restored;
                before
            }
        };
        state.prompt_mark = None;
        let earlier = Self::earlier_conversations(conn, id, before, epoch)?;
        state.history_epoch = i64::try_from(earlier.len()).unwrap_or(i64::MAX);
        if !earlier.is_empty() {
            // what a restore can take back names its archives too
            state.context_archives = archives;
            state.keep_named_archives(&earlier);
        }
        // What waits was written for the other session, which also keeps what it cost and the
        // copies of changed files.
        state.queue = Default::default();
        state.cost = Default::default();
        state.checkpoint_files = Default::default();
        state.closed_reason = None;
        state.title = state.title.as_deref().map(fork_title);
        state.title_source = state.title.is_some().then_some(TitleSource::Auto);
        state.forked_from = Some(ForkedFrom {
            session_id: id.to_string(),
            checkpoint_id: point.checkpoint(),
        });
        let jobs = LoggedJobs::before(conn, id, before)?;
        let queue = LoggedQueue::before(conn, id, before)?;
        state
            .jobs
            .retain(|job| job.state == "exited" && jobs.ended.contains(&job.job_id));
        for job in &mut state.jobs {
            // whatever is left of its processes is the source's
            job.control = None;
            job.procs.clear();
        }
        Ok(Ok(Plan {
            state,
            before,
            epoch,
            earlier,
            jobs,
            queue,
        }))
    }

    /// What the restores of session `id` before the event `before` took the conversation from,
    /// beside the one of epoch `current`, which the copy has as far as it goes.
    fn earlier_conversations(
        conn: &Connection,
        id: &str,
        before: u64,
        current: i64,
    ) -> Result<Vec<StoredHistory>, StoreError> {
        let mut statement = conn.prepare(
            "SELECT history_epoch, MAX(history_len) FROM ui_checkpoints WHERE session_id=?1 AND restore_json IS NOT NULL AND before_sequence<?2 AND history_epoch>=0 AND history_epoch<>?3 GROUP BY history_epoch ORDER BY history_epoch",
        )?;
        let held = statement.query_map(params![id, sql_integer(before), current], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut earlier = Vec::new();
        for found in held {
            let (epoch, messages) = found?;
            let messages = usize::try_from(messages).unwrap_or(0);
            earlier.push((epoch, Self::history_head(conn, id, epoch, messages)?));
        }
        Ok(earlier)
    }
}

impl ForkPoint<'_> {
    fn checkpoint(self) -> Option<String> {
        match self {
            Self::Whole => None,
            Self::Checkpoint(id) => Some(id.to_string()),
        }
    }
}

/// Between two pieces of a copy: stand back for as long as the piece took, so that a writer of
/// another process, which only looks now and then, finds the store free.
fn pause(
    _store: &SessionStore,
    _new_id: &str,
    started: Instant,
    stop: &CancellationToken,
) -> Result<(), StoreError> {
    #[cfg(test)]
    tests::piece_copied(_store, _new_id)?;
    given_up(stop)?;
    let spent = started.elapsed();
    std::thread::sleep(spent.clamp(Duration::from_millis(1), Duration::from_millis(100)));
    Ok(())
}

fn given_up(stop: &CancellationToken) -> Result<(), StoreError> {
    if stop.is_cancelled() {
        let gone = "the copy was given up: nobody waits for it";
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, gone).into());
    }
    Ok(())
}

fn taken(id: &str) -> StoreError {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("session {id} is there already"),
    )
    .into()
}

/// The rows of a copy whose session is not stored yet: removed again when this is dropped before
/// `keep` is set. What cannot be removed now is found later as the leftovers of a delete.
/// The owner row of a copy while it is made.
struct ForkClaim<'a> {
    store: &'a SessionStore,
    id: &'a str,
    owner: &'a SessionOwner,
}

impl Drop for ForkClaim<'_> {
    fn drop(&mut self) {
        let _ = self.store.release(self.id, self.owner);
    }
}

struct Unfinished<'a> {
    store: &'a SessionStore,
    id: &'a str,
    keep: bool,
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        #[cfg(test)]
        if tests::abandoned() {
            return;
        }
        if !self.keep {
            let _ = self.store.delete_events(self.id);
        }
    }
}

/// Store an event of a session that no host owns yet.
pub(super) fn put_event(
    conn: &Connection,
    event: &CoreEvent,
    payload: &str,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?
    .execute(params![
        event.session_id,
        sql_integer(event.sequence),
        event.event_id,
        event.kind,
        payload,
        event.time_ms,
        event.parent_tool_call_id,
        event.child_sequence.map(sql_integer),
    ])?;
    Ok(())
}

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;

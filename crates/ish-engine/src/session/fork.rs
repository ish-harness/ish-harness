//! Copies of a session: all of it, or its conversation up to a chosen prompt.
//!
//! What a copy takes from its source:
//!
//! - the settings as they are now: mode, config options, "always" decisions, MCP servers, working
//!   folder, agent options and who chose them. They belong to the work, not to a point in it;
//! - the log before the prompt, with the same sequence numbers and times and event ids of its
//!   own, so the next event of the copy takes the chosen prompt's number;
//! - the model's history as it was when that prompt was sent, with the compaction archives it
//!   names;
//! - the title, unless ish derived it from a prompt the copy does not hold.
//!
//! A background job that ended in the copied log goes along as ended, with its log, so that its
//! output can still be read. Any other job is the source's process and stays out: its start is left
//! out of the copied log (its sequence is then missing), so that no client shows a job the copy does
//! not have.
//!
//! The files of the session, outputs of commands and MCP results, go along in folders of the copy's
//! own ([`ForkedOutputs`]), and every path in the copy names those. Which files is decided by the
//! names in what is copied, the history, its archives, the log and the ended jobs: a file that only a
//! turn left out of the copy wrote is named by none of them and is not taken along. They are brought
//! before the transaction that writes the copy; inside it only what changed meanwhile is brought,
//! so rows and folders agree when it is committed. Folders whose copy a dying process did not
//! store are removed when a host next opens the store.
//!
//! A turn that runs is not part of any copy: a whole copy ends before its prompt too.
//!
//! The history before a prompt is the head of the stored history for as long as nothing replaced
//! that head ([`PromptMarks`]). Once a compaction did, the history is built again from the log.

use super::store::{sql_integer, SessionState, SessionStore, StoreError};
use super::title::{title_of, TitleSource};
use super::turn::message_parts;
use crate::context_archive::CONTEXT_ARCHIVE_KEY_PREFIX;
use crate::types::{ChatMessage, MessagePart, ToolCall};
use ish_caps::output_fork::{ForkedOutputs, Named};
use ish_data_plane::events::{kind, ContentPart, CoreEvent, HistoryView, StopReason};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// Events copied at a time by [`SessionStore::fork`].
pub(super) const FORK_PAGE: usize = 512;

/// How much of a session a copy takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkPoint {
    /// All of it, but for a turn that has not ended.
    Whole,
    /// The conversation before the prompt whose `turn_start` has this sequence, without it.
    BeforePrompt(u64),
}

/// What [`SessionStore::fork`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Forked {
    /// The copy is stored. With [`ForkPoint::BeforePrompt`] the prompt it stops before, to be
    /// edited and sent again.
    Made {
        prompt: Option<Vec<ContentPart>>,
    },
    NoSession,
    /// The session has no prompt with that sequence.
    NoPrompt,
}

/// Where each prompt stands in the stored history.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptMarks {
    /// Every prompt from this sequence on that is in the stored history has its mark; what the
    /// history held at an earlier one is only in the log.
    #[serde(default)]
    since: u64,
    /// The sequence of a prompt's `turn_start` → how many messages came before the prompt.
    #[serde(default)]
    before: BTreeMap<u64, usize>,
    /// The prompts whose turn was cancelled and left nothing in the history. Their `turn_end`
    /// does not say so: a cancelled turn can also leave what it did.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dropped: BTreeSet<u64>,
}

impl PromptMarks {
    /// The head of the history was replaced: marks count from the prompt at `since` on.
    fn restart(&mut self, since: u64) {
        self.since = since;
        self.before.clear();
    }

    /// Forget the prompts from `sequence` on.
    fn cut(&mut self, sequence: u64) {
        self.before.retain(|prompt, _| *prompt < sequence);
        self.dropped.retain(|prompt| *prompt < sequence);
    }
}

impl SessionState {
    /// Take over the history a turn left, and note where its prompt (`turn_start` at `sequence`)
    /// stands in it.
    pub(super) fn take_history(&mut self, sequence: u64, history: Vec<Value>) {
        let old = &self.history;
        // the run puts the system prompt in front of a history that has none
        let added = usize::from(
            !old.is_empty()
                && old[0]["role"] != "system"
                && history
                    .first()
                    .is_some_and(|first| first["role"] == "system"),
        );
        let kept = history.get(added..added + old.len()) == Some(&old[..]);
        let len = old.len();
        let marks = self.prompts.get_or_insert_with(|| PromptMarks {
            since: sequence,
            ..Default::default()
        });
        if kept {
            for before in marks.before.values_mut() {
                *before += added;
            }
            marks.before.insert(sequence, added + len);
        } else {
            marks.restart(sequence + 1);
        }
        self.history = history;
    }

    /// The turn of the prompt at `sequence` was cancelled and left the history as it was.
    pub(super) fn drop_turn(&mut self, sequence: u64) {
        let marks = self.prompts.get_or_insert_with(|| PromptMarks {
            since: sequence,
            ..Default::default()
        });
        marks.dropped.insert(sequence);
    }

    /// Take over a history that replaces the stored one (a compaction between turns), when
    /// `last` is the last sequence of the log.
    pub(super) fn replace_history(&mut self, last: u64, history: Vec<Value>) {
        self.prompts
            .get_or_insert_with(Default::default)
            .restart(last + 1);
        self.history = history;
    }

    /// How many messages of the stored history came before the prompt at `sequence`; `None` when
    /// they are no longer its head.
    fn messages_before(&self, sequence: u64) -> Option<usize> {
        let marks = self.prompts.as_ref()?;
        if sequence < marks.since {
            return None;
        }
        // A turn that failed left nothing in the history: what stood before it stands before the
        // next prompt that did, or is all there is.
        let next = marks.before.range(sequence..).next();
        Some(next.map_or(self.history.len(), |(_, before)| *before))
    }

    /// Keep the archives the history names, and those their texts name in turn.
    fn keep_named_archives(&mut self) {
        let mut named: Vec<String> = Vec::new();
        let mut texts = vec![Value::from(self.history.clone()).to_string()];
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
                (new, text)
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
    archives: &BTreeMap<String, String>,
    outputs: &ForkedOutputs,
    renamed: &mut BTreeMap<String, (String, String)>,
) -> String {
    if let Some((new, _)) = renamed.get(key) {
        return new.clone();
    }
    let old = &archives[key];
    renamed.insert(key.to_string(), (key.to_string(), old.clone()));
    let mut text = outputs.rename(old);
    for other in archives.keys() {
        if text.contains(other.as_str()) {
            let new = rename_archive(other, archives, outputs, renamed);
            text = text.replace(other, &new);
        }
    }
    let messages = serde_json::from_str::<Vec<ChatMessage>>(&text).ok();
    let bytes = messages.and_then(|messages| serde_json::to_vec(&messages).ok());
    let new = match bytes.filter(|_| text != *old) {
        Some(bytes) => format!(
            "{CONTEXT_ARCHIVE_KEY_PREFIX}{}",
            crate::crypto::hash_sha256(&bytes)
        ),
        None => key.to_string(),
    };
    renamed.insert(key.to_string(), (new.clone(), text));
    new
}

/// The model's history, built from the events of a log in order.
#[derive(Default)]
struct Rebuilt {
    /// [`PromptMarks::dropped`].
    dropped: BTreeSet<u64>,
    history: Vec<ChatMessage>,
    /// The sequence of the prompt whose turn is being read.
    prompt: u64,
    /// The messages of the turn being read.
    turn: Vec<ChatMessage>,
    /// The reply being read, and the results of its calls so far.
    text: String,
    calls: Vec<ToolCall>,
    results: Vec<ChatMessage>,
}

impl Rebuilt {
    /// The reply read so far is one message, followed by the results of its calls.
    fn end_reply(&mut self) {
        let text = std::mem::take(&mut self.text);
        let calls = std::mem::take(&mut self.calls);
        if text.is_empty() && calls.is_empty() {
            return;
        }
        let mut reply = ChatMessage::assistant(text.clone());
        if text.is_empty() {
            reply.content.clear();
        }
        reply.tool_calls = (!calls.is_empty()).then_some(calls);
        self.turn.push(reply);
        self.turn.append(&mut self.results);
    }

    fn push(&mut self, event: &CoreEvent) {
        if event.parent_tool_call_id.is_some() {
            return;
        }
        let text = |key: &str| event.payload_str(key).unwrap_or("").to_string();
        // every call of a reply has its result: what the model says next is another reply
        let answered = !self.calls.is_empty() && self.results.len() >= self.calls.len();
        match event.kind.as_str() {
            kind::TURN_START => {
                self.text.clear();
                self.calls.clear();
                self.results.clear();
                self.turn.clear();
                self.prompt = event.sequence;
                let prompt = prompt_of(event).unwrap_or_default();
                self.turn
                    .push(ChatMessage::with_parts("user", message_parts(&prompt)));
            }
            kind::TOKEN => {
                if answered {
                    self.end_reply();
                }
                self.text.push_str(&text("text"));
            }
            kind::TOOL_START => {
                if answered {
                    self.end_reply();
                }
                self.calls.push(ToolCall {
                    id: text("id"),
                    name: text("name"),
                    arguments: event.payload["arguments"].clone(),
                });
            }
            kind::TOOL_END => {
                let content = match &event.payload["result"] {
                    Value::String(text) => vec![MessagePart::text(text.clone())],
                    other => serde_json::from_value(other.clone())
                        .unwrap_or_else(|_| vec![MessagePart::text(other.to_string())]),
                };
                self.results.push(ChatMessage::tool_parts(
                    content,
                    text("id"),
                    Some(text("name")),
                ));
            }
            kind::TURN_END => {
                self.end_reply();
                let content = event.payload["result"]["content"].as_str().unwrap_or("");
                // a model that does not stream gives its reply only in the turn's result
                if self.turn.last().is_some_and(|m| m.role != "assistant") && !content.is_empty() {
                    self.turn.push(ChatMessage::assistant(content));
                }
                // The history of a turn that failed was never kept: the model was asked the next
                // prompt without it.
                let failed = event
                    .payload_str("stop_reason")
                    .and_then(StopReason::parse)
                    .is_none_or(|reason| {
                        matches!(
                            reason,
                            StopReason::Error
                                | StopReason::ContextOverflow
                                | StopReason::Interrupted
                        )
                    });
                let turn = std::mem::take(&mut self.turn);
                if !failed && !self.dropped.contains(&self.prompt) {
                    self.history.extend(turn);
                }
            }
            _ => {}
        }
    }
}

fn prompt_of(event: &CoreEvent) -> Option<Vec<ContentPart>> {
    serde_json::from_value(event.payload.get("prompt")?.clone()).ok()
}

/// What the model was told and answered before event `before`, from the log. Reasoning is not in
/// it, nor what a compaction had put in place of earlier turns: those turns are there themselves.
fn history_from_log(
    conn: &Connection,
    id: &str,
    before: u64,
    dropped: BTreeSet<u64>,
) -> Result<Vec<ChatMessage>, StoreError> {
    let mut rebuilt = Rebuilt {
        dropped,
        ..Default::default()
    };
    let mut view = HistoryView::default();
    let mut after = 0;
    'pages: loop {
        let page = SessionStore::events_after_on(conn, id, after, FORK_PAGE)?;
        let Some(last) = page.last() else {
            break;
        };
        after = last.sequence;
        for event in page {
            if event.sequence >= before {
                break 'pages;
            }
            view.push(event);
        }
        view.take_settled().iter().for_each(|e| rebuilt.push(e));
    }
    view.finish().iter().for_each(|e| rebuilt.push(e));
    let mut history = rebuilt.history;
    crate::history_shape::answer_open_calls(&mut history);
    Ok(history)
}

/// The sequence of the last prompt when its turn has not ended.
fn open_prompt(conn: &Connection, id: &str) -> Result<Option<u64>, StoreError> {
    let last: Option<(i64, String)> = conn
        .query_row(
            "SELECT sequence, kind FROM ui_events WHERE session_id=?1 AND parent_tool_call_id IS NULL AND kind IN ('turn_start','turn_end') ORDER BY sequence DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(last
        .filter(|(_, last)| last == kind::TURN_START)
        .and_then(|(sequence, _)| u64::try_from(sequence).ok()))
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

/// What a copy takes, as the store is now.
struct Plan {
    /// The source's state cut back to the copy's.
    state: SessionState,
    /// The copy has the events before this one.
    before: u64,
    prompt: Option<Vec<ContentPart>>,
    jobs: LoggedJobs,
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
    fn and(&self, state: &SessionState, outputs: &ForkedOutputs) -> Result<Named, StoreError> {
        let mut named = self.named.clone();
        outputs.look(&serde_json::to_string(state)?, &mut named);
        for text in state.context_archives.values() {
            outputs.look(text, &mut named);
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
    let results = super::open_mark::mcp_outputs_dir(store);
    let store = Arc::downgrade(store);
    let work = move || {
        // The store is let go between two folders: it may be closed meanwhile.
        ish_caps::output_fork::sweep_unfinished(&path, results.as_deref(), |id| {
            store.upgrade()?.exists(id).ok()
        });
    };
    let _ = std::thread::Builder::new()
        .name("ish-sweep-forks".into())
        .spawn(work);
}

impl SessionStore {
    /// Copy a session under a new id, whole or up to a prompt (see the module's description), in
    /// one transaction: the copy is there complete, or not at all. No host owns it yet.
    pub fn fork(&self, id: &str, new_id: &str, point: ForkPoint) -> Result<Forked, StoreError> {
        // A failure from here on removes the folders again.
        let mut outputs = ForkedOutputs::of_session(
            id,
            new_id,
            self.path(),
            super::open_mark::mcp_outputs_dir(self).as_deref(),
        )?;
        let mut looked = Looked::default();
        // Bringing files can take long, so it is done before the store is held for the copy.
        let plan = Self::plan(&self.conn.lock(), id, point)?;
        let plan = match plan {
            Ok(plan) => plan,
            Err(refused) => return Ok(refused),
        };
        plan.take_logs(&mut outputs);
        while looked.page(&self.conn.lock(), id, plan.before, &outputs)? {}
        outputs.take(&looked.and(&plan.state, &outputs)?)?;
        #[cfg(test)]
        tests::files_brought(self);

        let now = Self::now_ms();
        let conn = self.conn.lock();
        // State and log are read in the transaction that writes the copy. It takes the write lock first
        // (waiting up to the busy timeout): a deferred transaction that reads and then writes fails at once
        // with "database is locked" when another connection commits between the read and the write.
        let tx = rusqlite::Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let plan = match Self::plan(&tx, id, point)? {
            Ok(plan) => plan,
            Err(refused) => return Ok(refused),
        };
        let logs = plan.take_logs(&mut outputs);
        while looked.page(&tx, id, plan.before, &outputs)? {}
        outputs.take(&looked.and(&plan.state, &outputs)?)?;
        let Plan {
            mut state,
            before,
            prompt,
            jobs,
        } = plan;
        let renames = match outputs.is_empty() {
            true => Renames::default(),
            false => state.rename(&outputs)?,
        };
        for (job, log) in state.jobs.iter_mut().zip(logs) {
            job.log_path = log;
        }
        self.insert_row(&tx, new_id, &state, now)?;
        // the log is copied a page at a time: it is never held whole
        let mut after = 0;
        'pages: loop {
            let events = Self::events_after_on(&tx, id, after, FORK_PAGE)?;
            let Some(last) = events.last() else {
                break;
            };
            after = last.sequence;
            for event in events {
                if event.sequence >= before {
                    break 'pages;
                }
                if jobs.leaves_out(event.sequence) {
                    continue;
                }
                let mut payload = serde_json::to_string(&event.payload)?;
                if !outputs.is_empty() {
                    payload = renames.of(&outputs, &payload);
                }
                let new_event_id = CoreEvent::event_id_for(new_id, event.sequence);
                tx.execute(
                    "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        new_id,
                        event.sequence as i64,
                        new_event_id,
                        event.kind,
                        payload,
                        event.time_ms,
                        event.parent_tool_call_id,
                        event.child_sequence.map(|c| c as i64),
                    ],
                )?;
            }
        }
        self.index_fork(&tx, id, (new_id, &state, now), before)?;
        tx.commit()?;
        outputs.keep();
        Ok(Forked::Made { prompt })
    }

    /// What a copy of session `id` takes, or why there is none.
    fn plan(
        conn: &Connection,
        id: &str,
        point: ForkPoint,
    ) -> Result<Result<Plan, Forked>, StoreError> {
        let Some(mut state) = Self::load_state_on(conn, id)? else {
            return Ok(Err(Forked::NoSession));
        };
        // its delete is under way: the files go first
        if state.closed_reason.as_deref() == Some("deleted") {
            return Ok(Err(Forked::NoSession));
        }
        state.closed_reason = None;
        let (before, prompt) = match point {
            ForkPoint::Whole => match open_prompt(conn, id)? {
                Some(sequence) => {
                    // a turn's end and its history are stored together: this is what stood
                    // before its prompt
                    Self::cut_marks(conn, id, &mut state, sequence)?;
                    (sequence, None)
                }
                None => (u64::MAX, None),
            },
            ForkPoint::BeforePrompt(sequence) => {
                let at = Self::events_after_on(conn, id, sequence.saturating_sub(1), 1)?;
                let Some(prompt) = at
                    .first()
                    .filter(|event| event.sequence == sequence && event.kind == kind::TURN_START)
                    .filter(|event| event.parent_tool_call_id.is_none())
                    .and_then(prompt_of)
                else {
                    return Ok(Err(Forked::NoPrompt));
                };
                Self::cut_state(conn, id, &mut state, sequence)?;
                (sequence, Some(prompt))
            }
        };
        let jobs = LoggedJobs::before(conn, id, before)?;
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
            prompt,
            jobs,
        }))
    }

    /// Set `state`, the source's, back to before the prompt at `sequence`.
    fn cut_state(
        tx: &Connection,
        id: &str,
        state: &mut SessionState,
        sequence: u64,
    ) -> Result<(), StoreError> {
        match state.messages_before(sequence) {
            Some(messages) => {
                state.history.truncate(messages);
            }
            None => {
                let system = state
                    .history
                    .first()
                    .filter(|first| first["role"] == "system")
                    .cloned();
                let marks = state.prompts.as_ref();
                let dropped = marks.map(|marks| marks.dropped.clone()).unwrap_or_default();
                let rebuilt = history_from_log(tx, id, sequence, dropped)?;
                let mut history: Vec<Value> = Vec::new();
                if !rebuilt.is_empty() {
                    history.extend(system);
                }
                for message in &rebuilt {
                    history.push(serde_json::to_value(message)?);
                }
                state.replace_history(sequence - 1, history);
            }
        }
        state.keep_named_archives();
        Self::cut_marks(tx, id, state, sequence)
    }

    /// Forget what `state` notes of the prompts from `sequence` on, and a title made from one.
    fn cut_marks(
        tx: &Connection,
        id: &str,
        state: &mut SessionState,
        sequence: u64,
    ) -> Result<(), StoreError> {
        if let Some(marks) = &mut state.prompts {
            marks.cut(sequence);
        }
        // as when renaming, a title that does not say where it is from is the user's
        let derived = state.title_source.is_some_and(|s| s != TitleSource::User);
        if derived && !Self::titled_before(tx, id, sequence)? {
            state.title = None;
            state.title_source = None;
        }
        Ok(())
    }

    /// Whether a prompt before event `sequence` gives a title.
    fn titled_before(tx: &Connection, id: &str, sequence: u64) -> Result<bool, StoreError> {
        let mut statement = tx.prepare(
            "SELECT payload_json FROM ui_events WHERE session_id=?1 AND sequence<?2 AND kind='turn_start' AND parent_tool_call_id IS NULL ORDER BY sequence",
        )?;
        let mut rows = statement.query(params![id, sql_integer(sequence)])?;
        while let Some(row) = rows.next()? {
            let mut payload: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
            let prompt = serde_json::from_value::<Vec<ContentPart>>(payload["prompt"].take());
            if prompt.is_ok_and(|prompt| title_of(&prompt).is_some()) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;

//! The checkpoints of a session, going back to one, and the files the session changed.
//!
//! The record itself is in [`crate::changes`]. Here it meets the session: a checkpoint is written
//! with the start of its turn, the files a turn changed are told with its end, and what an
//! operation changes is stored with the event that says so. The record reads files, runs git and
//! waits for its own lock, so everything that asks it runs on a thread that may block; what it
//! asks of the session in between is a commit, never the other way round.

use super::gate::GatedCall;
use super::queue::HoldReason;
use super::store::{SessionState, SessionStore};
use super::turn::{self, Built};
use super::{ActiveTurn, HostInner, Session, UiError};
use crate::changes::{
    self, checkpoint_id, Action, Asked, Certainty, ChangeTracker, Checkpoint as Recorded,
    CheckpointKind, CheckpointWrite, Decision, Fault, FileStatus, GivenUp, Limits, NewCheckpoint,
    Notice, NoticeCode, Outcome, Prepared, Recording, Report, Restoring, Selection, Why,
};
use ish_data_plane::events::{
    kind, limits, rfc3339, warning_code, Attribution, ChangeStatus, ChangedFile, ChangesRequest,
    ChangesSince, Checkpoint, CheckpointCreated, CheckpointFilesCleared, CheckpointPreview,
    CheckpointRestored, CheckpointSource, Checkpoints, CheckpointsChanged, ContentPart,
    DiffOmitted, FileChange, FilesChanged, HiddenEvents, IncompleteRestore, ItemKind, LeftPath,
    LeftReason, PathReason, PreviewRequest, PreviewedConversation, PreviewedFile, RecordReason,
    RecordedFiles, RestoreAction, RestoreReadiness, RestoreRequest, RestoreScope,
    RestoredConversation, RestoredCounts, RestoredFiles, SessionChanges, TurnSource, Warning,
};
use ish_data_plane::redact::Redactor;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The most files `session.changes` lists.
const LISTED_FILES: usize = 2_000;
/// The most paths a `checkpoint_created` event names.
const NAMED_GAPS: usize = 50;
/// The most characters of a prompt a list of checkpoints shows.
const PREVIEW_CHARS: usize = 200;

/// A session's record of what it changes.
#[derive(Default)]
pub(crate) struct Recorder {
    /// Opened when it is first needed.
    tracker: Mutex<Option<ChangeTracker>>,
    /// The folders the tools of the last turn work in.
    workspaces: Mutex<Vec<PathBuf>>,
    /// What the user was told already.
    said: Mutex<HashSet<String>>,
    /// Held while files go back or copies are removed, which nothing can stop half way.
    whole: Arc<Mutex<()>>,
    /// The end of the background jobs was recorded.
    #[cfg(test)]
    pub(super) jobs_over: tokio::sync::Notify,
}

type Events = Vec<(String, Value)>;

fn push(events: &mut Events, kind: &str, payload: &impl serde::Serialize) {
    events.push((kind.to_string(), json!(payload)));
}

/// Why nothing, or not everything, that changes can go back. What git ignores and folders of
/// dependencies are left out on purpose: they are named, and do not make a record partial.
fn recorded<'a>(
    unavailable: Option<RecordReason>,
    gaps: impl IntoIterator<Item = &'a Why>,
) -> (RecordedFiles, Option<RecordReason>) {
    match unavailable {
        // what found no space is missing, and the rest is there
        Some(RecordReason::DiskFull) => {
            return (RecordedFiles::Partial, Some(RecordReason::DiskFull))
        }
        Some(reason) => return (RecordedFiles::Unavailable, Some(reason)),
        None => {}
    }
    let mut reasons = gaps.into_iter().map(|why| why.word);
    match reasons.find(|reason| *reason != RecordReason::Ignored) {
        Some(reason) => (RecordedFiles::Partial, Some(reason)),
        None => (RecordedFiles::Available, None),
    }
}

fn recorded_now(now: &Recording) -> (RecordedFiles, Option<RecordReason>) {
    let full = now.disk_full.then_some(RecordReason::DiskFull);
    let gaps = now.unwatched.iter().map(|(_, why)| why);
    recorded(now.unavailable.or(full), gaps)
}

/// The start of a prompt on one line.
fn preview(prompt: &[ContentPart]) -> String {
    let texts = prompt.iter().filter_map(|part| match part {
        ContentPart::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let words: Vec<&str> = texts.flat_map(str::split_whitespace).take(200).collect();
    let line = words.join(" ");
    match line.char_indices().nth(PREVIEW_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

/// The whole path of a file that is shown as its folder and the rest.
fn whole(folder: Option<&str>, path: &str) -> String {
    match folder {
        Some(folder) => {
            let parts = path.split('/');
            let whole = parts.fold(PathBuf::from(folder), |whole, part| whole.join(part));
            whole.display().to_string()
        }
        None => path.to_string(),
    }
}

fn status(status: FileStatus) -> ChangeStatus {
    match status {
        FileStatus::Created => ChangeStatus::Added,
        FileStatus::Modified => ChangeStatus::Modified,
        FileStatus::Deleted => ChangeStatus::Deleted,
    }
}

fn left(reason: RecordReason) -> LeftReason {
    // every word of the one is a word of the other
    LeftReason::parse(reason.as_str()).unwrap_or(LeftReason::Interrupted)
}

/// The number of a checkpoint by its id.
fn number(id: &str) -> Result<i64, UiError> {
    let number = id.strip_prefix("cp-").and_then(|text| text.parse().ok());
    number
        .filter(|number| checkpoint_id(*number) == id && *number > 0)
        .ok_or_else(|| UiError::item_not_found(ItemKind::Checkpoint, id))
}

fn count(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}

/// Whether a restore of the conversation hides what stands at `sequence`.
pub(super) fn hides(undone: &[HiddenEvents], sequence: u64) -> bool {
    let mut ranges = undone.iter();
    ranges.any(|(first, last)| (*first..=*last).contains(&sequence))
}

/// The payload of the last event of this kind that session `id` shows: an undo hides what its turns said.
pub(super) fn last_shown(
    store: &SessionStore,
    id: &str,
    undone: &[HiddenEvents],
    kind: &str,
) -> Option<serde_json::Value> {
    let sequences = store.read(|conn| {
        conn.prepare(
            "SELECT sequence FROM ui_events WHERE session_id=?1 AND kind=?2 ORDER BY sequence DESC",
        )?
        .query_map(rusqlite::params![id, kind], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()
    });
    let sequence = sequences
        .ok()?
        .into_iter()
        .filter_map(|sequence| u64::try_from(sequence).ok())
        .find(|sequence| !hides(undone, *sequence))?;
    let events = store.events_after(id, sequence.checked_sub(1)?, 1).ok()?;
    Some(events.into_iter().next()?.payload)
}

/// What a copy of a session answers for a checkpoint whose conversation it was not given.
pub(super) fn no_conversation(id: &str) -> UiError {
    UiError::unavailable(
        RecordReason::Forked.as_str(),
        format!("this copy does not have the conversation of checkpoint '{id}'"),
    )
}

/// The checkpoint `id`, unless a restore hides it: it is listed again when that is undone.
fn shown_checkpoint(
    session: &Session,
    tracker: &ChangeTracker,
    id: &str,
) -> Result<Recorded, UiError> {
    let seq = number(id)?;
    let undone = session.undone();
    let rows = tracker.checkpoints().map_err(broken)?;
    rows.into_iter()
        .find(|row| row.id == seq && !hides(&undone, row.row.before_sequence))
        .ok_or_else(|| UiError::item_not_found(ItemKind::Checkpoint, id))
}

/// The record did not do what it was asked for.
fn broken(fault: Fault) -> UiError {
    match fault {
        Fault::Conflict(why) => UiError::conflict(why),
        Fault::Broken(why) => unreadable(&why),
        Fault::Session(error) => error,
    }
}

/// The record could not be read or written.
fn unreadable(why: &dyn std::fmt::Display) -> UiError {
    UiError::invalid_request(format!("the record of changed files: {why}"))
}

/// Add the files that went back to those the model is still to be told of.
fn to_tell(told: &mut Vec<String>, paths: impl IntoIterator<Item = String>) {
    let known: HashSet<String> = told.drain(..).collect();
    let mut all: Vec<String> = known.into_iter().chain(paths).collect();
    all.sort();
    all.dedup();
    *told = all;
}

/// End restores that were cut short, in the commit that writes that down: their events, and what
/// the model is to be told.
fn end_given_up(given_up: &[GivenUp], masker: &Redactor, state: &mut SessionState) {
    for restore in given_up {
        let paths = restore.restored.iter().chain(&restore.deleted);
        to_tell(
            &mut state.restored_files,
            paths.map(|path| masker.mask(path)),
        );
    }
}

fn say_given_up(given_up: &[GivenUp], events: &mut Events) {
    for restore in given_up {
        let left = restore.left.iter().map(|path| LeftPath {
            path: path.clone(),
            reason: LeftReason::Interrupted,
        });
        let event = CheckpointRestored {
            checkpoint_id: checkpoint_id(restore.to),
            restore: restore.scope,
            undo_checkpoint_id: checkpoint_id(restore.seq),
            files: Some(RestoredFiles {
                restored: restore.restored.clone(),
                deleted: restore.deleted.clone(),
                left: left.collect(),
                ..no_files()
            }),
            conversation: None,
            head_moved: restore.head_moved,
            notes: restore.notes.clone(),
        };
        say_restored(event, events);
    }
}

fn no_files() -> RestoredFiles {
    RestoredFiles {
        restored: Vec::new(),
        deleted: Vec::new(),
        left: Vec::new(),
        failed: Vec::new(),
        counts: RestoredCounts::default(),
        truncated: false,
    }
}

fn counted(mut files: RestoredFiles) -> RestoredFiles {
    files.counts = RestoredCounts {
        restored: files.restored.len() as u64,
        deleted: files.deleted.len() as u64,
        left: files.left.len() as u64,
        failed: files.failed.len() as u64,
    };
    files
}

/// The event of a restore: what its answer says, bounded. It stays in the log and goes to every
/// client.
fn say_restored(mut event: CheckpointRestored, events: &mut Events) {
    if let Some(files) = event.files.take() {
        let mut files = counted(files);
        let most = limits::RESTORED_PATHS;
        let longest = (files.restored.len().max(files.deleted.len()))
            .max(files.left.len())
            .max(files.failed.len());
        files.truncated = longest > most;
        files.restored.truncate(most);
        files.deleted.truncate(most);
        files.left.truncate(most);
        files.failed.truncate(most);
        event.files = Some(files);
    }
    if let Some(conversation) = &mut event.conversation {
        let is_text = |part: &ContentPart| matches!(part, ContentPart::Text { .. });
        conversation.prompt.retain(is_text);
    }
    push(events, kind::CHECKPOINT_RESTORED, &event);
}

/// Run `work` where it may wait.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, UiError> + Send + 'static,
) -> Result<T, UiError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(super::shutting_down()),
    }
}

/// A checkpoint that goes into the commit that starts its turn.
pub(super) struct TurnCheckpoint {
    prepared: Prepared,
    masker: Redactor,
}

impl TurnCheckpoint {
    /// A restore that was cut short is given up by this turn, whose message tells the model of the
    /// files that did go back.
    pub(super) fn end_restores(&self, state: &mut SessionState) {
        end_given_up(&self.prepared.given_up, &self.masker, state);
    }

    /// Add it to the start of turn `turn_id`: `before` is the state before the turn's message.
    /// Its event comes after `turn_start`, and so that is the first event it stands before.
    pub(super) fn record(
        &self,
        turn_id: &str,
        prompt: &[ContentPart],
        before: Before,
        state: &mut SessionState,
        events: &mut Events,
    ) {
        let mut row = self.prepared.checkpoint.clone();
        row.turn_id = Some(turn_id.to_string());
        row.files.preview = preview(prompt);
        row.prompt = prompt.to_vec();
        before.fill(&mut row);
        say_given_up(&self.prepared.given_up, events);
        let now = &self.prepared.recording;
        let (files, reason) = recorded_now(now);
        let gaps = now.unwatched.iter().take(NAMED_GAPS);
        push(
            events,
            kind::CHECKPOINT_CREATED,
            &CheckpointCreated {
                checkpoint_id: checkpoint_id(row.seq),
                number: count(row.seq),
                source: CheckpointSource::Turn,
                turn_id: row.turn_id.clone(),
                files,
                reason,
                not_recorded: gaps
                    .map(|(path, why)| PathReason {
                        path: changes::shown(path),
                        reason: why.word,
                    })
                    .collect(),
            },
        );
        let writes = &mut state.checkpoint_writes.0;
        writes.extend(self.prepared.writes.iter().cloned());
        writes.push(CheckpointWrite::Add(Box::new(row)));
    }

    pub(super) fn number(&self) -> i64 {
        self.prepared.checkpoint.seq
    }
}

/// The change record of a call that runs. Dropped, the call was cancelled.
pub(crate) enum CallChange {
    File(changes::FileWatch),
    Command(changes::CommandWatch),
}

/// The conversation a checkpoint stands behind.
pub(super) struct Before {
    history: (i64, usize),
    undone: Vec<(u64, u64)>,
    restored: Vec<String>,
}

impl Before {
    pub(super) fn of(state: &SessionState) -> Self {
        Self {
            history: (state.history_epoch, state.history.len()),
            undone: state.undone.clone(),
            restored: state.restored_files.clone(),
        }
    }

    fn fill(&self, row: &mut NewCheckpoint) {
        row.history = self.history;
        row.undone.clone_from(&self.undone);
        row.files.restored.clone_from(&self.restored);
    }
}

/// The turn slot, while a load, a restore or a removal of copies has it.
pub(super) struct Held {
    session: Arc<Session>,
    slot: turn::Slot,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.session.finish_turn(&self.slot.done);
        self.session.run_waiting();
    }
}

impl Session {
    /// The turn slot of a session that is being loaded and that nobody can find yet: until it is
    /// dropped no turn runs in it.
    pub(super) fn hold_while_loading(self: &Arc<Self>) -> Held {
        let (mut turn, slot) = ActiveTurn::new(CancellationToken::new());
        // no turn that a message could steer
        turn.compaction = true;
        *self.active.lock() = Some(turn);
        Held {
            session: self.clone(),
            slot,
        }
    }
}

impl HostInner {
    /// End a restore that the process of session `id` did not survive, before the session is
    /// deleted: without its rows and copies nobody can. What the user should know of it.
    pub(super) fn end_restore(&self, id: &str) -> Result<Vec<String>, UiError> {
        changes::recover_session(&self.store, id)
            .map_err(|why| UiError::unavailable(RESTORE_INCOMPLETE, why.to_string()))
    }
}

/// `details.reason` of a delete that would lose a file.
pub(super) const RESTORE_INCOMPLETE: &str = "restore_incomplete";

impl Session {
    /// The folders whose files are recorded: those of the session that are there, and those its
    /// tools work in.
    pub(super) fn recorded_folders(&self, workspaces: &[PathBuf]) -> Vec<PathBuf> {
        let state = self.state.lock();
        if let Some(here) = self.factory().files().recorded_here(&self.id, &state) {
            return here;
        }
        let own = state.cwd.iter().chain(&state.folders).map(PathBuf::from);
        let mut folders: Vec<PathBuf> = own.chain(workspaces.iter().cloned()).collect();
        drop(state);
        folders.retain(|folder| folder.is_absolute() && folder.is_dir());
        folders
    }

    /// The session's record. May block.
    pub(crate) fn tracker(&self) -> Result<ChangeTracker, Fault> {
        let mut open = self.recorder.tracker.lock();
        if let Some(tracker) = open.as_ref() {
            return Ok(tracker.clone());
        }
        if self.is_closed() {
            return Err(changes::CLOSED);
        }
        // a session without a working directory works where its last turn did
        let mut workspaces = self.recorder.workspaces.lock().clone();
        if workspaces.is_empty() {
            workspaces = changes::workspaces(&self.host.store, &self.id)?;
        }
        let folders = self.recorded_folders(&workspaces);
        let tracker = ChangeTracker::open(&self.host.store, &self.id, &folders, Limits::default())?;
        tracker.mask_with(self.redactor.clone());
        tracker.waits_as(self.close_waits.clone());
        if !matches!(self.factory().files(), super::SessionFiles::Machine) {
            tracker.files_are_apart();
        }
        *open = Some(tracker.clone());
        Ok(tracker)
    }

    /// Commit the notices of the record as `warning` events. May block.
    fn tell(&self, notices: Vec<Notice>) {
        if notices.is_empty() {
            return;
        }
        let _ = self.commit::<_, UiError>(|state, events| {
            for notice in notices {
                let code = match notice.code {
                    NoticeCode::CheckpointFilesLarge => {
                        if std::mem::replace(&mut state.checkpoint_files.notice_sent, true) {
                            continue;
                        }
                        warning_code::CHECKPOINT_FILES_LARGE
                    }
                    NoticeCode::DiskFull | NoticeCode::CheckpointFilesPartial => {
                        warning_code::CHECKPOINT_FILES_PARTIAL
                    }
                    NoticeCode::RestoreCutShort => warning_code::RESTORE_CUT_SHORT,
                };
                let mut warning = Warning::new(code, notice.message);
                warning.path = notice.path;
                push(events, kind::WARNING, &warning);
            }
            Ok(())
        });
    }

    /// Say once what is not recorded; the work goes on. May block.
    pub(crate) fn not_recorded(&self, why: &str) {
        if !self.recorder.said.lock().insert(why.to_string()) {
            return;
        }
        let warning = Warning::new(
            warning_code::CHANGE_RECORDING_STOPPED,
            format!("what the session changes is not recorded: {why}"),
        );
        let _ = self.commit::<_, UiError>(|_, events| {
            push(events, kind::WARNING, &warning);
            Ok(())
        });
    }

    /// Say what a call brought up: notices, and folders nothing is recorded in. May block.
    pub(crate) fn tell_of(&self, tracker: &ChangeTracker) {
        let mut notices = tracker.take_notices();
        for (path, why) in tracker
            .recording()
            .map(|now| now.unwatched)
            .unwrap_or_default()
        {
            if why.word == RecordReason::Ignored {
                continue;
            }
            let path = changes::shown(&path);
            if self.recorder.said.lock().insert(format!("{path}: {why}")) {
                notices.push(Notice {
                    code: NoticeCode::CheckpointFilesPartial,
                    message: format!("what commands change there is not recorded: {why}"),
                    path: Some(path),
                });
            }
        }
        self.tell(notices);
    }

    /// A session was loaded: end what its last process left half done, and say what is lost.
    pub(super) async fn recover_changes(self: &Arc<Self>) {
        let session = self.clone();
        let _ = blocking(move || {
            session.recover_now();
            Ok(())
        })
        .await;
    }

    fn recover_now(&self) {
        if !changes::has_record(&self.host.store, &self.id) {
            return;
        }
        match self.tracker() {
            Ok(tracker) => {
                let recovered = tracker.recover();
                self.tell(tracker.take_notices());
                // a process that ended between the two commits of a clear left the size there was
                let bytes = tracker.files_bytes();
                if self.state.lock().checkpoint_files.bytes != bytes {
                    let _ = self.commit::<_, UiError>(|state, _| {
                        state.checkpoint_files.bytes = bytes;
                        Ok(())
                    });
                }
                if let Err(why) = recovered {
                    self.not_recorded(&why);
                }
            }
            Err(why) => self.not_recorded(&why),
        }
    }

    /// Record what the calls did until now, and nothing after it.
    pub(super) async fn close_record(&self) {
        let Some(session) = self.weak.upgrade() else {
            return;
        };
        let _ = blocking(move || {
            session.close_record_now();
            Ok(())
        })
        .await;
    }

    fn close_record_now(&self) {
        // held: nobody opens the record of a session that is closing
        let open = self.recorder.tracker.lock();
        if let Some(tracker) = open.as_ref() {
            if !self.jobs_run() {
                let _ = tracker.background_ended();
            }
            if let Err(why) = tracker.close() {
                super::report(format_args!("the changed files of {}: {why}", self.id));
            }
        }
    }

    // ----- a turn -----

    /// The checkpoint of a turn that is about to start, by the agent it runs with. Without a
    /// record the turn starts all the same, and that is said.
    pub(super) fn prepare_checkpoint(
        self: &Arc<Self>,
        agent: &Built,
    ) -> impl std::future::Future<Output = Option<TurnCheckpoint>> + Send + 'static {
        let agent = agent.as_ref().ok().and_then(|agent| agent.as_ref().ok());
        // where the agent's own file tools work
        let mut workspaces: Vec<PathBuf> = Vec::new();
        for tool in agent.iter().flat_map(|agent| &agent.tools) {
            if let Some(folder) = tool.workspace() {
                if !workspaces.contains(&folder) {
                    workspaces.push(folder);
                }
            }
        }
        let masker = self.redactor.clone();
        let session = self.clone();
        let prepared = blocking(move || {
            session.recorder.workspaces.lock().clone_from(&workspaces);
            let prepare = || {
                let tracker = session.tracker()?;
                let folders = session.recorded_folders(&workspaces);
                if let Err(why) = tracker.set_folders(&folders) {
                    // with the folders of before
                    session.not_recorded(&why);
                }
                tracker.set_workspaces(&workspaces)?;
                tracker.prepare_turn()
            };
            let prepared = prepare().or_else(|why| {
                session.not_recorded(&why);
                // `/undo` must not take this turn for a part of the one before
                let apart = !matches!(session.factory().files(), super::SessionFiles::Machine);
                let reason = match apart && session.recorded_folders(&workspaces).is_empty() {
                    true => RecordReason::Sandbox,
                    false => RecordReason::Interrupted,
                };
                Prepared::without_files(&session.host.store, &session.id, reason)
            });
            Ok(prepared.ok())
        });
        async move {
            let prepared = prepared.await.ok().flatten()?;
            Some(TurnCheckpoint { prepared, masker })
        }
    }

    /// The checkpoint is written: what the session does now belongs to it.
    pub(super) async fn checkpoint_begun(self: &Arc<Self>, checkpoint: Option<&TurnCheckpoint>) {
        let Some(number) = checkpoint.map(TurnCheckpoint::number) else {
            return;
        };
        let session = self.clone();
        let _ = blocking(move || {
            let begun = session.tracker().and_then(|tracker| tracker.begun(number));
            begun.map_err(broken)
        })
        .await;
    }

    /// What the turn that ends changed, for the commit that ends it.
    pub(super) async fn files_changed(self: &Arc<Self>, turn_id: &str) -> Option<TurnFiles> {
        let session = self.clone();
        let turn_id = turn_id.to_string();
        let found = blocking(move || {
            let tracker = session.tracker().map_err(broken)?;
            let number = tracker.checkpoint_of(&turn_id).map_err(broken)?;
            let Some(number) = number else {
                return Ok(None);
            };
            let found = tracker.changed_files(number);
            if let Err(why) = &found {
                session.not_recorded(why);
            }
            session.tell_of(&tracker);
            let mut files = found.unwrap_or_default();
            let truncated = files.len() > limits::CHANGED_FILES;
            files.truncate(limits::CHANGED_FILES);
            let files: Vec<FileChange> = files
                .into_iter()
                .map(|file| FileChange {
                    path: file.path,
                    status: status(file.status),
                    attribution: file.attribution,
                })
                .collect();
            Ok(Some(TurnFiles {
                event: (!files.is_empty()).then_some(FilesChanged {
                    turn_id,
                    files,
                    truncated,
                }),
                bytes: tracker.files_bytes(),
            }))
        });
        found.await.ok().flatten()
    }

    // ----- a call -----

    /// Open the change record of a call that is about to run. Without one it runs all the same,
    /// and that is said.
    pub(super) async fn open_change(&self, call: &GatedCall<'_>) -> Option<CallChange> {
        if call.rule.read_only {
            return None;
        }
        let session = self.weak.upgrade()?;
        let file = call.file.clone();
        let id = call.id.to_string();
        // the listing of the workspace ends with the turn that is cancelled
        let cancel = session.turn_cancel().unwrap_or_default();
        let open = blocking(move || {
            let call_id = Some(id.as_str()).filter(|id| !id.is_empty());
            let open = session.tracker().and_then(|tracker| match file {
                Some(file) => tracker
                    .watch_file_until(&file, call_id, cancel)
                    .map(CallChange::File),
                None => tracker
                    .begin_command_until(call_id, cancel)
                    .map(CallChange::Command),
            });
            if let Err(why) = &open {
                session.not_recorded(why);
            }
            Ok(open.ok())
        });
        open.await.ok().flatten()
    }

    /// Close the change record of a call that ended.
    pub(super) async fn close_change(&self, change: Option<CallChange>) {
        let (Some(change), Some(session)) = (change, self.weak.upgrade()) else {
            return;
        };
        let _ = blocking(move || {
            let done = match change {
                CallChange::File(watch) => watch.finish(),
                CallChange::Command(watch) => watch.finish(session.jobs_run()),
            };
            if let Err(why) = done {
                session.not_recorded(&why);
            }
            Ok(())
        })
        .await;
    }

    /// A background job ended: after the last one, what changes is not the session's any more.
    pub(super) fn job_ended(&self) {
        let Some(session) = self.weak.upgrade() else {
            return;
        };
        self.runtime.spawn_blocking(move || {
            let tracker = session.recorder.tracker.lock().clone();
            if let Some(tracker) = tracker.filter(|_| !session.jobs_run()) {
                let _ = tracker.background_ended();
                #[cfg(test)]
                session.recorder.jobs_over.notify_one();
            }
        });
    }

    // ----- the operations -----

    async fn with_tracker<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Arc<Self>, &ChangeTracker) -> Result<T, UiError> + Send + 'static,
    ) -> Result<T, UiError> {
        self.refuse_closed()?;
        let session = self.clone();
        blocking(move || {
            let tracker = session.tracker().map_err(broken)?;
            work(&session, &tracker)
        })
        .await
    }

    pub(super) async fn list_checkpoints(self: &Arc<Self>) -> Result<Checkpoints, UiError> {
        self.with_tracker(|session, tracker| {
            let (files, reason) = recorded_now(&tracker.recording().map_err(broken)?);
            let undone = session.undone();
            let rows = tracker.checkpoints().map_err(broken)?.into_iter();
            let rows = rows.filter(|row| !hides(&undone, row.row.before_sequence));
            Ok(Checkpoints {
                files,
                reason,
                files_bytes: tracker.files_bytes(),
                checkpoints: rows.rev().map(listed).collect(),
            })
        })
        .await
    }

    pub(super) async fn preview_restore(
        self: &Arc<Self>,
        id: &str,
        request: PreviewRequest,
    ) -> Result<CheckpointPreview, UiError> {
        let id = id.to_string();
        self.with_tracker(move |session, tracker| {
            let target = Target::find(session, tracker, &id, request.restore, request.paths)?;
            let mut files = Vec::new();
            let mut notes = Vec::new();
            if request.restore != RestoreScope::Conversation {
                let selection = Selection {
                    paths: target.paths.clone(),
                    include_command_changes: false,
                };
                let plan = tracker.preview(target.row.id, &selection).map_err(broken)?;
                files.extend(plan.files.into_iter().map(previewed));
                notes.extend(plan.notes.iter().map(|note| session.redactor.mask(note)));
            }
            let conversation = if request.restore == RestoreScope::Files {
                None
            } else {
                let turns = session.turns_since(target.row.row.before_sequence, u64::MAX)?;
                Some(PreviewedConversation {
                    turns,
                    from_sequence: target.row.row.before_sequence,
                })
            };
            Ok(CheckpointPreview {
                checkpoint_id: id,
                restore: request.restore,
                files,
                conversation,
                jobs_running: session.jobs_run(),
                notes,
            })
        })
        .await
    }

    pub(super) async fn restore(
        self: &Arc<Self>,
        id: &str,
        request: RestoreRequest,
    ) -> Result<CheckpointRestored, UiError> {
        let id = id.to_string();
        // on a task of its own: a caller that stops waiting does not cut it short
        self.alone(move |session, tracker| {
            let files = request.restore != RestoreScope::Conversation;
            let done = session.restore_now(tracker, id, request, None, &mut FileStep::default());
            // a settings file or a hook's program may be another one now, also after a restore that failed half way:
            // the trust of its folder is checked again. A file that cannot be read is said when a turn needs it.
            if files {
                let _ = session.read_settings();
            }
            done
        })
        .await
    }

    pub(super) async fn clear_copies(
        self: &Arc<Self>,
        through: Option<&str>,
    ) -> Result<CheckpointFilesCleared, UiError> {
        let through = through.map(|id| Ok::<_, UiError>((number(id)?, id.to_string())));
        let through = through.transpose()?;
        self.alone(move |session, tracker| {
            let rows = tracker.checkpoints().map_err(broken)?;
            if let Some((_, id)) = &through {
                shown_checkpoint(session, tracker, id)?;
            }
            if rows.iter().any(|row| row.open.is_some()) {
                return Err(UiError::invalid_request(
                    "a restore of this session was cut short: restore the same checkpoint again to finish it, before its file copies are removed",
                ));
            }
            let cleared = tracker
                .clear_files(through.map(|(number, _)| number), &mut |row| {
                    let done = session.commit::<_, UiError>(|state, _| {
                        state.checkpoint_writes.0.push(row);
                        Ok(())
                    });
                    done.map(drop).map_err(Fault::Session)
                })
                .map_err(broken)?;
            // told when it is known what is gone: a copy another program holds open stays for now
            let event = CheckpointsChanged {
                cleared_through: count(cleared.through),
                freed_bytes: cleared.freed_bytes,
            };
            let kept = tracker.files_bytes();
            session.commit::<_, UiError>(|state, events| {
                state.checkpoint_files.bytes = kept;
                state.checkpoint_files.notice_sent = false;
                push(events, kind::CHECKPOINTS_CHANGED, &event);
                Ok(())
            })?;
            Ok(CheckpointFilesCleared {
                checkpoints_cleared: cleared.checkpoints_cleared as u64,
                freed_bytes: cleared.freed_bytes,
            })
        })
        .await
    }

    pub(super) async fn list_changes(
        self: &Arc<Self>,
        request: ChangesRequest,
    ) -> Result<SessionChanges, UiError> {
        self.with_tracker(move |session, tracker| {
            let since = request.checkpoint_id.as_deref().map(number).transpose()?;
            let created_ms = match &request.checkpoint_id {
                Some(id) => shown_checkpoint(session, tracker, id)?.created_ms,
                None => {
                    let summary = session.host.store.summary(&session.id);
                    let summary = summary.map_err(super::ui_store_error)?;
                    let gone = || UiError::session_not_found(&session.id);
                    summary.ok_or_else(gone)?.created_ms
                }
            };
            let asked = Asked {
                files: LISTED_FILES,
                diff: request.diff,
            };
            let found = tracker.changes(since, asked).map_err(broken)?;
            let mut not_recorded = found.not_recorded;
            // of a command it is not known in which folder; without one nothing is recorded, which
            // the list of checkpoints says
            if let Some(folder) = tracker.first_folder().map_err(broken)? {
                let unknown = found.unknown.into_iter();
                not_recorded.extend(unknown.map(|why| (folder.clone(), why)));
            }
            let mut gaps: Vec<PathReason> = Vec::new();
            for (path, why) in not_recorded {
                let gap = PathReason {
                    path,
                    reason: why.word,
                };
                if !gaps.contains(&gap) {
                    gaps.push(gap);
                }
            }
            Ok(SessionChanges {
                since: ChangesSince {
                    checkpoint_id: request.checkpoint_id,
                    created_at: rfc3339(created_ms),
                },
                files: found
                    .files
                    .into_iter()
                    .map(|file| changed(file, request.diff))
                    .collect(),
                not_recorded: gaps,
                truncated: found.truncated,
            })
        })
        .await
    }

    /// Whether a background job of the session runs.
    pub(crate) fn jobs_run(&self) -> bool {
        self.jobs().iter().any(|job| job.state != "exited")
    }

    /// Held by work on files or copies that cannot be stopped half way. A close waits for it however
    /// long it takes: what follows a close (the next load, a delete) takes a restore that has not
    /// ended for one that was cut short, and moves the files it is working with. Work that has not
    /// begun when the session closes is refused. May block.
    fn whole(&self) -> Result<parking_lot::MutexGuard<'_, ()>, UiError> {
        let whole = self.recorder.whole.lock();
        self.refuse_closed()?;
        Ok(whole)
    }

    /// For a close, once the session refuses new work: wait until the work of [`Self::whole`] that
    /// runs has ended. Whether there was any.
    pub(super) async fn whole_ended(&self) -> bool {
        if self.recorder.whole.try_lock().is_some() {
            return false;
        }
        #[cfg(test)]
        self.control_at("waits for files");
        let whole = self.recorder.whole.clone();
        let _ = blocking(move || {
            drop(whole.lock());
            Ok(())
        })
        .await;
        true
    }

    /// Run `work` in the turn slot, so that no turn runs meanwhile, to its end whoever waits.
    async fn alone<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Arc<Self>, &ChangeTracker) -> Result<T, UiError> + Send + 'static,
    ) -> Result<T, UiError> {
        self.refuse_closed()?;
        let slot = {
            let mut active = self.active.lock();
            if active.is_some() {
                return Err(UiError::turn_running());
            }
            let (turn, slot) = ActiveTurn::new(CancellationToken::new());
            *active = Some(turn);
            slot
        };
        let held = Held {
            session: self.clone(),
            slot,
        };
        let life = self.host.life.upgrade();
        let work = async move {
            let _life = life;
            let work = |session: &Arc<Self>, tracker: &ChangeTracker| {
                let _whole = session.whole()?;
                work(session, tracker)
            };
            let done = held.session.with_tracker(work).await;
            drop(held);
            done
        };
        super::detached(work)
            .await
            .unwrap_or_else(|| Err(super::shutting_down()))
    }

    /// The turns from `first` until before `end` that the conversation shows.
    fn turns_since(&self, first: u64, end: u64) -> Result<u64, UiError> {
        let undone = self.undone();
        let starts = self.host.store.read(|conn| {
            conn.prepare(
                "SELECT sequence FROM ui_events WHERE session_id=?1 AND kind=?2 AND sequence>=?3",
            )?
            .query_map(
                rusqlite::params![self.id, kind::TURN_START, first as i64],
                |row| row.get::<_, i64>(0),
            )?
            .collect::<rusqlite::Result<Vec<i64>>>()
        });
        let starts = starts.map_err(|error| unreadable(&error))?;
        let shown = |sequence: &u64| *sequence < end && !hides(&undone, *sequence);
        Ok(starts.into_iter().map(count).filter(shown).count() as u64)
    }

    /// The conversation a checkpoint stands behind.
    fn conversation_at(&self, (epoch, length): (i64, usize)) -> Result<Vec<Arc<Value>>, UiError> {
        let texts = self.host.store.read(|conn| {
            conn.prepare(
                "SELECT message_json FROM ui_history WHERE session_id=?1 AND epoch=?2 AND position>=0 AND position<?3 ORDER BY position",
            )?
            .query_map(
                rusqlite::params![self.id, epoch, length as i64],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<String>>>()
        });
        let texts = texts.map_err(|error| unreadable(&error))?;
        let messages: Result<Vec<Arc<Value>>, _> = texts
            .iter()
            .map(|text| serde_json::from_str(text))
            .collect();
        let messages = messages.map_err(|error| unreadable(&error))?;
        if messages.len() != length {
            return Err(unreadable(
                &"the conversation of the checkpoint is not whole",
            ));
        }
        Ok(messages)
    }

    /// Write the checkpoint of a restore, with its event. The sequence of its event.
    ///
    /// `command`: the first event of the command turn that restores. What undoes the restore hides that turn too:
    /// left shown, it would have no answer.
    fn add_restore(
        &self,
        mut row: NewCheckpoint,
        recording: &Recording,
        command: Option<u64>,
    ) -> Result<u64, UiError> {
        let (files, reason) = recorded_now(recording);
        let event = CheckpointCreated {
            checkpoint_id: checkpoint_id(row.seq),
            number: count(row.seq),
            source: CheckpointSource::Restore,
            turn_id: None,
            files,
            reason,
            not_recorded: Vec::new(),
        };
        let (_, events) = self.commit::<_, UiError>(|state, events| {
            // no waiting message starts on files and a conversation the user is taking back
            state.queue.hold(HoldReason::Restored);
            Before::of(state).fill(&mut row);
            push(events, kind::CHECKPOINT_CREATED, &event);
            row.starts_at = command;
            state
                .checkpoint_writes
                .0
                .push(CheckpointWrite::Add(Box::new(row)));
            Ok(())
        })?;
        Ok(events[0].sequence)
    }

    /// The id of the latest turn before the event `end` that the conversation shows and that is
    /// no command of the session.
    fn latest_turn(&self, end: u64) -> Result<Option<String>, UiError> {
        let undone = self.undone();
        let latest = self.host.store.read(|conn| {
            let mut statement = conn.prepare(
                "SELECT sequence, json_extract(payload_json,'$.turn_id'), json_extract(payload_json,'$.source'), json_extract(payload_json,'$.command') FROM ui_events WHERE session_id=?1 AND kind=?2 AND sequence<?3 ORDER BY sequence DESC",
            )?;
            let mut rows =
                statement.query(rusqlite::params![self.id, kind::TURN_START, end as i64])?;
            while let Some(row) = rows.next()? {
                let source: Option<String> = row.get(2)?;
                let command: Option<String> = row.get(3)?;
                // a skill is a prompt for the model
                let built_in = source.as_deref() == Some(TurnSource::Command.as_str())
                    && command.is_some_and(|name| super::commands::is_built_in(&name));
                if !built_in && !hides(&undone, count(row.get(0)?)) {
                    return row.get(1);
                }
            }
            Ok(None)
        });
        latest.map_err(|error| unreadable(&error))
    }

    /// Go back to before the latest turn the conversation shows, files and conversation, from a
    /// turn that holds the slot already and starts with the event `from`, which stays shown.
    /// Where that turn's files were not recorded the conversation goes back alone, and the notes
    /// say so. After an error nothing was changed.
    pub(super) async fn undo_latest(self: &Arc<Self>, from: u64) -> Result<Undone, UiError> {
        self.with_tracker(move |session, tracker| {
            let _whole = session.whole()?;
            let undone = session.undone();
            let Some(turn) = session.latest_turn(from)? else {
                return Ok(Undone::Nothing);
            };
            let rows = tracker.checkpoints().map_err(broken)?.into_iter();
            let latest = rows.rev().find(|row| {
                matches!(row.kind, CheckpointKind::Turn) && !hides(&undone, row.row.before_sequence)
            });
            // else it is the checkpoint of an earlier turn, and two would go back
            let latest = latest.filter(|row| row.turn_id.as_ref() == Some(&turn));
            let latest = latest.ok_or_else(|| {
                UiError::invalid_request("the latest turn has no checkpoint to go back to")
            })?;
            let unrecorded = latest.row.unavailable();
            let request = RestoreRequest {
                restore: match unrecorded {
                    None => RestoreScope::Both,
                    Some(_) => RestoreScope::Conversation,
                },
                include_command_changes: unrecorded.is_none(),
                paths: None,
            };
            let id = checkpoint_id(latest.id);
            let files = request.restore != RestoreScope::Conversation;
            let mut step = FileStep::default();
            let done = session.restore_now(tracker, id, request, Some(from), &mut step);
            // as after a restore a client asks for
            if files {
                let _ = session.read_settings();
            }
            let mut done = match done {
                Ok(done) => done,
                Err(why) if step.began => return Ok(Undone::Unfinished(why)),
                Err(why) => return Err(why),
            };
            if let Some(why) = unrecorded {
                let why = why.as_str().replace('_', " ");
                done.notes.push(format!(
                    "The files of that turn were not recorded ({why}): they are as it left them."
                ));
            }
            if session.jobs_run() {
                let job = "A background job still runs: what it changes is not taken back.";
                done.notes.push(job.into());
            }
            Ok(Undone::Back {
                done: Box::new(done),
                during_command: step.during_command,
            })
        })
        .await
    }

    /// The restore, in the turn slot. May block.
    fn restore_now(
        &self,
        tracker: &ChangeTracker,
        id: String,
        request: RestoreRequest,
        // the conversation goes back to before this event, not to before the restore's own
        until: Option<u64>,
        step: &mut FileStep,
    ) -> Result<CheckpointRestored, UiError> {
        let scope = request.restore;
        let target = Target::find(self, tracker, &id, scope, request.paths)?;
        let row = &target.row;
        // read first: nothing has changed when it cannot be
        let conversation = if scope == RestoreScope::Files {
            None
        } else {
            let prompt = tracker.prompt(row.id).map_err(broken)?;
            Some((self.conversation_at(row.row.history)?, prompt))
        };
        // the checkpoint that undoes this restore, and the sequence of its event
        let mut undo: Option<(i64, u64)> = None;
        let mut files = None;
        let mut head_moved = false;
        let mut notes = Vec::new();
        let mut writes = Vec::new();
        if scope != RestoreScope::Conversation {
            let recording = tracker.recording().map_err(broken)?;
            let selection = Selection {
                paths: target.paths.clone(),
                include_command_changes: request.include_command_changes,
            };
            let mut end = |given_up: Vec<GivenUp>, writes: Vec<CheckpointWrite>| {
                let done = self.commit::<_, UiError>(|state, events| {
                    end_given_up(&given_up, &self.redactor, state);
                    say_given_up(&given_up, events);
                    state.checkpoint_writes.0.extend(writes);
                    Ok(())
                });
                done.map(drop).map_err(Fault::Session)
            };
            // one that was cut short may have changed files before
            let rows = tracker.checkpoints().map_err(broken)?;
            let mut open = rows.iter().filter_map(|row| row.open.as_ref());
            step.began = open.any(|mark| mark.to == row.id);
            let mut add = |row: NewCheckpoint| {
                let seq = row.seq;
                let first = self
                    .add_restore(row, &recording, until)
                    .map_err(Fault::Session)?;
                undo = Some((seq, first));
                step.began = true;
                Ok(())
            };
            let done = tracker
                .restore_files(
                    row.id,
                    &selection,
                    &mut Restoring {
                        scope,
                        end: &mut end,
                        add: &mut add,
                    },
                )
                .map_err(broken)?;
            writes = done.writes;
            head_moved = done.report.head_moved;
            notes.extend(
                done.report
                    .notes
                    .iter()
                    .map(|note| self.redactor.mask(note)),
            );
            if let (None, Some(seq)) = (undo, done.report.checkpoint) {
                // of the restore that went on
                let rows = tracker.checkpoints().map_err(broken)?;
                let found = rows.iter().find(|row| row.id == seq);
                undo = found.map(|found| (seq, found.row.before_sequence));
            }
            step.during_command = during_command(&done.report);
            files = Some(restored(done.report));
        }
        if undo.is_none() {
            let row = tracker.next_restore(row.id, scope).map_err(broken)?;
            let recording = tracker.recording().map_err(broken)?;
            let seq = row.seq;
            let first = self.add_restore(row, &recording, until)?;
            tracker.begun(seq).map_err(broken)?;
            undo = Some((seq, first));
        }
        let (undo, end) = undo.unwrap_or_default();
        // what undoes it stays shown, also when an earlier `/undo` made it
        let end = until.map_or(end, |until| until.min(end));
        let from = row.row.before_sequence;
        let mut hidden = row.row.undone.clone();
        if from < end {
            hidden.push((from, end - 1));
        }
        let conversation = match conversation {
            None => None,
            Some((history, prompt)) => {
                let turns = self.turns_since(from, end)?;
                let said = RestoredConversation {
                    turns,
                    from_sequence: from,
                    hidden: hidden.clone(),
                    prompt,
                };
                Some((history, said))
            }
        };
        let answer = CheckpointRestored {
            checkpoint_id: id,
            restore: scope,
            undo_checkpoint_id: checkpoint_id(undo),
            files,
            conversation: conversation.as_ref().map(|(_, said)| said.clone()),
            head_moved,
            notes,
        };
        let went_back: HashSet<String> = (answer.files.iter())
            .flat_map(|files| files.restored.iter().chain(&files.deleted))
            .map(|path| self.redactor.mask(path))
            .collect();
        // a conversation that goes back has not been told of what went back since
        let mut told = Vec::new();
        if scope != RestoreScope::Files {
            for later in tracker.checkpoints().map_err(broken)? {
                if later.id > row.id && later.id < undo {
                    told.extend(later.row.files.restored);
                }
            }
        }
        let bytes = tracker.files_bytes();
        let restores_conversation = conversation.is_some();
        self.commit::<_, UiError>(|state, events| {
            if let Some((history, _)) = conversation {
                if state.history != history {
                    state.rewrite_history(history);
                    // what it takes is not known before the next model call
                    let meter = super::meter::Meter {
                        used: None,
                        ..state.meter()
                    };
                    state.set_meter(meter);
                }
                state.undone = hidden;
            }
            to_tell(&mut state.restored_files, told);
            match scope {
                RestoreScope::Files => to_tell(&mut state.restored_files, went_back),
                RestoreScope::Both => state
                    .restored_files
                    .retain(|path| !went_back.contains(path)),
                RestoreScope::Conversation => {}
            }
            if scope != RestoreScope::Files {
                to_tell(&mut state.restored_files, row.row.files.restored.clone());
            }
            // one sent while the restore ran waits too
            state.queue.hold(HoldReason::Restored);
            state.checkpoint_files.bytes = bytes;
            state.checkpoint_writes.0.extend(writes);
            say_restored(answer.clone(), events);
            Ok(())
        })?;
        if restores_conversation {
            self.say_sandbox_again_if_hidden(from, end);
            self.meter.compacted(0);
        }
        self.tell(tracker.take_notices());
        Ok(answer)
    }
}

/// What became of an `/undo`.
pub(super) enum Undone {
    /// There is no turn to go back to.
    Nothing,
    /// It failed when files had gone back, or may have: the same again finishes it.
    Unfinished(UiError),
    Back {
        done: Box<CheckpointRestored>,
        /// Of the files that went back, those that changed during a command: by the command, or
        /// by the user meanwhile.
        during_command: HashSet<String>,
    },
}

/// How far a restore got with the files.
#[derive(Default)]
struct FileStep {
    /// From here on files may have changed.
    began: bool,
    during_command: HashSet<String>,
}

/// See [`Session::files_changed`].
pub(super) struct TurnFiles {
    event: Option<FilesChanged>,
    bytes: u64,
}

impl TurnFiles {
    /// Add it to the commit that ends the turn.
    pub(super) fn record(&self, state: &mut SessionState, events: &mut Events) {
        state.checkpoint_files.bytes = self.bytes;
        if let Some(event) = &self.event {
            push(events, kind::FILES_CHANGED, event);
        }
    }
}

/// What a restore goes back to.
struct Target {
    row: Recorded,
    /// The files that were named.
    paths: Option<Vec<PathBuf>>,
}

impl Target {
    fn find(
        session: &Session,
        tracker: &ChangeTracker,
        id: &str,
        scope: RestoreScope,
        paths: Option<Vec<String>>,
    ) -> Result<Self, UiError> {
        let row = shown_checkpoint(session, tracker, id)?;
        let seq = row.id;
        if scope != RestoreScope::Files && row.row.history.0 == changes::NO_CONVERSATION {
            return Err(no_conversation(id));
        }
        if scope == RestoreScope::Conversation {
            if paths.is_some() {
                return Err(UiError::invalid_argument(
                    "`paths` names files, which a restore of the conversation leaves alone",
                ));
            }
            return Ok(Self { row, paths: None });
        }
        if let Some(reason) = row.row.unavailable() {
            return Err(UiError::unavailable(
                reason.as_str(),
                format!(
                    "the files of checkpoint '{id}' cannot be restored ({})",
                    reason.as_str()
                ),
            ));
        }
        let paths = match paths {
            None => None,
            Some(paths) if paths.is_empty() => {
                return Err(UiError::invalid_argument("`paths` names no file"));
            }
            Some(paths) => {
                let folder = session.cwd().map(PathBuf::from).unwrap_or_default();
                let named: Vec<PathBuf> = paths.iter().map(|path| folder.join(path)).collect();
                if let Some(path) = named.iter().find(|path| !path.is_absolute()) {
                    return Err(UiError::invalid_argument(format!(
                        "`paths`: {} is not an absolute path",
                        path.display()
                    )));
                }
                if let Some(path) = tracker.not_changed(seq, &named).map_err(broken)? {
                    return Err(UiError::invalid_argument(format!(
                        "`paths`: the session did not change {} after checkpoint '{id}'",
                        path.display()
                    )));
                }
                Some(named)
            }
        };
        Ok(Self { row, paths })
    }
}

fn listed(row: Recorded) -> Checkpoint {
    let gaps = row.unwatched.iter().map(|(_, why)| why);
    let (files, reason) = recorded(row.unavailable, row.unknown.iter().chain(gaps));
    Checkpoint {
        checkpoint_id: checkpoint_id(row.id),
        number: count(row.id),
        source: match row.kind {
            CheckpointKind::Turn => CheckpointSource::Turn,
            CheckpointKind::Restore { .. } => CheckpointSource::Restore,
        },
        turn_id: row.turn_id,
        created_at: rfc3339(row.created_ms),
        prompt_preview: row.row.files.preview,
        changed_files: row.files as u64,
        files,
        reason,
        restore_incomplete: row.open.map(|mark| IncompleteRestore {
            checkpoint_id: checkpoint_id(mark.to),
            restore: mark.scope,
            include_command_changes: mark.include_command_changes,
            paths: row.incomplete,
        }),
        interrupted: row.interrupted,
    }
}

fn previewed(file: changes::PlannedFile) -> PreviewedFile {
    let (state, reason) = match &file.decision {
        Decision::Restore => (RestoreReadiness::Ready, None),
        Decision::Leave { .. } => (RestoreReadiness::Uncertain, None),
        Decision::Conflict { .. } => (RestoreReadiness::Conflict, None),
        Decision::Unavailable { reason } => (RestoreReadiness::NotRecorded, Some(reason.word)),
        Decision::Blocked { reason } => (RestoreReadiness::Conflict, Some(reason.word)),
    };
    PreviewedFile {
        path: whole(file.folder.as_deref(), &file.path),
        folder: file.folder.unwrap_or_default(),
        action: match file.action {
            Action::Rewrite => RestoreAction::Restore,
            Action::Recreate => RestoreAction::Recreate,
            Action::Remove => RestoreAction::Delete,
            Action::Keep => RestoreAction::None,
        },
        state,
        reason,
    }
}

/// The files that went back and that changed during a command.
fn during_command(report: &Report) -> HashSet<String> {
    let files = report.files.iter().filter(|file| {
        file.certainty == Certainty::DuringCommand
            && !matches!(file.outcome, Outcome::NotRestored { .. })
    });
    files
        .map(|file| whole(file.folder.as_deref(), &file.path))
        .collect()
}

fn restored(report: Report) -> RestoredFiles {
    let mut files = no_files();
    for file in report.files {
        let path = whole(file.folder.as_deref(), &file.path);
        let leave = |reason| LeftPath {
            path: path.clone(),
            reason,
        };
        match file.outcome {
            Outcome::Restored if file.absent => files.deleted.push(path),
            Outcome::Restored => files.restored.push(path),
            Outcome::Removed => files.deleted.push(path),
            Outcome::NotRestored { why } => match why {
                Decision::Blocked { reason } => files.failed.push(PathReason {
                    path,
                    reason: reason.word,
                }),
                Decision::Unavailable { reason } => files.left.push(leave(left(reason.word))),
                Decision::Conflict { .. } => files.left.push(leave(LeftReason::Conflict)),
                Decision::Leave { .. } | Decision::Restore => {
                    files.left.push(leave(LeftReason::Uncertain));
                }
            },
        }
    }
    counted(files)
}

fn changed(file: changes::ChangedFile, diff: bool) -> ChangedFile {
    let omitted = file
        .omitted
        .as_ref()
        .filter(|_| diff && file.diff.is_none());
    ChangedFile {
        path: whole(file.folder.as_deref(), &file.path),
        folder: file.folder.unwrap_or_default(),
        status: status(file.status),
        attribution: file.attribution,
        certain: file.certainty == Certainty::Certain && file.attribution == Attribution::Tool,
        current: !file.changed_since,
        binary: file.binary,
        additions: file.added.map(|lines| lines as u64),
        deletions: file.removed.map(|lines| lines as u64),
        diff_omitted: if diff && file.binary {
            Some(DiffOmitted::Binary)
        } else {
            omitted.map(|why| match why.word {
                RecordReason::TooLarge | RecordReason::TooSlow | RecordReason::TooManyFiles => {
                    DiffOmitted::TooLarge
                }
                RecordReason::Secret => DiffOmitted::Secret,
                RecordReason::DiskFull => DiffOmitted::DiskFull,
                RecordReason::Damaged => DiffOmitted::Damaged,
                RecordReason::Cleared | RecordReason::Forked => DiffOmitted::Cleared,
                _ => DiffOmitted::Unreadable,
            })
        },
        masked: file.masked,
        diff: file.diff.filter(|_| diff && !file.binary),
    }
}

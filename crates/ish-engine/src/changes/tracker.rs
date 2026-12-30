//! The tracker of one session: what its calls changed, call by call.

use super::diff::FileStatus;
use super::journal::{
    self, now_ms, Change, CheckpointRow, CheckpointWrite, FilesMark, Journal, NewCheckpoint,
    RestoreMark, Unwatched,
};
use super::objects::{hash, Notice, Objects, DISK_FULL};
use super::reasons::{Fault, Why};
use super::restore::{chains, give_up, Chain, GivenUp};
use super::scan::{look, scan, Entry, Keep, Scan, Seen, Stop, View, TOO_SLOW};
use super::spot::Spot;
use super::{git, paths, ContentId, Limits, Source, State};
use crate::session::store::{CloseWaits, SessionStore};
use ish_data_plane::events::{Attribution, RecordReason};
use parking_lot::{Mutex, MutexGuard};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// What made a checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckpointKind {
    /// A turn: going back to it undoes the turn and all later ones.
    Turn,
    /// A restore to checkpoint `to`: going back to it undoes the restore.
    Restore { to: i64 },
}

/// What [`ChangeTracker::clear_checkpoint_files`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    /// The last checkpoint without copies.
    pub through: i64,
    pub checkpoints_cleared: usize,
    pub freed_bytes: u64,
}

/// One place in a session's journal that its files can go back to.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    /// Counts up within the session, from 1.
    pub id: i64,
    pub kind: CheckpointKind,
    pub turn_id: Option<String>,
    pub created_ms: i64,
    /// How many files were changed from here to the next checkpoint.
    pub files: usize,
    /// The bytes of the copies that were first made for these changes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub files_bytes: u64,
    /// Files that changed from here to the next checkpoint cannot go back. `cleared`: the user had
    /// their copies removed; `forked`: they stayed with the session this one was copied from;
    /// `disk_full`: there was too little space to copy some of them, and the others can.
    pub unavailable: Option<RecordReason>,
    /// Commands whose changes are not known, with the reason.
    pub unknown: Vec<Why>,
    /// What was not watched while its commands ran.
    pub(crate) unwatched: Unwatched,
    /// Of a restore that was cut short: what was asked for. The same restore, run again,
    /// finishes it.
    pub(crate) open: Option<RestoreMark>,
    /// Of a restore that was cut short: the files it did not get to, or that something else wrote
    /// meanwhile.
    pub incomplete: Vec<String>,
    /// Of a restore that was cut short and then given up (another restore or a turn followed):
    /// the files it did not get to, which stay as they were.
    #[cfg_attr(not(test), allow(dead_code))]
    pub interrupted: Vec<String>,
    pub(crate) row: CheckpointRow,
}

/// A turn's checkpoint before it is written.
pub(crate) struct Prepared {
    pub(crate) checkpoint: NewCheckpoint,
    /// What else is to be written with it.
    pub(crate) writes: Vec<CheckpointWrite>,
    /// The restores that end with it, as those writes say.
    pub(crate) given_up: Vec<GivenUp>,
    pub(crate) recording: Recording,
}

impl Prepared {
    /// Of a turn whose files cannot be recorded: the conversation can go back to it alone.
    pub(crate) fn without_files(
        store: &Arc<SessionStore>,
        session: &str,
        reason: RecordReason,
    ) -> Result<Self, Fault> {
        let last = Journal::open(store, session).last_checkpoint()?;
        let unavailable = Some(reason);
        let (seq, workspaces) =
            last.map_or((0, Vec::new()), |last| (last.seq, last.files.workspaces));
        let files = FilesMark {
            unavailable,
            workspaces,
            ..FilesMark::default()
        };
        Ok(Self {
            checkpoint: NewCheckpoint::new(seq + 1, files, None),
            writes: Vec::new(),
            given_up: Vec::new(),
            recording: Recording {
                unavailable,
                unwatched: Unwatched::default(),
                disk_full: false,
            },
        })
    }
}

/// One file a turn changed.
pub(crate) struct TurnFile {
    pub(crate) path: String,
    pub(crate) status: FileStatus,
    pub(crate) attribution: Attribution,
}

/// How much of what a session changes can be recorded now.
pub(crate) struct Recording {
    /// Nothing, for this reason.
    pub(crate) unavailable: Option<RecordReason>,
    /// What the latest look at the workspace left out, with the reason.
    pub(crate) unwatched: Unwatched,
    /// There is no space for copies.
    pub(crate) disk_full: bool,
}

struct OpenCommand {
    id: i64,
    checkpoint: i64,
    call_id: Option<String>,
    started_ms: i64,
    /// Cancelled with the call: a scan for it then ends.
    cancel: CancellationToken,
    /// A scan was stopped while it ran, so what it changed is not known.
    lost: Option<Why>,
}

/// What a listing records changes for.
struct During<'a> {
    source: Source,
    checkpoint: i64,
    call_id: Option<&'a str>,
    /// What is newer than this was made since.
    since_ms: i64,
    note: Option<&'a str>,
    /// Ends the listing when it is cancelled.
    cancel: &'a CancellationToken,
}

/// What the journal is told when a command ends.
struct Ran {
    id: i64,
    unknown: Option<Why>,
    background: bool,
    /// The background jobs that ran until it ended are over.
    end_jobs: bool,
}

/// Why an ending was not written down, and what of it is left to write.
type Unended = (Option<Box<Ending>>, Fault);

/// The background jobs a command left running.
struct Background {
    checkpoint: i64,
    call_id: Option<String>,
    since_ms: i64,
}

pub(super) struct Live {
    pub(super) journal: Journal,
    /// Canonical, none inside another.
    folders: Vec<PathBuf>,
    /// The session's files are in a sandbox, but for the folders above.
    apart: bool,
    pub(super) stored_folders: Vec<Vec<u8>>,
    /// Those of them the session's tools name themselves.
    workspaces: Vec<Vec<u8>>,
    pub(super) checkpoint: i64,
    /// The files as the latest scan found them, and as the file tools left them since.
    pub(super) last: Option<Scan>,
    /// The latest scan was stopped: `last` is older than it should be, and what differs from
    /// it is nobody's change.
    stale: bool,
    /// The paths of the view that the journal's copy of it does not have right; `None`: all.
    dirty: Option<HashSet<Vec<u8>>>,
    open: Vec<OpenCommand>,
    background: Option<Background>,
    recovered: bool,
    /// The session closed: nothing is recorded any more.
    closed: bool,
}

/// A file call that was cancelled: what it left is looked at on a thread of its own.
pub(super) struct Cancelled {
    id: i64,
    path: Vec<u8>,
    before: State,
    /// `None`: it changed between the moment it was cancelled and the look.
    pub(super) found: std::sync::mpsc::Receiver<Option<(State, Option<Seen>)>>,
}

/// A call that ended and is not written down yet: its future was dropped, or the journal could
/// not take it.
enum Ending {
    /// `background`: what [`CommandWatch::finish`] was told; `None` when it was not.
    Command { id: i64, background: Option<bool> },
    /// A command whose changes were looked for, and whose end the journal did not take.
    Ran(Ran),
    File {
        id: i64,
        path: Vec<u8>,
        before: State,
        after: State,
        seen: Option<Seen>,
    },
    /// A cancelled file call that had changed nothing when it was cancelled: its work may go on
    /// for a moment.
    Cancelled {
        id: i64,
        path: Vec<u8>,
        before: State,
    },
}

pub(super) struct Inner {
    /// The store file; empty for a store in memory.
    store: Vec<u8>,
    pub(super) objects: Objects,
    pub(super) limits: Limits,
    live: Mutex<Live>,
    ending: Mutex<Vec<Ending>>,
    pub(super) cancelled: Mutex<Vec<Cancelled>>,
    /// Cancelled when the session closes, before its lock is waited for.
    closing: CancellationToken,
}

/// Records what one session changes. Cheap to clone; every clone is the same tracker. The calls
/// read files and run git: call them where blocking is allowed.
#[derive(Clone)]
pub struct ChangeTracker {
    pub(super) inner: Arc<Inner>,
}

pub(crate) const CLOSED: Fault = Fault::Conflict("the session is closed");
/// Of a store in memory.
const NO_COPIES: Why = Why::known(
    RecordReason::FolderMissing,
    "there is no folder for the copies of files",
);
const JOB_RAN: &str = "a background job of the session was running";

/// The session has no checkpoint of this number.
pub(super) fn no_checkpoint(seq: i64) -> Fault {
    let why = format!("the session has no checkpoint {seq}");
    Why::new(RecordReason::Interrupted, why).into()
}

/// The folders to watch: canonical, without repeats and without those inside another.
fn folder_set(folders: &[PathBuf]) -> Result<Vec<PathBuf>, Why> {
    let mut found = BTreeSet::new();
    for folder in folders {
        let real = ish_data_plane::paths::canonicalize(folder).map_err(|error| {
            let what = folder.display().to_string();
            Why::io(&what, &error, RecordReason::FolderMissing)
        })?;
        if !real.is_dir() {
            let why = format!("{} is not a folder", folder.display());
            return Err(Why::new(RecordReason::FolderMissing, why));
        }
        found.insert(real);
    }
    let all: Vec<PathBuf> = found.into_iter().collect();
    Ok(all
        .iter()
        .filter(|folder| {
            !all.iter()
                .any(|other| other != *folder && folder.starts_with(other))
        })
        .cloned()
        .collect())
}

fn not_text(path: &Path) -> Why {
    let why = format!("{}: the path is not valid text", path.display());
    Why::new(RecordReason::SpecialFile, why)
}

fn stored_folders(folders: &[PathBuf]) -> Result<Vec<Vec<u8>>, Why> {
    folders
        .iter()
        .map(|folder| paths::stored(folder).ok_or_else(|| not_text(folder)))
        .collect()
}

impl ChangeTracker {
    /// The tracker of `session`, which changes files in `folders`, with its journal in `store` and
    /// its copies beside it. One process at a time may have a session's tracker open.
    pub fn open(
        store: &Arc<SessionStore>,
        session: &str,
        folders: &[PathBuf],
        limits: Limits,
    ) -> Result<Self, Fault> {
        let folders = folder_set(folders)?;
        let stored_folders = stored_folders(&folders)?;
        let mut journal = Journal::open(store, session);
        journal.folders = stored_folders.clone();
        let checkpoint = journal.last_checkpoint()?.map_or(0, |last| last.seq);
        let copies = store.copies().ok_or(NO_COPIES)?;
        // as the scan names it
        let file = store.path().and_then(|file| {
            let folder = ish_data_plane::paths::canonicalize(file.parent()?).ok()?;
            paths::stored(&folder.join(file.file_name()?))
        });
        Ok(Self {
            inner: Arc::new(Inner {
                store: file.unwrap_or_default(),
                objects: Objects::open(
                    journal::session_folder(&copies, session),
                    limits.warn_bytes,
                    limits.free_bytes,
                ),
                limits,
                live: Mutex::new(Live {
                    journal,
                    apart: false,
                    folders,
                    stored_folders,
                    checkpoint,
                    last: None,
                    stale: false,
                    dirty: None,
                    open: Vec::new(),
                    background: None,
                    recovered: false,
                    closed: false,
                    workspaces: Vec::new(),
                }),
                ending: Mutex::new(Vec::new()),
                cancelled: Mutex::new(Vec::new()),
                closing: CancellationToken::new(),
            }),
        })
    }

    /// The secrets the session knows: a file that holds one is never copied, and what is kept of
    /// the conversation is masked. Set it before the first call is recorded.
    pub fn mask_with(&self, masker: ish_data_plane::redact::Redactor) {
        self.inner.objects.mask_with(masker);
    }

    /// What its writes may wait once the session closes.
    pub(crate) fn waits_as(&self, waits: Arc<CloseWaits>) {
        self.inner.live.lock().journal.waits = Some(waits);
    }

    /// The session's files are in a sandbox: without a folder of this machine in it, that is why none is recorded.
    pub(crate) fn files_are_apart(&self) {
        self.inner.live.lock().apart = true;
    }

    /// What the user should be told and was not told yet: the copies take much space, or the disk
    /// is full. Recording never stops a turn.
    pub fn take_notices(&self) -> Vec<Notice> {
        self.inner.objects.take_notices()
    }

    /// The session's folders changed. Changes recorded in a folder it no longer has stay
    /// recorded; they are not restored while the folder is not among its folders.
    pub fn set_folders(&self, folders: &[PathBuf]) -> Result<(), Fault> {
        let folders = folder_set(folders)?;
        let stored = stored_folders(&folders)?;
        let mut live = self.inner.lock()?;
        if live.folders != folders {
            if !live.open.is_empty() {
                return Err(Fault::Conflict("a command of this session is running"));
            }
            // what the jobs did in the old folders
            self.inner.catch_up(&mut live)?;
            live.folders = folders;
            live.journal.folders.clone_from(&stored);
            live.stored_folders = stored;
            live.last = None;
            live.dirty = None;
        }
        Ok(())
    }

    /// The folders the session's own tools work in, which are among its folders: they are kept
    /// with the next checkpoint.
    pub(crate) fn set_workspaces(&self, folders: &[PathBuf]) -> Result<(), Fault> {
        let stored = folders.iter().filter_map(|folder| paths::stored(folder));
        let stored = stored.collect();
        self.inner.lock()?.workspaces = stored;
        Ok(())
    }

    /// A prompt is about to start a turn: its checkpoint, which the caller writes with the start
    /// of the turn. No file is looked at. [`Self::begun`] says that it was written.
    pub(crate) fn prepare_turn(&self) -> Result<Prepared, Fault> {
        let live = self.inner.lock()?;
        self.inner.objects.turn_starts();
        // a restore that was cut short is not finished once the files change again
        let ended = give_up(&live, None, None)?;
        let seq = live.next_checkpoint()?;
        Ok(Prepared {
            checkpoint: NewCheckpoint::new(seq, live.files_mark(), None),
            writes: ended.now,
            given_up: ended.given_up,
            recording: self.inner.recording(&live)?,
        })
    }

    pub(crate) fn recording(&self) -> Result<Recording, Fault> {
        self.inner.recording(&*self.inner.lock()?)
    }

    /// The files the session changed since checkpoint `since`, by path. No file is read.
    pub(crate) fn changed_files(&self, since: i64) -> Result<Vec<TurnFile>, Fault> {
        let mut live = self.inner.lock()?;
        self.inner.catch_up(&mut live)?;
        let mut chains = chains(live.journal.changes(since)?);
        chains.retain(|chain| !chain.first.same(&chain.last));
        let file = |chain: &Chain| TurnFile {
            path: paths::from_stored(&chain.path).display().to_string(),
            status: chain.status(),
            attribution: chain.attribution(),
        };
        Ok(chains.iter().map(file).collect())
    }

    /// The checkpoint of turn `turn_id`, while it is the last one.
    pub(crate) fn checkpoint_of(&self, turn_id: &str) -> Result<Option<i64>, Fault> {
        let last = self.inner.lock()?.journal.last_checkpoint()?;
        Ok(last
            .filter(|row| row.turn_id.as_deref() == Some(turn_id))
            .map(|row| row.seq))
    }

    /// A folder of the session to name where it is not known which.
    pub(crate) fn first_folder(&self) -> Result<Option<String>, Fault> {
        let live = self.inner.lock()?;
        Ok(live
            .stored_folders
            .first()
            .map(|folder| paths::shown(folder)))
    }

    /// The first of `named` that the session did not change since checkpoint `since`.
    pub(crate) fn not_changed(
        &self,
        since: i64,
        named: &[PathBuf],
    ) -> Result<Option<PathBuf>, Fault> {
        let mut live = self.inner.lock()?;
        self.inner.catch_up(&mut live)?;
        let changes = live.journal.changes(since)?;
        let known: HashSet<Vec<u8>> = changes.into_iter().map(|change| change.path).collect();
        let is_known = |path: &Path| paths::stored(path).is_some_and(|path| known.contains(&path));
        let unknown = |path: &&PathBuf| !is_known(&paths::settled(path)) && !is_known(path);
        Ok(named.iter().find(unknown).cloned())
    }

    /// Checkpoint `seq` was written: what the session does from now on belongs to it.
    pub(crate) fn begun(&self, seq: i64) -> Result<(), Fault> {
        self.inner.lock()?.checkpoint = seq;
        Ok(())
    }

    /// What a process that ended left half done is taken up, and a restore finished or taken back.
    pub(crate) fn recover(&self) -> Result<(), Fault> {
        self.inner.lock().map(|_| ())
    }

    /// A scan that runs now or later is not waited for to its end.
    #[cfg(test)]
    pub(super) fn is_closing(&self) -> bool {
        self.inner.closing.is_cancelled()
    }

    pub(super) fn stop_scans(&self) {
        self.inner.closing.cancel();
    }

    /// The session closes: what its calls did until now is recorded, and nothing after that.
    pub(crate) fn close(&self) -> Result<(), Fault> {
        self.stop_scans();
        let ended = self.inner.lock().map(drop);
        let mut live = self.inner.live.lock();
        live.closed = true;
        ended.and(live.journal.forget_files())
    }

    /// The prompt checkpoint `seq` stands before.
    pub(crate) fn prompt(
        &self,
        seq: i64,
    ) -> Result<Vec<ish_data_plane::events::ContentPart>, Fault> {
        self.inner.lock()?.journal.prompt(seq)
    }

    /// The session's checkpoints, oldest first.
    pub fn checkpoints(&self) -> Result<Vec<Checkpoint>, Fault> {
        let live = self.inner.lock()?;
        let mut files: BTreeMap<i64, BTreeSet<Vec<u8>>> = BTreeMap::new();
        let mut copied: BTreeMap<i64, u64> = BTreeMap::new();
        let mut names = HashSet::new();
        let mut full = HashSet::new();
        for change in live.journal.changes(0)? {
            for state in std::iter::once(&change.before).chain(&change.after) {
                if state.uncopied() == Some(&DISK_FULL) {
                    full.insert(change.checkpoint);
                }
                if let State::File {
                    id: ContentId::Sha(name),
                    size,
                    uncopied: None,
                    ..
                } = state
                {
                    if names.insert(name.clone()) {
                        *copied.entry(change.checkpoint).or_default() += size;
                    }
                }
            }
            files
                .entry(change.checkpoint)
                .or_default()
                .insert(change.path);
        }
        let mut unknown: BTreeMap<i64, Vec<Why>> = BTreeMap::new();
        let mut unwatched: BTreeMap<i64, Unwatched> = BTreeMap::new();
        for command in live.journal.commands(0, false)? {
            let gaps = unwatched.entry(command.checkpoint).or_default();
            for gap in command.unwatched {
                if !gaps.contains(&gap) {
                    gaps.push(gap);
                }
            }
            if let Some(why) = command.unknown {
                unknown.entry(command.checkpoint).or_default().push(why);
            }
        }
        let mut open: BTreeMap<i64, RestoreMark> = live
            .journal
            .open_restores()?
            .into_iter()
            .map(|restore| (restore.seq, restore.mark))
            .collect();
        let shown = |files: &[Vec<u8>]| -> Vec<String> {
            files.iter().map(|path| paths::shown(path)).collect()
        };
        Ok(live
            .journal
            .checkpoints()?
            .into_iter()
            .map(|row| Checkpoint {
                id: row.seq,
                kind: row
                    .restore_of()
                    .map_or(CheckpointKind::Turn, |to| CheckpointKind::Restore { to }),
                turn_id: row.turn_id.clone(),
                created_ms: row.created_ms,
                files: files.get(&row.seq).map_or(0, BTreeSet::len),
                files_bytes: copied
                    .get(&row.seq)
                    .copied()
                    .filter(|_| row.unavailable().is_none())
                    .unwrap_or_default(),
                unavailable: row
                    .unavailable()
                    .or_else(|| full.contains(&row.seq).then_some(RecordReason::DiskFull)),
                unknown: unknown.remove(&row.seq).unwrap_or_default(),
                unwatched: unwatched.remove(&row.seq).unwrap_or_default(),
                incomplete: shown(open.get(&row.seq).map_or(&[], |mark| &mark.files)),
                open: open.remove(&row.seq),
                interrupted: shown(row.restore.as_ref().map_or(&[], |mark| &mark.interrupted)),
                row,
            })
            .collect())
    }

    /// The bytes this session's copies take.
    pub fn files_bytes(&self) -> u64 {
        self.inner.objects.used()
    }

    /// Removes the copies that only the checkpoints up to `through` need (`None`: all copies).
    /// `mark` writes that down before the first one goes.
    /// Their files cannot go back any more; the record of what changed, the checkpoints and the
    /// conversation stay. Not while a call of the session runs, nor while a restore that was cut
    /// short can still be finished.
    pub(crate) fn clear_files(
        &self,
        through: Option<i64>,
        mark: &mut dyn FnMut(CheckpointWrite) -> Result<(), Fault>,
    ) -> Result<Cleared, Fault> {
        let mut live = self.inner.lock()?;
        if live.command_runs() || !live.journal.unfinished()?.is_empty() {
            return Err(Fault::Conflict("a call of this session is running"));
        }
        if !live.journal.open_restores()?.is_empty() {
            return Err(Fault::Conflict(
                "a restore that was cut short is not finished: run it again first",
            ));
        }
        let checkpoints = live.journal.checkpoints()?;
        let through = match through {
            Some(asked) if !checkpoints.iter().any(|row| row.seq == asked) => {
                return Err(no_checkpoint(asked));
            }
            Some(asked) => asked,
            None => checkpoints.last().map_or(0, |last| last.seq),
        };
        self.inner.catch_up(&mut live)?;
        let mut kept = named_copies(&live.journal, through)?;
        if live.background.is_some() {
            // what a job changes next is told from these
            let view = live.last.iter().flat_map(|last| last.view.values());
            kept.extend(view.filter_map(|entry| copy_of(&entry.state).cloned()));
        } else {
            // the next command looks at every file anew, and copies it
            live.last = None;
            live.dirty = None;
        }
        let checkpoints_cleared = checkpoints
            .iter()
            .filter(|row| row.seq <= through && row.unavailable().is_none())
            .count();
        // first the mark: a copy that is gone is never taken for one that is there
        mark(CheckpointWrite::Cleared { through })?;
        // what cannot be removed now goes when the session is next opened
        let freed_bytes = self.inner.objects.remove_but(&kept);
        Ok(Cleared {
            through,
            checkpoints_cleared,
            freed_bytes,
        })
    }

    /// A file tool is about to create, change or delete the file at the absolute `path`. The
    /// change is recorded when the call says it is [done](FileWatch::finish), or when the watch
    /// is dropped.
    #[cfg(test)]
    pub fn watch_file(&self, path: &Path, call_id: Option<&str>) -> Result<FileWatch, Fault> {
        self.watch_file_until(path, call_id, CancellationToken::new())
    }

    /// As [`Self::watch_file`], for a call that `cancel` cancels.
    pub(crate) fn watch_file_until(
        &self,
        path: &Path,
        call_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<FileWatch, Fault> {
        if !path.is_absolute() || !paths::plain(path) {
            let why = format!("{} is not an absolute path", path.display());
            return Err(Why::new(RecordReason::SpecialFile, why).into());
        }
        let real = paths::settled(path);
        let stored = paths::stored(&real).ok_or_else(|| not_text(path))?;
        // A call that removes a folder removes files, which are told apart as a command's are.
        let folder = std::fs::symlink_metadata(&real).is_ok_and(|found| found.is_dir());
        let folder = folder
            .then(|| self.begin_command_until(call_id, cancel))
            .transpose()?;
        let mut live = self.inner.lock()?;
        let started_ms = now_ms();
        let recorded = self.inner.recorded(&live, &stored);
        let (before, seen) = match &recorded {
            Ok(()) => look(&real, &self.inner.limits, &self.inner.objects, Keep::Yes),
            // listed, and not copied
            Err(why) => (self.inner.uncopied_look(&real, why), None),
        };
        self.inner.catch_up_one(&mut live, &stored, &before, seen)?;
        let mut folders = Vec::new();
        for folder in real.ancestors().skip(1) {
            if std::fs::symlink_metadata(folder).is_ok() {
                break;
            }
            folders.extend(paths::stored(folder));
        }
        let id = live.journal.add_change(&Change {
            id: 0,
            checkpoint: live.checkpoint,
            call_id: call_id.map(str::to_string),
            path: stored.clone(),
            source: Source::FileTool,
            before: before.clone(),
            after: None,
            folders,
            note: None,
            temp: None,
            started_ms,
        })?;
        Ok(FileWatch {
            tracker: self.clone(),
            id,
            real,
            path: stored,
            before,
            uncopied: recorded.err(),
            folder,
            ended: false,
        })
    }

    /// A command is about to run: the workspace is listed as it is now. What changes until the
    /// command is [done](CommandWatch::finish) is recorded as changed during it.
    #[cfg(test)]
    pub fn begin_command(&self, call_id: Option<&str>) -> Result<CommandWatch, Fault> {
        self.begin_command_until(call_id, CancellationToken::new())
    }

    /// As [`Self::begin_command`], for a call that `cancel` cancels: the listing before and after
    /// it then ends soon, and the record says that what it changed is not known.
    pub(crate) fn begin_command_until(
        &self,
        call_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<CommandWatch, Fault> {
        let mut live = self.inner.lock()?;
        let began_ms = now_ms();
        if live.open.is_empty() && live.background.is_none() {
            // what changed since the last call is not the session's
            let _ = self.inner.rescan(&mut live, true, &cancel);
        } else {
            self.inner.catch_up(&mut live)?;
        }
        let checkpoint = live.checkpoint;
        let live = &mut *live;
        let lost = live.stale.then(Inner::stopped_listing);
        let last = live.last.get_or_insert_with(Scan::default);
        // Of a command whose files are not known none are written down: that takes long.
        let (none, unchanged) = (View::new(), HashSet::new());
        let (view, dirty) = match lost {
            Some(_) => (&none, Some(&unchanged)),
            None => (&last.view, live.dirty.as_ref()),
        };
        for folder in &live.folders {
            super::hooks::at("saving", folder);
        }
        let stop = Stop::when(vec![cancel.clone(), self.inner.closing.clone()]);
        let (id, written) = live.journal.start_command(
            checkpoint,
            call_id,
            &serde_json::to_string(&last.heads).map_err(|error| journal::unwritable(&error))?,
            &last.rules,
            &last.unwatched,
            view,
            dirty,
            began_ms,
            lost.as_ref(),
            &|| stop.now(),
        )?;
        let lost = match written {
            true => lost,
            false => {
                // the journal's copy of the view is not to be built on
                self.inner.lose(live)?;
                live.dirty = None;
                Some(Inner::stopped_listing())
            }
        };
        if lost.is_none() {
            live.dirty = Some(HashSet::new());
        }
        live.open.push(OpenCommand {
            cancel,
            lost,
            id,
            checkpoint,
            call_id: call_id.map(str::to_string),
            started_ms: began_ms,
        });
        Ok(CommandWatch {
            tracker: self.clone(),
            id,
            ended: false,
        })
    }

    /// The background jobs the session's commands left have ended.
    pub fn background_ended(&self) -> Result<(), Fault> {
        let mut live = self.inner.lock()?;
        if live.background.is_some() {
            let caught_up = self.inner.catch_up(&mut live);
            live.background = None;
            live.journal.end_background()?;
            caught_up?;
        }
        Ok(())
    }
}

/// See [`ChangeTracker::watch_file`].
pub struct FileWatch {
    tracker: ChangeTracker,
    id: i64,
    real: PathBuf,
    path: Vec<u8>,
    before: State,
    uncopied: Option<Why>,
    /// Watches the files in the folder the call is about.
    folder: Option<CommandWatch>,
    ended: bool,
}

impl FileWatch {
    /// What is at the path now.
    fn found(inner: &Inner, real: &Path, uncopied: Option<&Why>) -> (State, Option<Seen>) {
        match uncopied {
            None => look(real, &inner.limits, &inner.objects, Keep::Yes),
            Some(why) => (inner.uncopied_look(real, why), None),
        }
    }

    /// The call returned.
    pub fn finish(mut self) -> Result<(), Fault> {
        self.ended = true;
        let folder = self.folder.take();
        let inner = &self.tracker.inner;
        let (after, seen) = Self::found(inner, &self.real, self.uncopied.as_ref());
        let ending = Ending::File {
            id: self.id,
            path: std::mem::take(&mut self.path),
            before: self.before.clone(),
            after,
            seen,
        };
        // on an error the folder's watch, dropped here, waits as the file's ending does
        inner.end_now(ending)?;
        match folder {
            Some(folder) => folder.finish(false),
            None => Ok(()),
        }
    }
}

impl Drop for FileWatch {
    /// The call was cancelled. What it had done by now is looked at at once, on a thread of its
    /// own: a cancelled call is dropped where nothing may block. A write it still makes is found
    /// when the journal is next used.
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let (tell, found) = std::sync::mpsc::channel();
        self.tracker.inner.cancelled.lock().push(Cancelled {
            id: self.id,
            path: std::mem::take(&mut self.path),
            before: self.before.clone(),
            found,
        });
        let inner = self.tracker.inner.clone();
        let (real, uncopied) = (self.real.clone(), self.uncopied.clone());
        // one question to the system, which reads nothing: what someone writes from now on is not
        // the call's
        let stamp = |path: &Path| Spot::at_path(path).kind().ok();
        let then = stamp(&real);
        // without a thread the next use of the tracker looks
        let _ = std::thread::Builder::new().spawn(move || {
            let found = Self::found(&inner, &real, uncopied.as_ref());
            let _ = tell.send((stamp(&real) == then).then_some(found));
        });
    }
}

/// See [`ChangeTracker::begin_command`].
pub struct CommandWatch {
    tracker: ChangeTracker,
    id: i64,
    ended: bool,
}

impl CommandWatch {
    /// The command ended; `background`: processes it or an earlier command of the session
    /// started are still running.
    pub fn finish(mut self, background: bool) -> Result<(), Fault> {
        self.ended = true;
        self.tracker.inner.end_now(Ending::Command {
            id: self.id,
            background: Some(background),
        })
    }
}

impl Drop for CommandWatch {
    /// The call was cancelled: the workspace is listed on a thread of its own, or by the next
    /// use of the tracker when that comes first.
    fn drop(&mut self) {
        if !self.ended {
            let inner = self.tracker.inner.clone();
            inner.ending.lock().push(Ending::Command {
                id: self.id,
                background: None,
            });
            std::thread::spawn(move || {
                drop(inner.lock());
            });
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let live = self.live.get_mut();
        // a closed one removed them as it closed: the rows there now are of the session loaded
        // again since
        if !live.closed
            && live.open.is_empty()
            && self.ending.get_mut().is_empty()
            && self.cancelled.get_mut().is_empty()
        {
            let journal = live.journal.clone();
            let forget = move || drop(journal.forget_files());
            // a session may let go of it where nothing may block; what is not removed because the
            // process ends goes when the next host opens the store
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn_blocking(forget)),
                Err(_) => forget(),
            }
        }
    }
}

impl Inner {
    /// The tracker's state, with every call that ended recorded.
    pub(super) fn lock(&self) -> Result<MutexGuard<'_, Live>, Fault> {
        let mut live = self.live.lock();
        if live.closed {
            return Err(CLOSED);
        }
        if !live.recovered {
            self.recover(&mut live)?;
            self.drop_unnamed(&mut live)?;
            live.recovered = true;
        }
        // by itself: the list is not held while a look is waited for
        let cancelled = std::mem::take(&mut *self.cancelled.lock());
        for cancelled in cancelled {
            let Cancelled {
                id,
                path,
                before,
                found,
            } = cancelled;
            let ending = match found.recv() {
                Ok(Some((after, seen))) if !before.same(&after) => Ending::File {
                    id,
                    path,
                    before,
                    after,
                    seen,
                },
                _ => Ending::Cancelled { id, path, before },
            };
            self.ending.lock().push(ending);
        }
        let mut ending = std::mem::take(&mut *self.ending.lock()).into_iter();
        while let Some(next) = ending.next() {
            if let Err((left, error)) = self.end(&mut live, next) {
                // none is lost: a call that never ends would keep its file out of the record
                let left = left.map(|left| *left).into_iter().chain(ending);
                self.ending.lock().splice(0..0, left);
                return Err(error);
            }
        }
        Ok(live)
    }

    fn recording(&self, live: &Live) -> Result<Recording, Fault> {
        let unwatched = match &live.last {
            Some(last) => last.unwatched.clone(),
            None => {
                let command = live.journal.commands(0, false)?.pop();
                command.map_or_else(Vec::new, |command| command.unwatched)
            }
        };
        Ok(Recording {
            unavailable: live.files_mark().unavailable,
            unwatched,
            disk_full: self.objects.no_space(),
        })
    }

    /// Copies nothing names any more go: a process ended while it removed them, or before it
    /// wrote down what it had copied them for.
    fn drop_unnamed(&self, live: &mut Live) -> Result<(), Fault> {
        if self.objects.used() == 0 {
            return Ok(());
        }
        let cleared = live
            .journal
            .checkpoints()?
            .iter()
            .filter(|row| row.unavailable() == Some(RecordReason::Cleared))
            .map(|row| row.seq)
            .max();
        let kept = named_copies(&live.journal, cleared.unwrap_or(-1))?;
        // the next command looks at every file anew
        live.last = None;
        live.dirty = None;
        // what cannot be removed now is in no one's way
        self.objects.remove_but(&kept);
        Ok(())
    }

    /// Whether what happens to the file at `path` is recorded with its content, or why not.
    pub(super) fn recorded(&self, live: &Live, path: &[u8]) -> Result<(), Why> {
        if paths::folder_of(path, &live.stored_folders).is_none() {
            Err(Why::known(
                RecordReason::OutsideFolders,
                "it lies outside the session's folders",
            ))
        } else if paths::in_git_folder(path) {
            Err(Why::known(
                RecordReason::Ignored,
                "it is one of git's own files",
            ))
        } else if paths::of_store(path, &self.store) {
            Err(Why::known(
                RecordReason::Ignored,
                "it is one of ish's own files",
            ))
        } else {
            Ok(())
        }
    }

    /// What is at `path`, named by its content but not copied.
    fn uncopied_look(&self, path: &Path, why: &Why) -> State {
        let (mut state, _) = look(path, &self.limits, &self.objects, Keep::No);
        if let State::File { uncopied, .. } = &mut state {
            *uncopied = Some(why.clone());
        }
        state
    }

    /// Writes down the end of a call that has just ended. What cannot be written now is written
    /// by the next use of the tracker.
    fn end_now(&self, ending: Ending) -> Result<(), Fault> {
        let (mut live, behind) = match self.lock() {
            Ok(live) => (live, None),
            Err(error) => {
                let live = self.live.lock();
                // A command's changes are looked for now all the same: what changes until the
                // next use of the tracker is not the command's.
                if live.closed || !live.recovered || !matches!(ending, Ending::Command { .. }) {
                    self.ending.lock().push(ending);
                    return Err(error);
                }
                (live, Some(error))
            }
        };
        let ended = self.end(&mut live, ending).map_err(|(left, error)| {
            self.ending.lock().extend(left.map(|left| *left));
            error
        });
        behind.map_or(ended, Err)
    }

    fn end(&self, live: &mut Live, ending: Ending) -> Result<(), Unended> {
        match ending {
            Ending::Command { id, background } => {
                let background = background.unwrap_or(live.background.is_some());
                self.end_command(live, id, background)
            }
            Ending::Ran(ran) => self.write_end(live, ran),
            ending => self
                .end_file(live, &ending)
                .map_err(|error| (Some(Box::new(ending)), error)),
        }
    }

    fn end_file(&self, live: &mut Live, ending: &Ending) -> Result<(), Fault> {
        match ending {
            // the command endings are [`Self::end`]'s own
            Ending::Command { .. } | Ending::Ran(_) => Ok(()),
            Ending::File {
                id,
                path,
                before,
                after,
                seen,
            } => {
                if before.same(after) {
                    live.journal.drop_change(*id)?;
                } else {
                    live.journal
                        .end_change(*id, Source::FileTool, after, None)?;
                }
                if paths::folder_of(path, &live.stored_folders).is_some()
                    && !paths::in_git_folder(path)
                {
                    live.know(path.clone(), after.clone(), *seen);
                }
                Ok(())
            }
            Ending::Cancelled { id, path, before } => {
                let real = paths::from_stored(path);
                let (now, seen) = match self.recorded(live, path) {
                    Ok(()) => look(&real, &self.limits, &self.objects, Keep::Yes),
                    Err(why) => (self.uncopied_look(&real, &why), None),
                };
                if now.same(before) {
                    return live.journal.drop_change(*id);
                }
                let note = "the call was cancelled, and the file changed after that";
                live.journal
                    .end_change(*id, Source::Interrupted, &now, Some(note))?;
                if self.recorded(live, path).is_ok() {
                    live.know(path.clone(), now, seen);
                }
                Ok(())
            }
        }
    }

    fn end_command(&self, live: &mut Live, id: i64, background: bool) -> Result<(), Unended> {
        let Some(at) = live.open.iter().position(|open| open.id == id) else {
            return Ok(());
        };
        // it has ended: what changes from now on is not its, whether or not the journal hears
        let open = live.open.remove(at);
        // Nothing to list for: the files it was compared with are not those it began with, and
        // nothing else runs that the listing would tell of.
        let blind =
            open.lost.is_some() && live.stale && live.open.is_empty() && live.background.is_none();
        let recorded = match blind {
            true => Ok(None),
            false => self.record(
                live,
                During {
                    source: Source::Command,
                    checkpoint: open.checkpoint,
                    call_id: open.call_id.as_deref(),
                    since_ms: open.started_ms,
                    note: None,
                    cancel: &open.cancel,
                },
            ),
        };
        let unknown = match (&recorded, open.lost) {
            (_, Some(lost)) => Some(lost),
            (Ok(unknown), None) => unknown.clone(),
            (Err(fault), None) => Some(fault.why()),
        };
        let end_jobs = if background {
            live.background.get_or_insert(Background {
                checkpoint: open.checkpoint,
                call_id: open.call_id,
                since_ms: open.started_ms,
            });
            false
        } else {
            live.background.take().is_some()
        };
        let ran = Ran {
            id,
            unknown,
            background,
            end_jobs,
        };
        self.write_end(live, ran)?;
        recorded.map(|_| ()).map_err(|error| (None, error))
    }

    fn write_end(&self, live: &mut Live, ran: Ran) -> Result<(), Unended> {
        let written = (|| {
            live.journal
                .end_command(ran.id, ran.unknown.as_ref(), ran.background)?;
            if ran.end_jobs {
                live.journal.end_background()?;
            }
            if !live.open.is_empty() {
                if let (Some(last), Some(dirty)) = (&live.last, &mut live.dirty) {
                    live.journal
                        .save_files(&last.view, dirty, &last.unwatched)?;
                    dirty.clear();
                }
            }
            Ok(())
        })();
        written.map_err(|error| (Some(Box::new(Ending::Ran(ran))), error))
    }

    /// Records what running commands or background jobs changed until now.
    pub(super) fn catch_up(&self, live: &mut Live) -> Result<(), Fault> {
        if let Some(open) = live.open.first() {
            let (checkpoint, call, since) =
                (open.checkpoint, open.call_id.clone(), open.started_ms);
            let cancel = open.cancel.clone();
            self.record(
                live,
                During {
                    source: Source::Command,
                    checkpoint,
                    call_id: call.as_deref(),
                    since_ms: since,
                    note: None,
                    cancel: &cancel,
                },
            )
            .map(|_| ())
        } else if let Some(jobs) = &live.background {
            let (checkpoint, call, since) = (jobs.checkpoint, jobs.call_id.clone(), jobs.since_ms);
            // the change belongs to the prompt that is latest now, whoever started the job
            let checkpoint = checkpoint.max(live.checkpoint);
            self.record(
                live,
                During {
                    source: Source::BackgroundJob,
                    checkpoint,
                    call_id: call.as_deref(),
                    since_ms: since,
                    note: Some(JOB_RAN),
                    cancel: &CancellationToken::new(),
                },
            )
            .map(|_| ())
        } else {
            Ok(())
        }
    }

    /// As [`Self::catch_up`] for one file, found as `now`.
    fn catch_up_one(
        &self,
        live: &mut Live,
        path: &[u8],
        now: &State,
        seen: Option<Seen>,
    ) -> Result<(), Fault> {
        let Some(last) = live.last.as_ref().filter(|_| !live.stale) else {
            return Ok(());
        };
        let then = match last.view.get(path) {
            Some(entry) if last.old(path).is_some() => {
                let Some(why) = last.old(path).filter(|_| !entry.state.same(now)) else {
                    return Ok(());
                };
                State::Unknown(why)
            }
            // it was not read: its size and time are as they were
            Some(entry)
                if entry.state.uncopied() == Some(&TOO_SLOW)
                    && entry
                        .seen
                        .zip(seen)
                        .is_some_and(|(then, now)| then.is(&now)) =>
            {
                return Ok(());
            }
            Some(entry) => entry.state.clone(),
            None => return Ok(()),
        };
        let (source, checkpoint, call_id, started_ms, note) = match (
            live.open.first(),
            &live.background,
        ) {
            // The command or the user: undoing what the call now writes must not undo this.
            (Some(open), _) => (
                Source::Overlap,
                open.checkpoint,
                open.call_id.clone(),
                open.started_ms,
                Some(
                    "it changed while a command of the session ran, before another call wrote it"
                        .to_string(),
                ),
            ),
            (None, Some(jobs)) => (
                Source::BackgroundJob,
                live.checkpoint,
                jobs.call_id.clone(),
                jobs.since_ms,
                Some(JOB_RAN.to_string()),
            ),
            (None, None) => return Ok(()),
        };
        let mut change = vec![Change {
            id: 0,
            checkpoint,
            call_id,
            path: path.to_vec(),
            source,
            before: then,
            after: Some(now.clone()),
            folders: Vec::new(),
            note,
            temp: None,
            started_ms,
        }];
        let tops = live
            .last
            .as_ref()
            .map(|last| last.tops.clone())
            .unwrap_or_default();
        self.bytes_from_git(&mut change, &tops);
        self.attribute(live, change)
    }

    /// Why what a command changed is not known when a scan for it was stopped.
    fn stopped_listing() -> Why {
        Why::known(
            RecordReason::Interrupted,
            "listing the workspace was stopped when the turn was cancelled or the session closed",
        )
    }

    /// A scan was stopped: of the commands and jobs that run, it is not known what they change.
    fn lose(&self, live: &mut Live) -> Result<(), Fault> {
        live.stale = true;
        let why = Self::stopped_listing();
        self.objects.stopped();
        for open in &mut live.open {
            open.lost = Some(why.clone());
        }
        if live.background.is_some() {
            live.journal.lose_background(&why)?;
        }
        Ok(())
    }

    /// Lists the workspace (`more`: see [`scan`]). The answer is what was known of it before,
    /// `None` where that says nothing of what changed since. The scan ends early when `cancel`
    /// is cancelled or the session closes.
    fn rescan(
        &self,
        live: &mut Live,
        more: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<Scan>, Fault> {
        let none = View::new();
        let before = live.last.as_ref().map_or(&none, |last| &last.view);
        let now = scan(
            &live.folders,
            before,
            &self.limits,
            &self.objects,
            &self.store,
            more,
            Stop::when(vec![cancel.clone(), self.closing.clone()]),
        );
        let Some(now) = now else {
            self.lose(live)?;
            return Ok(None);
        };
        let stale = std::mem::take(&mut live.stale);
        let then = live.last.replace(now);
        match (&then, &live.last, &mut live.dirty) {
            (Some(then), Some(now), Some(dirty)) => {
                dirty.extend(
                    now.view
                        .iter()
                        .filter(|(path, entry)| then.view.get(*path) != Some(entry))
                        .map(|(path, _)| path.clone()),
                );
                dirty.extend(
                    then.view
                        .keys()
                        .filter(|path| !now.view.contains_key(*path))
                        .cloned(),
                );
            }
            _ => live.dirty = None,
        }
        Ok(then.filter(|_| !stale))
    }

    /// Lists the workspace and records what differs from when it was last looked at. The answer
    /// is why it is not known what changed in some of it, if so.
    fn record(&self, live: &mut Live, during: During<'_>) -> Result<Option<Why>, Fault> {
        let During {
            source,
            checkpoint,
            call_id,
            since_ms,
            note,
            cancel,
        } = during;
        let Some(then) = self.rescan(live, false, cancel)? else {
            return Ok(Some(match live.stale {
                true => Self::stopped_listing(),
                false => Why::known(
                    RecordReason::Interrupted,
                    "the workspace was not listed before",
                ),
            }));
        };
        let now = live.last.as_ref().expect("the scan just made");
        // a whole folder of the session, or one that was watched until now
        let unknown: Vec<(RecordReason, String)> = now
            .unwatched
            .iter()
            .filter(|(path, _)| {
                live.stored_folders.contains(path)
                    || then
                        .view
                        .keys()
                        .any(|known| paths::relative(known, path).is_some())
            })
            .map(|(path, why)| {
                let text = format!("{} is not watched: {why}", paths::shown(path));
                (why.word, text)
            })
            .collect();
        // what is left out on purpose is the least of the reasons
        let ignored = |(word, _): &&(RecordReason, String)| *word == RecordReason::Ignored;
        let first = unknown.iter().find(|why| !ignored(why)).or(unknown.first());
        let unknown = first.map(|(word, _)| {
            let texts: Vec<&str> = unknown.iter().map(|(_, text)| text.as_str()).collect();
            Why::new(*word, texts.join("; "))
        });
        let same_rules = then.rules == now.rules;
        let same_heads = then.heads == now.heads;
        let mut changes = Vec::new();
        let mut push = |path: &Vec<u8>, before: State, after: State| {
            // someone may have changed it before the command began
            let before = match then.old(path) {
                Some(why) => State::Unknown(why),
                None => before,
            };
            changes.push(Change {
                id: 0,
                checkpoint,
                call_id: call_id.map(str::to_string),
                path: path.clone(),
                source,
                before,
                after: Some(after),
                folders: Vec::new(),
                note: note.map(str::to_string),
                temp: None,
                started_ms: since_ms,
            });
        };
        for (path, entry) in &now.view {
            match then.view.get(path) {
                Some(before) if before.state.same(&entry.state) => {}
                Some(before) => push(path, before.state.clone(), entry.state.clone()),
                // Under the same ignore rules and index a file that is new to the list is new.
                // Else it may have been there, ignored or in a repository that is no more.
                None if same_rules && same_heads
                    || born_since(&paths::from_stored(path), since_ms) =>
                {
                    push(path, State::Absent, entry.state.clone());
                }
                None => push(
                    path,
                    State::Unknown(Why::known(
                        RecordReason::Interrupted,
                        "it is new to the list of watched files, and may have been there before",
                    )),
                    entry.state.clone(),
                ),
            }
        }
        for (path, before) in &then.view {
            if !now.view.contains_key(path) {
                push(path, before.state.clone(), State::Absent);
            }
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        let tops = then.tops.union(&now.tops).cloned().collect();
        self.bytes_from_git(&mut changes, &tops);
        self.attribute(live, changes)?;
        Ok(unknown)
    }

    /// Writes changes down, but for those that are another session's; one another session may
    /// have made is marked.
    fn attribute(&self, live: &Live, mut changes: Vec<Change>) -> Result<(), Fault> {
        changes.retain(|change| {
            change
                .after
                .as_ref()
                .is_some_and(|after| !change.before.same(after))
        });
        let Some(since) = changes.iter().map(|change| change.started_ms).min() else {
            return Ok(());
        };
        let their_commands = live.journal.their_commands(since)?;
        // A file call that runs at this moment records its file itself.
        let in_hand: HashSet<Vec<u8>> = live
            .journal
            .unfinished()?
            .into_iter()
            .map(|change| change.path)
            .collect();
        changes.retain(|change| !in_hand.contains(&change.path));
        let all_theirs = live.journal.theirs(since)?;
        let mut ours = Vec::with_capacity(changes.len());
        for mut change in changes {
            let theirs = all_theirs.get(&change.path).map_or(&[][..], Vec::as_slice);
            let after = change.after.as_ref().unwrap_or(&State::Absent);
            if let (Some(latest), Some(first)) = (theirs.first(), theirs.last()) {
                let whole = latest.after.as_ref().is_some_and(|left| left.same(after))
                    && first.before.same(&change.before);
                if whole {
                    continue;
                }
                change.source = Source::OtherSession;
                change.note = Some("another session changed it at the same time".into());
            } else if paths::folder_of(&change.path, &their_commands).is_some() {
                change.source = Source::OtherSession;
                change.note = Some(
                    "another session ran a command in the same folder at the same time".into(),
                );
            }
            ours.push(change);
        }
        live.journal.add_changes(&ours)
    }

    /// Reads the bytes of the files that are only named by a git object, keeps a copy and names
    /// them by hash.
    fn bytes_from_git(&self, changes: &mut [Change], tops: &BTreeSet<PathBuf>) {
        // which of the two states of which change needs which object, by repository
        let mut wanted: BTreeMap<PathBuf, Vec<(usize, bool, String)>> = BTreeMap::new();
        for (at, change) in changes.iter().enumerate() {
            let path = paths::from_stored(&change.path);
            for (is_after, state) in [(false, Some(&change.before)), (true, change.after.as_ref())]
            {
                if let Some(State::File {
                    id: ContentId::Git(id),
                    ..
                }) = state
                {
                    let top = tops
                        .iter()
                        .filter(|top| path.starts_with(top))
                        .max_by_key(|top| top.as_os_str().len());
                    wanted
                        .entry(top.cloned().unwrap_or_default())
                        .or_default()
                        .push((at, is_after, id.clone()));
                }
            }
        }
        for (top, wanted) in wanted {
            let ids: Vec<String> = wanted.iter().map(|(_, _, id)| id.clone()).collect();
            let mut set = |nth: usize, bytes: Option<Vec<u8>>| {
                let (at, is_after, _) = &wanted[nth];
                let change = &mut changes[*at];
                let state = if *is_after {
                    change.after.as_mut()
                } else {
                    Some(&mut change.before)
                };
                if let Some(State::File {
                    id, size, uncopied, ..
                }) = state
                {
                    if let Some(bytes) = bytes.filter(|bytes| bytes.len() as u64 == *size) {
                        let name = hash(&bytes);
                        *uncopied = self
                            .objects
                            .refused(&bytes)
                            .or_else(|| self.objects.put(&name, &bytes, false).err());
                        *id = ContentId::Sha(name);
                    }
                }
            };
            let _ = git::each_blob(&top, &ids, &mut set);
        }
        for change in changes {
            for state in std::iter::once(&mut change.before).chain(change.after.as_mut()) {
                if let State::File {
                    id: id @ ContentId::Git(_),
                    uncopied,
                    ..
                } = state
                {
                    if let ContentId::Git(object) = id {
                        *id = ContentId::Stamp(format!("git {object}"));
                    }
                    *uncopied = Some(Why::known(
                        RecordReason::Cleared,
                        "git no longer holds what it was",
                    ));
                }
            }
        }
    }

    /// Takes up what a process that ended left in the journal.
    fn recover(&self, live: &mut Live) -> Result<(), Fault> {
        const CUT: &str = "the process ended before the call did";
        for change in live.journal.unfinished()? {
            if change.source == Source::Restore {
                super::restore::recover(&self.limits, &self.objects, &live.journal, &change)?
                    .into_iter()
                    .for_each(|note| self.objects.cut_short(note, paths::shown(&change.path)));
                continue;
            }
            let path = paths::from_stored(&change.path);
            let now = match self.recorded(live, &change.path) {
                Ok(()) => look(&path, &self.limits, &self.objects, Keep::Yes).0,
                Err(why) => self.uncopied_look(&path, &why),
            };
            if now.same(&change.before) {
                live.journal.drop_change(change.id)?;
            } else {
                live.journal
                    .end_change(change.id, Source::Interrupted, &now, Some(CUT))?;
            }
        }
        let open = live.journal.commands(0, true)?;
        if let Some(first) = open.first() {
            let heads = serde_json::from_str(&first.heads).unwrap_or_default();
            live.last = Some(Scan {
                view: live.journal.files()?,
                rules: first.rules.clone(),
                heads,
                unwatched: first.unwatched.clone(),
                ..Scan::default()
            });
            // what is recorded already, by a file call during the command, is not its change
            for change in live.journal.ended_since(first.started_ms)? {
                if let (Some(after), Ok(())) = (change.after, self.recorded(live, &change.path)) {
                    live.know(change.path, after, None);
                }
            }
            // one whose files were not written down is compared with nothing
            let recorded = match &first.unknown {
                Some(why) => Ok(Some(why.clone())),
                None => self.record(
                    live,
                    During {
                        source: Source::Interrupted,
                        checkpoint: first.checkpoint,
                        call_id: first.call_id.as_deref(),
                        since_ms: first.started_ms,
                        note: Some(CUT),
                        cancel: &CancellationToken::new(),
                    },
                ),
            };
            let unknown = match recorded {
                Ok(unknown) => unknown,
                Err(fault) => Some(fault.why()),
            };
            for command in &open {
                live.journal
                    .end_command(command.id, unknown.as_ref(), false)?;
            }
        }
        live.dirty = None;
        live.journal.lose_background(&Why::known(
            RecordReason::Interrupted,
            "the process ended while a background job ran",
        ))?;
        live.journal.forget_files()
    }
}

impl Live {
    pub(super) fn next_checkpoint(&self) -> Result<i64, Fault> {
        Ok(self.journal.last_checkpoint()?.map_or(0, |last| last.seq) + 1)
    }

    /// What a checkpoint made now says of its files.
    pub(super) fn files_mark(&self) -> FilesMark {
        FilesMark {
            unavailable: self.folders.is_empty().then_some(match self.apart {
                true => RecordReason::Sandbox,
                false => RecordReason::FolderMissing,
            }),
            workspaces: self.workspaces.clone(),
            restored: Vec::new(),
            preview: String::new(),
        }
    }

    /// The session's own call left the file at `path` as `state`.
    pub(super) fn know(&mut self, path: Vec<u8>, state: State, seen: Option<Seen>) {
        let Some(last) = &mut self.last else {
            return;
        };
        if let Some(dirty) = &mut self.dirty {
            dirty.insert(path.clone());
        }
        if matches!(state, State::Absent) {
            last.view.remove(&path);
        } else {
            // read once more by the next scan: it was written just now
            last.view.insert(
                path,
                Entry {
                    state,
                    seen,
                    again: true,
                    old: false,
                },
            );
        }
    }

    #[cfg(test)]
    pub(super) fn view_of(&self, path: &Path) -> Entry {
        let view = &self.last.as_ref().expect("a scan").view;
        view[&paths::stored(path).expect("a path")].clone()
    }

    /// How many paths of the view end like this, whatever their case.
    #[cfg(all(test, unix))]
    pub(super) fn paths_like(&self, end: &[u8]) -> usize {
        let view = &self.last.as_ref().expect("a scan").view;
        let alike = |path: &&Vec<u8>| path.to_ascii_lowercase().ends_with(end);
        view.keys().filter(alike).count()
    }

    /// No file is read again for having been written a moment ago.
    #[cfg(test)]
    pub(super) fn age_view(&mut self) {
        for entry in self.last.iter_mut().flat_map(|last| last.view.values_mut()) {
            entry.again = false;
            entry.old = false;
        }
    }

    pub(super) fn command_runs(&self) -> bool {
        !self.open.is_empty()
    }
}

/// The copy a state names.
fn copy_of(state: &State) -> Option<&String> {
    match state {
        State::File {
            id: ContentId::Sha(name),
            ..
        } => Some(name),
        _ => None,
    }
}

/// The copies the changes after checkpoint `through` name.
fn named_copies(journal: &Journal, through: i64) -> Result<HashSet<String>, Fault> {
    let mut names = HashSet::new();
    for change in journal.changes(through + 1)? {
        let states = std::iter::once(&change.before).chain(&change.after);
        names.extend(states.filter_map(|state| copy_of(state).cloned()));
    }
    Ok(names)
}

/// When the file was made, in milliseconds, where the file system says so. A file moved to its
/// place keeps the time it was made.
fn born(path: &Path) -> Option<i64> {
    let made = std::fs::symlink_metadata(path)
        .and_then(|found| found.created())
        .ok()?;
    let since = made.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// The clock files are stamped with ticks every few milliseconds.
const TICKS_MS: i64 = 10;

/// Whether the file system says that the file was made since `ms`.
fn born_since(path: &Path, ms: i64) -> bool {
    born(path).is_some_and(|born| born >= ms - TICKS_MS)
}

/// Whether the file system says that the file was made before `ms`.
pub(super) fn born_before(path: &Path, ms: i64) -> bool {
    born(path).is_some_and(|born| born < ms - TICKS_MS)
}

/// Finishes or takes back what a restore was doing when the process of `session` ended. Until
/// then a file may stand under a temporary name only. The error says that it could not be told
/// what became of a file; the answer is what the user should know of files that were given up.
/// A file whose row is damaged is left as it is, and named. Only for a session that nobody has
/// open.
pub(crate) fn recover_session(
    store: &Arc<SessionStore>,
    session: &str,
) -> Result<Vec<String>, Fault> {
    let journal = Journal::open(store, session);
    let (changes, damaged) = journal.unfinished_restores()?;
    let mut notes: Vec<String> = damaged.iter().map(|path| left_as_it_is(path)).collect();
    if changes.is_empty() {
        return Ok(notes);
    }
    let limits = Limits::default();
    let copies = store.copies().ok_or(NO_COPIES)?;
    let folder = journal::session_folder(&copies, session);
    let objects = Objects::open(folder, limits.warn_bytes, limits.free_bytes);
    for change in &changes {
        notes.extend(super::restore::recover(
            &limits, &objects, &journal, change,
        )?);
    }
    match journal.unfinished_restores()?.0.first() {
        Some(change) => {
            let path = paths::shown(&change.path);
            let why = format!("it cannot be told what a restore that was cut short did to {path}");
            Err(Why::new(RecordReason::Interrupted, why).into())
        }
        None => Ok(notes),
    }
}

/// What to say of a file whose restore was cut short and has a damaged row: with the files a
/// restore put beside it, as they are in the folder now.
fn left_as_it_is(path: &[u8]) -> String {
    let file = paths::from_stored(path);
    let folder = file.parent().unwrap_or(&file);
    let beside = match beside_it(folder) {
        Err(why) => why,
        Ok((names, _)) if names.is_empty() => "No file of a restore is beside it".to_string(),
        Ok((names, more)) => format!(
            "Beside it a restore left {}{}: one that ends in .old is the file as it was when the restore took it aside, one that ends in .new is what the restore wrote or the file it replaced",
            names.join(", "),
            if more { " and more" } else { "" }
        ),
    };
    format!(
        "the record of a restore of {} that was cut short is damaged, and the files were left as they are. {beside}",
        file.display()
    )
}

/// How many files of restores are named, and how many files of a folder are looked at for them: a
/// host may be waiting.
const NAMED_BESIDE: usize = 16;
const LOOKED_AT: usize = 20_000;

/// The files restores left in `folder`, and whether there may be more; else why it is not known.
/// Only a real folder is read: a link that took its place leads elsewhere.
fn beside_it(folder: &Path) -> Result<(Vec<String>, bool), String> {
    let unread = |error: std::io::Error| format!("Its folder cannot be read: {error}");
    let found = std::fs::symlink_metadata(folder).map_err(unread)?;
    if !found.is_dir() {
        return Err(
            "What stands where its folder was is no folder, and was not looked into".into(),
        );
    }
    let mut names = Vec::new();
    let mut more = false;
    for (at, entry) in std::fs::read_dir(folder).map_err(unread)?.enumerate() {
        let entry = entry.map_err(unread)?;
        let ours = entry.file_name();
        let ours = ours
            .to_string_lossy()
            .starts_with(super::restore::TEMP_PREFIX);
        if at == LOOKED_AT || (ours && names.len() == NAMED_BESIDE) {
            more = true;
            break;
        }
        if ours {
            names.push(entry.path().display().to_string());
        }
    }
    if more && names.is_empty() {
        return Err(format!(
            "Its folder is too large to be searched: look there for files whose names begin with {}",
            super::restore::TEMP_PREFIX
        ));
    }
    names.sort();
    Ok((names, more))
}

/// The files of `session` whose restore was cut short.
pub(crate) fn restoring_files(store: &Arc<SessionStore>, session: &str) -> Vec<String> {
    let unfinished = Journal::open(store, session).unfinished_restores();
    let (changes, damaged) = unfinished.unwrap_or_default();
    let paths = changes.iter().map(|change| &change.path).chain(&damaged);
    paths.map(|path| paths::shown(path)).collect()
}

/// Remove the copies kept for `session`, whose rows are gone or go next. A restore that was cut
/// short is [finished or taken back](recover_session) before that: without its rows and copies it
/// cannot be.
///
/// It waits for a copy that a cancelled call of the session is still writing, and deletes files:
/// async code calls it on a thread that may block.
pub(crate) fn remove_copies(store: &SessionStore, session: &str) -> Result<(), String> {
    let Some(copies) = store.copies() else {
        return Ok(());
    };
    let folder = journal::session_folder(&copies, session);
    // a cancelled call may still be copying what it left
    super::objects::close(&folder);
    match std::fs::remove_dir_all(&folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {error}", folder.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod beside_tests {
    use super::*;

    #[test]
    fn a_long_list_of_side_files_is_cut_and_a_link_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("work");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "").unwrap();
        assert_eq!(beside_it(&folder), Ok((Vec::new(), false)));
        for (count, listed, more) in [(16, 16, false), (17, 16, true)] {
            for at in 0..count {
                std::fs::write(folder.join(format!(".ish-restore-{at}.old")), "").unwrap();
            }
            let (names, cut) = beside_it(&folder).unwrap();
            assert_eq!((names.len(), cut), (listed, more));
        }
        let said = left_as_it_is(folder.join("a.txt").to_string_lossy().as_bytes());
        assert!(said.contains(" and more: one that ends in .old"), "{said}");

        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&folder, &link).unwrap();
            let said = beside_it(&link).unwrap_err();
            assert!(said.contains("was not looked into"), "{said}");
        }
        let gone = beside_it(&dir.path().join("gone")).unwrap_err();
        assert!(gone.contains("cannot be read"), "{gone}");
    }
}

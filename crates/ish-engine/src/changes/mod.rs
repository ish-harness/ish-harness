//! Checkpoints, undo and changed files of a session.
//!
//! A [`ChangeTracker`] keeps a journal of what one session changed in its workspace folders, one
//! entry per change of one file, with a private copy of what the file held before and after. A
//! checkpoint is a place in that journal, one per prompt, so taking one costs one small write:
//! nothing is read when a turn starts. Going back to a checkpoint undoes the entries after it.
//!
//! # Who changed a file
//!
//! - A change by a file tool ([`ChangeTracker::watch_file`]) is certain: the file is looked at
//!   right before and right after the call.
//! - Around a command ([`ChangeTracker::begin_command`]) the workspace is compared with how it was
//!   when the command started. What differs is a change *during a command of this session*: the
//!   command most likely made it, but someone who saved a file in the same moment looks the same.
//! - What differs between two calls of the session was made by someone else. It is never recorded,
//!   and never undone.
//! - A file someone else changed between two changes of the session is a conflict, also when a
//!   command or a background job ran at that time that may have made the change.
//! - A change whose maker is unclear is recorded as such with the reason: a background job of the
//!   session was running, the process ended before the command did, or another session worked in
//!   the same folder at the same time. Another session is seen when it uses the same store folder.
//!   A file that session's file tools changed is that session's and is left out here.
//!
//! # What going back does
//!
//! Every file is decided on its own ([`ChangeTracker::preview`] shows it beforehand). A file goes
//! back only when it still is exactly as the session left it and nothing else changed it in
//! between; else it is a conflict and stays. What a restore replaces is copied first and the
//! restore is a checkpoint itself, so it can be undone. A file is replaced in one step and what
//! was replaced is looked at once more: content nobody expected there is put back.
//!
//! # What is kept, and where
//!
//! Everything is in one private folder the host names (never in the workspace or in a `.git`
//! folder): the journal, one SQLite file the sessions share, and a folder of copies for each
//! session. git is only asked to read: the user's index, HEAD, refs, stash, hooks and
//! configuration are never written. A folder without git is watched too, up to a number and size
//! of files, a number of folders and a time to list them ([`Limits`]). What is not copied (a file over the limit, one whose name says it holds
//! credentials or that holds a known key, any file while the disk is nearly full) is listed with
//! the reason and cannot be restored. On a volume that does not tell when a file changed (Windows
//! has such ones: FAT, some network shares) every file is read again around each command, for as
//! long as a scan may take; the rest is listed without a copy. Nothing kept is deleted before the session is, unless
//! [`ChangeTracker::clear_checkpoint_files`] is asked to.

mod diff;
mod flush;
mod git;
mod journal;
mod objects;
mod paths;
mod reasons;
mod restore;
mod scan;
mod spot;
#[cfg(test)]
mod tests;
mod tracker;

pub(crate) use diff::{Asked, ChangedFile, FileStatus};
pub(crate) use journal::{
    checkpoint_id, forget_left_files, fork_rows, has_record, workspaces, write_rows,
    CheckpointWrite, CopiedConversation, FilesMark, NewCheckpoint, NO_CONVERSATION,
};
pub(crate) use objects::{Notice, NoticeCode};
pub(crate) use paths::shown;
pub(crate) use reasons::{Fault, Why};
pub(crate) use restore::{
    Action, Decision, GivenUp, Outcome, PlannedFile, Report, Restoring, Selection,
};
pub(crate) use tracker::{
    recover_session, remove_copies, restoring_files, ChangeTracker, Checkpoint, CheckpointKind,
    CommandWatch, FileWatch, Prepared, Recording, CLOSED,
};

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What bounds the space and time checkpoints take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// A longer file is not copied.
    pub file_bytes: u64,
    /// The user is told once when the copies of one session pass this. Nothing is deleted: they
    /// are kept until the session is.
    pub warn_bytes: u64,
    /// Nothing is copied while the volume that holds the copies has less than this free.
    pub free_bytes: u64,
    /// A folder without git that holds more files, folders or bytes, or that is not listed within
    /// `scan_time`, is not watched across commands.
    pub plain_files: usize,
    pub plain_folders: usize,
    pub plain_bytes: u64,
    /// Listing the workspace reads and copies files for no longer than this, and no more bytes.
    /// A file not reached is compared by size and time, and copied before a later command.
    pub scan_time: Duration,
    pub scan_bytes: u64,
    /// The diff text of one file, and of all files together.
    pub diff_file_bytes: usize,
    pub diff_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file_bytes: 100 * 1024 * 1024,
            warn_bytes: 1024 * 1024 * 1024,
            free_bytes: 1024 * 1024 * 1024,
            plain_files: 20_000,
            plain_folders: 20_000,
            plain_bytes: 256 * 1024 * 1024,
            scan_time: Duration::from_secs(10),
            scan_bytes: 512 * 1024 * 1024,
            diff_file_bytes: 256 * 1024,
            diff_bytes: 1024 * 1024,
        }
    }
}

/// How a change came to be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A file tool of the session made it.
    FileTool,
    /// It happened while a command of the session ran.
    Command,
    /// It happened while a background job of the session ran.
    BackgroundJob,
    /// A call of the session was about to write the file and found it changed since the session's
    /// last look, while a command of the session ran.
    Overlap,
    /// It happened after a call started whose end was not seen (the process ended, or a cancelled
    /// call went on).
    Interrupted,
    /// Another session worked in the same folder at the same time.
    OtherSession,
    /// A restore made it.
    Restore,
}

/// How sure it is that the session made a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Certainty {
    /// The session's file tools made it.
    Certain,
    /// It happened during a command of the session.
    DuringCommand,
    /// It cannot be told who made it.
    Unclear { reason: String },
}

/// What names a file's bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContentId {
    /// Their SHA-256.
    Sha(String),
    /// The git object holding exactly these bytes: a tracked file nothing changed. Only while the
    /// file is watched; a recorded change names the bytes by hash.
    Git(String),
    /// The bytes were not read: what the system said about the file.
    Stamp(String),
}

/// What is at a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Absent,
    File {
        id: ContentId,
        size: u64,
        /// Unix permission bits; elsewhere 0o444 for a read-only file, else 0o644.
        mode: u32,
        /// Why there is no copy of the bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uncopied: Option<Why>,
    },
    Link {
        target: Vec<u8>,
        /// Windows makes a link to a folder differently.
        folder: bool,
    },
    /// Something that is not recorded: a folder, a socket, a path that cannot be looked at.
    Other(Why),
    /// Nobody looked before the change.
    Unknown(Why),
}

impl State {
    /// Whether both are the same thing at a path, content and mode.
    pub(crate) fn same(&self, other: &State) -> bool {
        match (self, other) {
            (
                State::File { id, size, mode, .. },
                State::File {
                    id: other_id,
                    size: other_size,
                    mode: other_mode,
                    ..
                },
            ) => id == other_id && size == other_size && mode == other_mode,
            (State::Unknown(_), _) | (_, State::Unknown(_)) => false,
            _ => self == other,
        }
    }

    /// Why its content cannot be written back, if so.
    pub(crate) fn uncopied(&self) -> Option<&Why> {
        match self {
            State::File { uncopied, .. } => uncopied.as_ref(),
            State::Other(what) => Some(what),
            State::Unknown(why) => Some(why),
            State::Absent | State::Link { .. } => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod hooks {
    //! Where tests step in: another writer acts, or the process ends.
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut(&str, &std::path::Path)>;

    /// Files, by number, whose file system tells nothing that proves them unchanged.
    pub(crate) static UNPROVEN: parking_lot::Mutex<std::collections::BTreeSet<u64>> =
        parking_lot::Mutex::new(std::collections::BTreeSet::new());

    /// The home folders git has below the folders named; elsewhere it has none.
    pub(crate) static HOMES: parking_lot::Mutex<
        std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>,
    > = parking_lot::Mutex::new(std::collections::BTreeMap::new());

    pub(crate) fn home(dir: &std::path::Path) -> std::path::PathBuf {
        let homes = HOMES.lock();
        let home = homes.iter().find(|(top, _)| dir.starts_with(top));
        home.map_or_else(|| "/nobody's".into(), |(_, home)| home.clone())
    }

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
        /// A scan this thread starts stops as soon as it is told to, without its grace.
        pub(crate) static STOP_AT_ONCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// The grace of a stopped scan this thread starts is this many times as long.
        pub(crate) static GRACE_TIMES: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
        /// Every copy this thread makes finds the disk full.
        pub(crate) static DISK_FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// How far the journal's clock is ahead of the system's, on this thread.
        pub(crate) static AHEAD_MS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
        /// Another thread makes the same copy first and has it open, as Windows sees it.
        pub(crate) static COPY_IN_USE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// How long each git command of a scan may take.
        /// How long a list of changes may take.
        pub(crate) static ALL_TIME: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
        pub(crate) static GIT_LIMIT: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
        /// How often this thread read every checkpoint of a session.
        pub(crate) static READ_ALL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// The copies count as being on another drive than the workspace.
        pub(crate) static STORE_ELSEWHERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// What this thread wrote, flushed and renamed, in order.
        pub(crate) static EVENTS: RefCell<Vec<(&'static str, std::path::PathBuf)>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn set(hook: Option<Hook>) {
        HOOK.with(|slot| *slot.borrow_mut() = hook);
    }

    pub(crate) fn event(what: &'static str, path: &std::path::Path) {
        EVENTS.with_borrow_mut(|events| events.push((what, path.to_path_buf())));
    }

    /// The hooks of whole folders, on whatever thread a step is taken in one.
    pub(crate) static WITHIN: parking_lot::Mutex<
        std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<Within>>,
    > = parking_lot::Mutex::new(std::collections::BTreeMap::new());

    pub(crate) type Within = dyn Fn(&str, &std::path::Path) + Send + Sync;

    pub(crate) fn at(step: &str, path: &std::path::Path) {
        let within = {
            let hooks = WITHIN.lock();
            let within = hooks.iter().find(|(folder, _)| path.starts_with(folder));
            within.map(|(_, hook)| hook.clone())
        };
        if let Some(within) = within {
            within(step, path);
        }
        let hook = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook(step, path);
            HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }
}

#[cfg(not(test))]
pub(crate) mod hooks {
    pub(crate) fn at(_step: &str, _path: &std::path::Path) {}
    pub(crate) fn event(_what: &'static str, _path: &std::path::Path) {}
}
